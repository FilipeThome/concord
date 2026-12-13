//! `concord lang`: pins language packs in `concord.toml`, fills the verified
//! pack cache, and `concord pack-worker`, the child process that parses.
//!
//! Nothing here opens the repository's databases: a pinned pack that is not
//! installed yet makes [`concord_mcp::ops::Repo::open_with`] fail, and these
//! commands are how it gets installed.

use anyhow::{Context, Result, bail};
use concord_core::{LanguagePin, Policy};
use concord_graph::git;
use concord_lang_generic::{EXTRACTOR_VERSION, Extractor};
use concord_mcp::ops::{PackConfig, builtin_adapters, committed_policy, pack_cache};
use concord_packs::{
    Cache, Client, MAX_PACK_FILE_BYTES, RESERVED_NAMES, Response, Timeouts, builtin, builtin_pin,
    extension_taken, serve, sha256_hex,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use ureq::http::{StatusCode, Uri, header::LOCATION};

/// Largest grammar accepted from the network.
const GRAMMAR_CAP: u64 = 16 * 1024 * 1024;
/// Largest tags query accepted from the network.
const TAGS_CAP: u64 = 256 * 1024;
/// Redirects followed per download. Each hop is validated like the first URL.
const MAX_REDIRECTS: usize = 3;
/// The only identifying header sent. Nothing about the repository is.
const USER_AGENT: &str = concat!("concord/", env!("CARGO_PKG_VERSION"));

/// How this process runs pinned packs: it is its own worker.
pub fn pack_config() -> Result<PackConfig> {
    Ok(PackConfig {
        worker_exe: Some(std::env::current_exe().context("cannot locate the concord executable")?),
        extractor_version: EXTRACTOR_VERSION,
        timeouts: Timeouts::default(),
    })
}

/// A pack file and the SHA-256 its bytes must have.
#[derive(Debug, Clone, Copy)]
pub struct Pinned<'a> {
    pub path: &'a Path,
    pub sha256: &'a str,
}

impl Pinned<'_> {
    /// The file's bytes, refused unless they hash to the pin. The bytes
    /// checked are the bytes used: nothing can swap the file in between.
    fn read(&self) -> Result<Vec<u8>> {
        let bytes = read_capped_file(self.path)?;
        if sha256_hex(&bytes) != self.sha256 {
            bail!(
                "{} does not match its pinned SHA-256; refusing to load it",
                self.path.display()
            );
        }
        Ok(bytes)
    }
}

/// `concord pack-worker`: loads one grammar, announces readiness and answers
/// extraction requests on stdin/stdout until stdin closes. Never opens the
/// repository; stdout carries frames only. Both files are verified against
/// their pinned hashes after they are read and before anything parses them.
pub fn worker(name: &str, grammar: Pinned<'_>, tags: Pinned<'_>) -> Result<()> {
    let grammar_bytes = grammar.read()?;
    let tags_text = String::from_utf8(tags.read()?)
        .with_context(|| format!("{} is not UTF-8", tags.path.display()))?;
    let mut extractor = Extractor::new(name, &grammar_bytes, &tags_text)?;
    serve(
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        |request| match extractor.extract(&request.text) {
            Ok(facts) => Response::Facts(facts),
            Err(e) => Response::Error(format!("{e:#}")),
        },
    )?;
    Ok(())
}

fn read_capped_file(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_PACK_FILE_BYTES + 1).read_to_end(&mut bytes))
        .with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.len() as u64 > MAX_PACK_FILE_BYTES {
        bail!(
            "{} is larger than {MAX_PACK_FILE_BYTES} bytes",
            path.display()
        );
    }
    Ok(bytes)
}

/// Arguments of `concord lang add`.
#[derive(Debug)]
pub struct AddOptions {
    pub name: String,
    pub grammar: Option<String>,
    pub tags: Option<String>,
    pub extensions: Vec<String>,
    /// Directory holding the built-in pack's files named by their SHA-256,
    /// instead of the network.
    pub from: Option<PathBuf>,
}

