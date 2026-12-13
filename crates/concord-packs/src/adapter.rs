use crate::cache::Cache;
use crate::client::{Client, ExtractError, Timeouts};
use anyhow::{Context, Result, anyhow, bail};
use concord_core::{ChangeKind, Edge, LanguagePin};
use concord_graph::{
    FileContext, FileFacts, LanguageAdapter, LanguageId, RawRef, SourceFile, Symbol, SymbolIndex,
    resolve_refs,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// Names a pack may never take: the built-in adapters and the key prefixes
/// Concord itself produces. A pack called `kotlin` or `file` could mint
/// symbols that leases and rules written for the built-ins would match.
pub const RESERVED_NAMES: &[&str] = &[
    "kotlin",
    "java",
    "artifacts",
    "file",
    "flyway",
    "gradle",
    "maven",
];

/// Extensions a pack may never claim, because Concord reads such files
/// itself under certain paths only, so probing one made-up path cannot
/// show the conflict: `.sql` for Flyway migrations (`V<n>__<name>.sql`),
/// and the extensions of the build files the artifacts adapter names.
pub const RESERVED_EXTENSIONS: &[&str] = &[".sql", ".kts", ".gradle", ".xml"];

/// Build files a built-in adapter claims by name rather than by extension.
/// They are only probes: whether one is taken is still the built-in
/// adapter's own answer.
const NAMED_FILES: &[&str] = &[
    "build.gradle.kts",
    "build.gradle",
    "settings.gradle.kts",
    "settings.gradle",
    "pom.xml",
];

/// The error for a pack whose files are not in the cache. The wording is
/// part of the contract: it tells the user the one command that fixes it.
pub(crate) fn not_installed(name: &str) -> anyhow::Error {
    anyhow!("language pack `{name}` is pinned but not installed; run `concord lang sync`")
}

/// A language pack as a [`LanguageAdapter`]: files are matched by extension
/// and extracted by a worker process.
#[derive(Debug)]
pub struct PackAdapter {
    pin: LanguagePin,
    extractor_version: u32,
    fingerprint: String,
    /// Symbol key prefix, `<name>:`.
    prefix: String,
    client: Mutex<Client>,
}

impl PackAdapter {
    /// An adapter for the pack `client` extracts for. `extractor_version` is
    /// the version of the extractor inside the worker; with the two pinned
    /// hashes it decides the fingerprint, so a new grammar, a new query or a
    /// new extractor never reuses cached facts.
    pub fn new(pin: LanguagePin, extractor_version: u32, client: Client) -> PackAdapter {
        let fingerprint = concord_graph::hash(&[
            &pin.grammar_sha256,
            &pin.tags_sha256,
            &extractor_version.to_string(),
        ]);
        PackAdapter {
            prefix: format!("{}:", client.name()),
            pin,
            extractor_version,
            fingerprint,
            client: Mutex::new(client),
        }
    }

    /// The pack's name, which is its language id and symbol key prefix.
    pub fn name(&self) -> &str {
        self.prefix.trim_end_matches(':')
    }

    /// The pin this adapter was built from.
    pub fn pin(&self) -> &LanguagePin {
        &self.pin
    }
}

impl LanguageAdapter for PackAdapter {
    fn language(&self) -> LanguageId {
        LanguageId(self.name().to_owned().into())
    }

    fn version(&self) -> u32 {
        self.extractor_version
    }

    fn fingerprint(&self) -> String {
        self.fingerprint.clone()
    }

    fn extensions(&self) -> Vec<String> {
        self.pin.extensions.clone()
    }

    fn handles(&self, path: &str) -> bool {
        self.pin.extensions.iter().any(|ext| path.ends_with(ext))
    }

    fn extract(&self, file: &SourceFile) -> Result<FileFacts> {
        let mut client = self.client.lock().unwrap_or_else(|poisoned| {
            // A panic in the middle of an exchange leaves the worker in an
            // unknown state: start over with a new one.
            let mut client = PoisonError::into_inner(poisoned);
            client.stop();
            client
        });
        let facts = match client.extract(file.text) {
            Ok(facts) => facts,
            // The file stays at file level. Its empty facts are cached by
            // blob like any others, so the same file never fails or waits
            // again on this machine. A timeout depends on the machine: agents
            // sharing this state directory agree, another machine may not
            // (documented in the skill guide, with deleting graph.db to retry).
            Err(ExtractError::File { pack, failure }) => {
                eprintln!(
                    "concord: warning: language pack `{pack}` cannot parse {}, \
                     which stays at file level: {}",
                    file.path.escape_debug(),
                    failure.to_string().escape_debug()
                );
                return Ok(FileFacts::default());
            }
            Err(ExtractError::Pack(e)) => {
                return Err(e.context(format!("cannot extract {}", file.path)));
            }
        };
        // A pack only speaks for its own language: facts keyed under another
        // prefix would land on symbols of a built-in adapter.
        let foreign = facts
            .symbols
            .iter()
            .flat_map(|s| std::iter::once(&s.key).chain(&s.container))
            .chain(facts.refs.iter().map(|r| &r.from))
            .any(|key| !key.starts_with(&self.prefix));
        if foreign {
            client.stop();
            bail!(
                "language pack `{}`: the worker returned a symbol outside `{}` for {}",
                self.name(),
                self.prefix,
                file.path
            );
        }
        Ok(facts)
    }

    fn resolve(&self, ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge> {
        resolve_refs(ctx, refs, index)
    }

    fn classify(&self, before: &Symbol, after: &Symbol) -> ChangeKind {
        concord_graph::classify(before, after)
    }
}

/// Whether `worker_exe` names a script shim rather than a program.
fn is_shim(worker_exe: &Path) -> bool {
    worker_exe
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ["cmd", "bat", "ps1"]
                .iter()
                .any(|s| e.eq_ignore_ascii_case(s))
        })
}