/// What `concord lang add` did.
#[derive(Debug, Serialize)]
pub struct Added {
    pub name: String,
    pub pin: LanguagePin,
    /// The `concord.toml` that was written, or that already held the pin.
    pub policy_file: String,
    /// False when the work-tree file already pinned this exact pack.
    pub written: bool,
    pub grammar: Source,
    pub tags: Source,
    pub note: String,
}

/// Where a pack file came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Cached,
    Imported,
    Downloaded,
}

/// `concord lang add`: fetches and verifies a pack, proves the worker can
/// load it, caches it and pins it in the work-tree `concord.toml`.
pub fn add(dir: &Path, options: &AddOptions) -> Result<Added> {
    let name = options.name.as_str();
    let custom =
        options.grammar.is_some() || options.tags.is_some() || !options.extensions.is_empty();
    // Everything that can be checked without the network is checked first:
    // the name, the URLs and the extensions end up in a TOML file.
    let planned = if custom {
        let (Some(grammar), Some(tags)) = (&options.grammar, &options.tags) else {
            bail!("a custom pack needs --grammar, --tags and at least one --ext");
        };
        if options.extensions.is_empty() {
            bail!("a custom pack needs --grammar, --tags and at least one --ext");
        }
        if options.from.is_some() {
            bail!("--from installs built-in packs only: a custom pack has no known hashes yet");
        }
        LanguagePin {
            extensions: options.extensions.clone(),
            grammar: grammar.clone(),
            grammar_sha256: "0".repeat(64),
            tags: tags.clone(),
            tags_sha256: "0".repeat(64),
        }
    } else {
        builtin_pin(name).with_context(|| {
            format!(
                "`{}` is not a built-in pack (see `concord lang list`); \
                 pass --grammar, --tags and --ext for a custom one",
                shown(name)
            )
        })?
    };
    planned.validate(name)?;
    if RESERVED_NAMES.contains(&name) {
        bail!("`{name}` is reserved for a built-in adapter");
    }
    // The same check as when the pin is loaded: a pin that every machine
    // would refuse must never reach the policy ref.
    let builtin = builtin_adapters();
    if let Some(ext) = planned
        .extensions
        .iter()
        .find(|e| extension_taken(e, &builtin))
    {
        bail!("{ext} is reserved: Concord reads such files itself");
    }
    let root = git::repo_root(dir)?;
    let policy_file = root.join("concord.toml");
    refuse_symlink(&policy_file)?;
    let text = match std::fs::read_to_string(&policy_file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| policy_file.display().to_string()),
    };
    // Refuse before downloading when the file is already invalid.
    Policy::from_toml(&text).with_context(|| policy_file.display().to_string())?;

    let cache = pack_cache(&root)?;
    let net = Net::default();
    let (pin, grammar, tags) = if custom {
        let (grammar_sha, grammar) = fetch_unpinned(&net, &cache, &planned.grammar, GRAMMAR_CAP)?;
        let (tags_sha, tags) = fetch_unpinned(&net, &cache, &planned.tags, TAGS_CAP)?;
        let pin = LanguagePin {
            grammar_sha256: grammar_sha,
            tags_sha256: tags_sha,
            ..planned
        };
        (pin, grammar, tags)
    } else {
        let from = options.from.as_deref();
        let grammar = ensure(
            &net,
            &cache,
            &planned.grammar,
            &planned.grammar_sha256,
            GRAMMAR_CAP,
            from,
        )?;
        let tags = ensure(
            &net,
            &cache,
            &planned.tags,
            &planned.tags_sha256,
            TAGS_CAP,
            from,
        )?;
        (planned, grammar, tags)
    };
    pin.validate(name)?;
    check_loads(name, &pin, &cache)?;

    let written = match append_pin(&text, name, &pin)? {
        Some(updated) => {
            write_replacing(&policy_file, &updated)?;
            true
        }
        None => false,
    };
    let note = format!(
        "language pack `{name}` is inert until this concord.toml is committed on the policy ref \
         (usually main); then run `concord lang sync` on every machine"
    );
    eprintln!("concord: {note}");
    Ok(Added {
        name: name.to_string(),
        pin,
        policy_file: policy_file.display().to_string(),
        written,
        grammar,
        tags,
        note,
    })
}

/// Refuses `path` when it is a symbolic link: writing through one would
/// edit whatever file it points at.
fn refuse_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "{} is a symbolic link; refusing to write it",
                path.display()
            )
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

/// Replaces `path` with `text` atomically: a new file in the same directory,
/// flushed to disk, then renamed over it. A reader sees the old file or the
/// new one, never a part. Refuses a symbolic link.
fn write_replacing(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    refuse_symlink(path)?;
    let dir = path
        .parent()
        .with_context(|| format!("{} has no directory", path.display()))?;
    let file_name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?
        .to_string_lossy();
    let (tmp, mut file) = (0..16)
        .find_map(|attempt| {
            let tmp = dir.join(format!(".{file_name}.{}.{attempt}.tmp", std::process::id()));
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp);
            match file {
                Ok(file) => Some(Ok((tmp, file))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e).with_context(|| tmp.display().to_string())),
            }
        })
        .with_context(|| format!("cannot create a temporary file in {}", dir.display()))??;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            drop(file);
            std::fs::rename(&tmp, path)
        });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| path.display().to_string());
    }
    Ok(())
}

/// A name is echoed only once it is known to be harmless.
fn shown(name: &str) -> &str {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok { name } else { "?" }
}

/// Downloads a custom pack file, whose hash is learned here (trust on first
/// use), caches it and returns the hash.
fn fetch_unpinned(net: &Net, cache: &Cache, url: &str, cap: u64) -> Result<(String, Source)> {
    let bytes = net.fetch(url, cap)?;
    let sha = cache.insert(&bytes)?;
    eprintln!("concord: {url}: sha256 {sha}");
    Ok((sha, Source::Downloaded))
}

/// Makes sure the file with hash `sha` is in the cache: already there,
/// imported from `from`, or downloaded from `url` and verified.
fn ensure(
    net: &Net,
    cache: &Cache,
    url: &str,
    sha: &str,
    cap: u64,
    from: Option<&Path>,
) -> Result<Source> {
    // A corrupt entry counts as missing; inserting replaces it.
    if matches!(cache.read(sha), Ok(Some(_))) {
        return Ok(Source::Cached);
    }
    if let Some(from) = from {
        cache.import_from(from, sha)?;
        return Ok(Source::Imported);
    }
    let bytes = net.fetch(url, cap)?;
    let actual = sha256_hex(&bytes);
    if actual != sha {
        bail!("{url}: SHA-256 is {actual}, but {sha} is pinned; refusing it");
    }
    cache.insert(&bytes)?;
    Ok(Source::Downloaded)
}

/// Starts a worker on the cached files and extracts an empty file: the
/// grammar loads, its exported name is `name` and the query compiles.
fn check_loads(name: &str, pin: &LanguagePin, cache: &Cache) -> Result<()> {
    let exe = std::env::current_exe().context("cannot locate the concord executable")?;
    let mut client = Client::for_pin(exe, name, pin, cache, Timeouts::default())?;
    client
        .extract("")
        .with_context(|| format!("language pack `{name}` does not load"))?;
    Ok(())
}