/// Whether files with extension `ext` belong to Concord itself: the
/// extension is in [`RESERVED_EXTENSIONS`], or an adapter in `builtin`
/// handles such a file. `concord lang add` checks this before it writes a
/// pin, so a pin that [`adapters_for`] would refuse is never committed.
pub fn extension_taken(ext: &str, builtin: &[Box<dyn LanguageAdapter>]) -> bool {
    RESERVED_EXTENSIONS.contains(&ext)
        || std::iter::once(format!("probe{ext}"))
            .chain(
                NAMED_FILES
                    .iter()
                    .filter(|file| file.ends_with(ext))
                    .map(|file| (*file).to_owned()),
            )
            .any(|path| builtin.iter().any(|a| a.handles(&path)))
}

/// One adapter per pinned pack, in name order, or an error: a repository
/// that pins a pack is never indexed without it.
///
/// It is an error when a pin is invalid, takes a name in [`RESERVED_NAMES`]
/// or the language id of an adapter in `builtin`, claims an extension in
/// [`RESERVED_EXTENSIONS`], one that an adapter in `builtin` handles or one
/// that another pin claims, or when one
/// of its two files is missing from `cache` or no longer matches its hash.
///
/// `worker_exe` is the program started as
/// `<worker exe> pack-worker --name <n> --grammar <path> --tags <path>`. It
/// must be a real executable (usually `std::env::current_exe()`): on Windows
/// a `.cmd`, `.bat` or `.ps1` shim cannot be started as a process and is
/// refused here. No worker is started by this call.
pub fn adapters_for(
    pins: &BTreeMap<String, LanguagePin>,
    cache: &Cache,
    worker_exe: &Path,
    extractor_version: u32,
    timeouts: Timeouts,
    builtin: &[Box<dyn LanguageAdapter>],
) -> Result<Vec<PackAdapter>> {
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    if is_shim(worker_exe) {
        bail!(
            "the pack worker {} is a script shim; a real executable is required",
            worker_exe.display()
        );
    }
    if !worker_exe.is_file() {
        bail!("the pack worker {} does not exist", worker_exe.display());
    }
    let builtin_ids: Vec<LanguageId> = builtin.iter().map(|a| a.language()).collect();
    let mut claimed: BTreeMap<&str, &str> = BTreeMap::new();
    let mut adapters = Vec::with_capacity(pins.len());
    for (name, pin) in pins {
        pin.validate(name)?;
        if RESERVED_NAMES.contains(&name.as_str()) || builtin_ids.iter().any(|id| id.0 == *name) {
            bail!("language pack `{name}` takes the name of a built-in adapter");
        }
        for ext in &pin.extensions {
            if extension_taken(ext, builtin) {
                bail!(
                    "language pack `{name}` claims {ext}, which a built-in adapter already handles"
                );
            }
            if let Some(other) = claimed.insert(ext, name) {
                bail!("language pack `{name}` claims {ext}, already claimed by `{other}`");
            }
        }
        for sha in [&pin.grammar_sha256, &pin.tags_sha256] {
            cache
                .read(sha)
                .with_context(|| format!("language pack `{name}`"))?
                .ok_or_else(|| not_installed(name))?;
        }
        let client = Client::for_pin(worker_exe, name, pin, cache, timeouts)?;
        adapters.push(PackAdapter::new(pin.clone(), extractor_version, client));
    }
    Ok(adapters)
}

#[cfg(test)]
#[path = "adapter_tests.rs"]
mod tests;