/// `text` with `[languages.<name>]` appended through the TOML serializer,
/// or `None` when the exact pin is already there. The whole result is parsed
/// again and must equal the old policy plus this pin, so nothing in a name
/// or URL can be read back as anything but data.
fn append_pin(text: &str, name: &str, pin: &LanguagePin) -> Result<Option<String>> {
    let mut expected = Policy::from_toml(text)?;
    match expected.languages.get(name) {
        Some(existing) if existing == pin => return Ok(None),
        Some(_) => bail!(
            "concord.toml already pins `{name}` with other values; edit or remove that table first"
        ),
        None => {}
    }
    expected.languages.insert(name.to_string(), pin.clone());
    let table = BTreeMap::from([(
        "languages",
        BTreeMap::from([(name.to_string(), pin.clone())]),
    )]);
    let mut updated = text.to_string();
    if !updated.is_empty() {
        if !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push('\n');
    }
    updated.push_str(&toml::to_string(&table).context("cannot serialize the pin")?);
    let parsed = Policy::from_toml(&updated).context("concord.toml with the new pin")?;
    if parsed != expected {
        bail!("concord.toml does not read back as the old policy plus `{name}`; left unchanged");
    }
    Ok(Some(updated))
}

/// One pack file handled by `concord lang sync`.
#[derive(Debug, Serialize)]
pub struct Synced {
    pub name: String,
    pub grammar: Source,
    pub tags: Source,
}

/// `concord lang sync`: every pack pinned at the policy ref ends up in the
/// cache, verified. With `from`, files come from that directory only.
pub fn sync(dir: &Path, from: Option<&Path>) -> Result<Vec<Synced>> {
    let policy = committed_policy(dir)?;
    let cache = pack_cache(dir)?;
    let net = Net::default();
    policy
        .languages
        .iter()
        .map(|(name, pin)| {
            let grammar = ensure(
                &net,
                &cache,
                &pin.grammar,
                &pin.grammar_sha256,
                GRAMMAR_CAP,
                from,
            )
            .with_context(|| format!("language pack `{name}`: grammar"))?;
            let tags = ensure(&net, &cache, &pin.tags, &pin.tags_sha256, TAGS_CAP, from)
                .with_context(|| format!("language pack `{name}`: tags"))?;
            Ok(Synced {
                name: name.clone(),
                grammar,
                tags,
            })
        })
        .collect()
}

/// What `concord lang list` shows.
#[derive(Debug, Serialize)]
pub struct Listing {
    pub builtin: Vec<BuiltinPack>,
    pub pinned: Vec<PinnedPack>,
}

#[derive(Debug, Serialize)]
pub struct BuiltinPack {
    pub name: &'static str,
    pub extensions: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PinnedPack {
    pub name: String,
    pub extensions: Vec<String>,
    /// The pin is exactly the built-in entry of that name.
    pub builtin: bool,
    /// Both files are in the cache and match their hashes.
    pub installed: bool,
}

/// `concord lang list`: built-in packs, and the packs pinned at the policy
/// ref with whether they are installed.
pub fn list(dir: &Path) -> Result<Listing> {
    let policy = committed_policy(dir)?;
    let cache = pack_cache(dir)?;
    let present = |sha: &str| matches!(cache.read(sha), Ok(Some(_)));
    Ok(Listing {
        builtin: builtin()
            .into_iter()
            .map(|(name, pin)| BuiltinPack {
                name,
                extensions: pin.extensions,
            })
            .collect(),
        pinned: policy
            .languages
            .iter()
            .map(|(name, pin)| PinnedPack {
                name: name.clone(),
                extensions: pin.extensions.clone(),
                builtin: builtin_pin(name).as_ref() == Some(pin),
                installed: present(&pin.grammar_sha256) && present(&pin.tags_sha256),
            })
            .collect(),
    })
}

/// Network settings of a download.
#[derive(Debug, Clone)]
struct Net {
    connect: Duration,
    read: Duration,
    total: Duration,
    /// Test seam: the one `http://host:port` origin accepted besides
    /// `https`. Always `None` outside this module's tests.
    plain_origin: Option<String>,
}

impl Default for Net {
    fn default() -> Self {
        Net {
            connect: Duration::from_secs(15),
            read: Duration::from_secs(30),
            total: Duration::from_secs(300),
            plain_origin: None,
        }
    }
}

impl Net {
    fn agent(&self) -> ureq::Agent {
        let mut config = ureq::Agent::config_builder()
            .https_only(self.plain_origin.is_none())
            // Redirects are followed below, one validated hop at a time.
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(USER_AGENT)
            .accept("")
            .accept_encoding("")
            .timeout_resolve(Some(self.connect))
            .timeout_connect(Some(self.connect))
            .timeout_per_read(Some(self.read))
            .timeout_global(Some(self.total));
        if self.plain_origin.is_some() {
            config = config.proxy(None);
        }
        config.build().into()
    }

    /// Accepts `https://` URLs with a host, no credentials, no whitespace or
    /// control characters. Any other scheme (`http`, `file`, ...) is refused.
    fn check_url(&self, url: &str) -> Result<Uri> {
        if url.len() > 2048 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("refusing a malformed download URL");
        }
        let plain = self.plain_origin.as_deref().is_some_and(|origin| {
            url.strip_prefix(origin)
                .is_some_and(|rest| rest.starts_with('/'))
        });
        if !(url.starts_with("https://") || plain) {
            bail!("refusing {url}: packs are downloaded over https only");
        }
        let uri: Uri = url
            .parse()
            .with_context(|| format!("refusing {url}: not a URL"))?;
        let Some(authority) = uri.authority() else {
            bail!("refusing {url}: no host");
        };
        if authority.as_str().contains('@') || authority.host().is_empty() {
            bail!("refusing {url}: credentials or an empty host");
        }
        Ok(uri)
    }

    /// The body at `url`, at most `cap` bytes, following at most
    /// [`MAX_REDIRECTS`] redirects, all within the total timeout.
    fn fetch(&self, url: &str, cap: u64) -> Result<Vec<u8>> {
        let deadline = Instant::now() + self.total;
        let agent = self.agent();
        let mut uri = self.check_url(url)?;
        for hop in 0..=MAX_REDIRECTS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("{uri}: download timed out");
            }
            let response = agent
                .get(uri.clone())
                .config()
                .timeout_global(Some(remaining))
                .build()
                .call()
                .with_context(|| format!("cannot download {uri}"))?;
            let status = response.status();
            if status.is_redirection() {
                if hop == MAX_REDIRECTS {
                    bail!("{url}: more than {MAX_REDIRECTS} redirects");
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .with_context(|| format!("{uri}: redirect without a usable Location"))?;
                let next = resolve_location(&uri, location)?;
                uri = self.check_url(&next)?;
                continue;
            }
            if status != StatusCode::OK {
                bail!("{uri}: HTTP {status}");
            }
            return read_body(response.into_body(), cap, deadline)
                .with_context(|| format!("cannot download {uri}"));
        }
        bail!("{url}: more than {MAX_REDIRECTS} redirects")
    }
}

/// An absolute Location as is; a path (`/x`) against the current origin;
/// anything else is refused.
fn resolve_location(base: &Uri, location: &str) -> Result<String> {
    let scheme_len = location
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
        .unwrap_or(location.len());
    if scheme_len > 0 && location[scheme_len..].starts_with(':') {
        return Ok(location.to_string());
    }
    if location.starts_with('/') && !location.starts_with("//") {
        let (Some(scheme), Some(authority)) = (base.scheme_str(), base.authority()) else {
            bail!("{base}: cannot resolve the redirect");
        };
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    bail!("{base}: refusing a relative redirect");
}

/// Streams the body into memory, refusing it once it passes `cap` bytes,
/// whatever Content-Length said, or once the deadline passes.
fn read_body(body: ureq::Body, cap: u64, deadline: Instant) -> Result<Vec<u8>> {
    let mut reader = body.into_reader().take(cap.saturating_add(1));
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if Instant::now() >= deadline {
            bail!("download timed out");
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() as u64 > cap {
            bail!("the file is larger than {cap} bytes");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    /// A plain-HTTP server on localhost that answers every connection with
    /// `respond` and reports each request head.
    struct Server {
        origin: String,
        heads: mpsc::Receiver<String>,
    }

    fn server(respond: impl Fn(&str, &mut TcpStream) + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (tx, heads) = mpsc::channel();
        let respond = std::sync::Arc::new(respond);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let tx = tx.clone();
                let respond = respond.clone();
                std::thread::spawn(move || {
                    let mut head = String::new();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        head.push_str(&line);
                    }
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let _ = tx.send(head);
                    respond(&path, &mut stream);
                });
            }
        });
        Server { origin, heads }
    }

    fn net(origin: &str) -> Net {
        Net {
            connect: Duration::from_secs(5),
            read: Duration::from_secs(5),
            total: Duration::from_secs(5),
            plain_origin: Some(origin.to_string()),
        }
    }

    fn ok(stream: &mut TcpStream, body: &[u8]) {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
    }

    fn redirect(stream: &mut TcpStream, to: &str) {
        let _ = write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn a_download_sends_only_the_fixed_user_agent() {
        let s = server(|_, stream| ok(stream, b"grammar"));
        let bytes = net(&s.origin)
            .fetch(&format!("{}/g.wasm", s.origin), 100)
            .unwrap();
        assert_eq!(bytes, b"grammar");
        let head = s.heads.recv().unwrap().to_ascii_lowercase();
        let mut names: Vec<&str> = head
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':').map(|(n, _)| n))
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["host", "user-agent"], "{head}");
        assert!(head.contains(&format!("user-agent: {}", USER_AGENT.to_ascii_lowercase())));
    }

    #[test]
    fn without_the_test_seam_only_https_is_accepted() {
        let net = Net::default();
        for url in [
            "http://127.0.0.1:1/x",
            "file:///etc/passwd",
            "ftp://example.com/x",
            "https://user:pw@example.com/x",
            "https://",
            "https://example.com/a b",
            "https://example.com/a\nb",
        ] {
            assert!(net.check_url(url).is_err(), "{url}");
        }
        assert!(net.check_url("https://example.com/x.wasm").is_ok());
    }

    #[test]
    fn redirects_are_followed_only_to_https_within_the_limit() {
        let other = server(|_, stream| ok(stream, b"elsewhere"));
        let other_origin = other.origin.clone();
        let s = server(move |path, stream| match path {
            "/to-http" => redirect(stream, &format!("{other_origin}/x")),
            "/to-file" => redirect(stream, "file:///etc/passwd"),
            "/relative" => redirect(stream, "/final"),
            "/final" => ok(stream, b"final"),
            p if p.starts_with("/loop") => {
                let n: u32 = p[5..].parse().unwrap_or(0);
                redirect(stream, &format!("/loop{}", n + 1));
            }
            _ => ok(stream, b"?"),
        });
        let net = net(&s.origin);
        let err = net
            .fetch(&format!("{}/to-http", s.origin), 100)
            .unwrap_err();
        assert!(format!("{err:#}").contains("https only"), "{err:#}");
        let err = net
            .fetch(&format!("{}/to-file", s.origin), 100)
            .unwrap_err();
        assert!(format!("{err:#}").contains("https only"), "{err:#}");
        assert_eq!(
            net.fetch(&format!("{}/relative", s.origin), 100).unwrap(),
            b"final"
        );
        let err = net.fetch(&format!("{}/loop0", s.origin), 100).unwrap_err();
        assert!(format!("{err:#}").contains("redirects"), "{err:#}");
        // Nothing ever reached the other server.
        assert!(other.heads.try_recv().is_err());
    }

    #[test]
    fn an_endless_body_stops_at_the_cap_whatever_content_length_says() {
        for header in ["", "Content-Length: 10\r\n"] {
            let header = header.to_string();
            let s = server(move |_, stream| {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{header}Connection: close\r\n\r\n"
                );
                let chunk = [b'x'; 8192];
                while stream.write_all(&chunk).is_ok() {}
            });
            let result = net(&s.origin).fetch(&format!("{}/big", s.origin), 64 * 1024);
            match result {
                // A short Content-Length ends the body early: never more
                // than the cap.
                Ok(bytes) => assert_eq!(bytes.len(), 10),
                Err(e) => assert!(format!("{e:#}").contains("larger than"), "{e:#}"),
            }
        }
    }

    #[test]
    fn a_slow_body_stops_at_the_total_timeout() {
        let s = server(|_, stream| {
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            while stream.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let mut net = net(&s.origin);
        net.total = Duration::from_secs(1);
        let started = Instant::now();
        assert!(net.fetch(&format!("{}/slow", s.origin), 1 << 20).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_body_with_the_wrong_hash_is_refused() {
        let s = server(|_, stream| ok(stream, b"not the grammar"));
        let dir = std::env::temp_dir().join(format!("concord-lang-test-{}", std::process::id()));
        let cache = Cache::new(&dir);
        let pinned = sha256_hex(b"the grammar");
        let err = ensure(
            &net(&s.origin),
            &cache,
            &format!("{}/g", s.origin),
            &pinned,
            100,
            None,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("refusing"), "{err:#}");
        assert!(cache.read(&pinned).unwrap().is_none());
        assert!(
            cache
                .read(&sha256_hex(b"not the grammar"))
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn pin(grammar: &str) -> LanguagePin {
        LanguagePin {
            extensions: vec![".py".into()],
            grammar: grammar.into(),
            grammar_sha256: "a".repeat(64),
            tags: "https://example.com/tags.scm".into(),
            tags_sha256: "b".repeat(64),
        }
    }

    #[test]
    fn toml_metacharacters_in_a_url_round_trip_as_data() {
        let existing = "strict = true\n# keep me\n";
        let url = "https://example.com/a\"b]\\c#d'e[languages.evil]";
        let updated = append_pin(existing, "python", &pin(url)).unwrap().unwrap();
        assert!(updated.starts_with(existing));
        let policy = Policy::from_toml(&updated).unwrap();
        assert!(policy.strict);
        assert_eq!(policy.languages.keys().collect::<Vec<_>>(), ["python"]);
        assert_eq!(policy.languages["python"].grammar, url);
    }

    #[test]
    fn a_name_or_url_that_could_inject_toml_is_rejected() {
        assert!(append_pin("", "x\"]\n[evil", &pin("https://example.com/g")).is_err());
        assert!(append_pin("", "python", &pin("https://example.com/g\"\n[evil]")).is_err());
        assert!(pin("https://example.com/g\n").validate("python").is_err());
    }

    #[test]
    fn an_existing_pin_is_kept_or_refused() {
        let first = append_pin("", "python", &pin("https://example.com/g"))
            .unwrap()
            .unwrap();
        assert_eq!(
            append_pin(&first, "python", &pin("https://example.com/g")).unwrap(),
            None
        );
        assert!(append_pin(&first, "python", &pin("https://example.com/other")).is_err());
    }

    #[test]
    fn the_policy_file_is_replaced_whole_and_never_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concord.toml");
        write_replacing(&path, "a = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 1\n");
        write_replacing(&path, "b = 2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b = 2\n");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["concord.toml"], "no temporary file is left");

        let target = dir.path().join("elsewhere.toml");
        std::fs::write(&target, "kept = true\n").unwrap();
        let link = dir.path().join("linked").join("concord.toml");
        std::fs::create_dir(link.parent().unwrap()).unwrap();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&target, &link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&target, &link);
        // Windows needs a privilege or developer mode to create one.
        if made.is_err() {
            return;
        }
        let err = format!("{:#}", write_replacing(&link, "x = 0\n").unwrap_err());
        assert!(err.contains("symbolic link"), "{err}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept = true\n");
        assert!(refuse_symlink(&link).is_err());
    }
}
