use super::*;
use concord_graph::ArtifactsAdapter;

/// A built-in adapter that claims one extension under one name.
struct ByExtension(&'static str, &'static str);

impl LanguageAdapter for ByExtension {
    fn language(&self) -> LanguageId {
        LanguageId(self.0.into())
    }
    fn version(&self) -> u32 {
        1
    }
    fn handles(&self, path: &str) -> bool {
        path.ends_with(self.1)
    }
    fn extract(&self, _: &SourceFile) -> Result<FileFacts> {
        Ok(FileFacts::default())
    }
    fn resolve(&self, _: &FileContext, _: &[RawRef], _: &SymbolIndex) -> Vec<Edge> {
        Vec::new()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    cache: Cache,
    worker: std::path::PathBuf,
    builtin: Vec<Box<dyn LanguageAdapter>>,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        Fixture {
            cache: Cache::new(dir.path().join("languages")),
            _dir: dir,
            // Any real file: these tests never start it.
            worker: std::env::current_exe().unwrap(),
            builtin: vec![
                Box::new(ByExtension("kotlin", ".kt")),
                Box::new(ArtifactsAdapter),
                // A built-in whose name is not in the reserved list.
                Box::new(ByExtension("swift", ".swift")),
            ],
        }
    }

    /// A pin for `extensions` whose two files are in the cache.
    fn installed(&self, extensions: &[&str]) -> LanguagePin {
        LanguagePin {
            extensions: extensions.iter().map(|e| (*e).to_owned()).collect(),
            grammar: "https://example.com/grammar.wasm".into(),
            grammar_sha256: self.cache.insert(b"grammar").unwrap(),
            tags: "https://example.com/tags.scm".into(),
            tags_sha256: self.cache.insert(b"tags").unwrap(),
        }
    }

    fn adapters(&self, pins: &[(&str, &LanguagePin)]) -> Result<Vec<PackAdapter>> {
        let pins = pins
            .iter()
            .map(|(name, pin)| ((*name).to_owned(), (*pin).clone()))
            .collect();
        adapters_for(
            &pins,
            &self.cache,
            &self.worker,
            1,
            Timeouts::default(),
            &self.builtin,
        )
    }

    fn error(&self, pins: &[(&str, &LanguagePin)]) -> String {
        format!("{:#}", self.adapters(pins).unwrap_err())
    }
}

#[test]
fn an_installed_pin_becomes_an_adapter_that_matches_by_extension() {
    let fx = Fixture::new();
    let python = fx.installed(&[".py", ".pyi"]);
    let go = fx.installed(&[".go"]);
    let adapters = fx.adapters(&[("python", &python), ("go", &go)]).unwrap();
    let names: Vec<&str> = adapters.iter().map(PackAdapter::name).collect();
    assert_eq!(names, ["go", "python"]);
    let adapter = &adapters[1];
    assert_eq!(adapter.language(), LanguageId("python".into()));
    assert_eq!(adapter.pin(), &python);
    assert_eq!(adapter.extensions(), [".py", ".pyi"]);
    assert_eq!(adapter.version(), 1);
    assert!(adapter.handles("src/app/order.py"));
    assert!(adapter.handles("typings/order.pyi"));
    // The match is a case-sensitive suffix match.
    assert!(!adapter.handles("src/app/order.PY"));
    assert!(!adapter.handles("src/app/order.pyc"));
    assert!(!adapter.handles("src/app/py"));
}

#[test]
fn the_fingerprint_follows_both_hashes_and_the_extractor_version() {
    let fx = Fixture::new();
    let pin = fx.installed(&[".py"]);
    let with = |pin: &LanguagePin, version: u32| {
        let client =
            Client::for_pin(&fx.worker, "python", pin, &fx.cache, Timeouts::default()).unwrap();
        PackAdapter::new(pin.clone(), version, client).fingerprint()
    };
    let base = with(&pin, 1);
    assert_eq!(base, with(&pin, 1));
    assert_ne!(base, with(&pin, 2));
    let other = fx.cache.insert(b"other").unwrap();
    let grammar = LanguagePin {
        grammar_sha256: other.clone(),
        ..pin.clone()
    };
    let tags = LanguagePin {
        tags_sha256: other,
        ..pin.clone()
    };
    assert_ne!(base, with(&grammar, 1));
    assert_ne!(base, with(&tags, 1));
    assert_ne!(with(&grammar, 1), with(&tags, 1));
    // URLs are not content: a mirror does not change facts. Extensions are
    // signed separately, through `extensions()`.
    let moved = LanguagePin {
        extensions: vec![".pyw".into()],
        grammar: "https://mirror.example.com/grammar.wasm".into(),
        ..pin.clone()
    };
    assert_eq!(base, with(&moved, 1));
}

#[test]
fn a_pinned_pack_missing_from_the_cache_fails_closed_with_the_sync_hint() {
    let fx = Fixture::new();
    let expected = "language pack `python` is pinned but not installed; run `concord lang sync`";
    let installed = fx.installed(&[".py"]);
    let absent = crate::sha256_hex(b"never downloaded");
    let no_grammar = LanguagePin {
        grammar_sha256: absent.clone(),
        ..installed.clone()
    };
    let no_tags = LanguagePin {
        tags_sha256: absent,
        ..installed.clone()
    };
    assert_eq!(fx.error(&[("python", &no_grammar)]), expected);
    assert_eq!(fx.error(&[("python", &no_tags)]), expected);
    // One missing pack refuses the whole set.
    let go = fx.installed(&[".go"]);
    assert_eq!(fx.error(&[("go", &go), ("python", &no_tags)]), expected);
}

#[test]
fn a_cached_file_that_no_longer_matches_its_hash_fails_closed() {
    let fx = Fixture::new();
    let pin = fx.installed(&[".py"]);
    std::fs::write(fx.cache.path(&pin.grammar_sha256).unwrap(), b"grammaR").unwrap();
    let err = fx.error(&[("python", &pin)]);
    assert!(err.contains("language pack `python`"), "{err}");
    assert!(err.contains("corrupt"), "{err}");
}

#[test]
fn a_pack_cannot_take_the_name_of_a_built_in_adapter() {
    let fx = Fixture::new();
    let pin = fx.installed(&[".x"]);
    for name in RESERVED_NAMES.iter().copied().chain(["swift"]) {
        let err = fx.error(&[(name, &pin)]);
        assert!(err.contains("name of a built-in adapter"), "{name}: {err}");
    }
}

#[test]
fn a_pack_cannot_claim_a_file_a_built_in_adapter_handles() {
    let fx = Fixture::new();
    // By extension, and by the build files the artifacts adapter names.
    for ext in [".kt", ".swift", ".kts", ".gradle", ".xml"] {
        let pin = fx.installed(&[".ok", ext]);
        let err = fx.error(&[("mine", &pin)]);
        assert!(
            err.contains("built-in adapter already handles"),
            "{ext}: {err}"
        );
    }
    let pin = fx.installed(&[".kT", ".ktx"]);
    assert_eq!(fx.adapters(&[("mine", &pin)]).unwrap().len(), 1);
}

#[test]
fn a_pack_cannot_claim_an_extension_concord_reads_only_under_some_paths() {
    let fx = Fixture::new();
    // `.sql` is a Flyway migration only as `V<n>__<name>.sql`: no adapter
    // answers for `probe.sql`, yet the extension is refused, with or
    // without the built-in adapters.
    assert!(!fx.builtin.iter().any(|a| a.handles("probe.sql")));
    for ext in RESERVED_EXTENSIONS {
        let pin = fx.installed(&[".ok", ext]);
        let err = fx.error(&[("mine", &pin)]);
        assert!(
            err.contains("built-in adapter already handles"),
            "{ext}: {err}"
        );
        let pins: BTreeMap<String, LanguagePin> = [("mine".to_owned(), pin)].into();
        let alone = adapters_for(&pins, &fx.cache, &fx.worker, 1, Timeouts::default(), &[]);
        assert!(alone.is_err(), "{ext}");
    }
    assert!(RESERVED_EXTENSIONS.contains(&".sql"));
    let pin = fx.installed(&[".sqlx", ".SQL"]);
    assert_eq!(fx.adapters(&[("mine", &pin)]).unwrap().len(), 1);
}

#[test]
fn an_invalid_pin_or_an_extension_claimed_twice_is_refused() {
    let fx = Fixture::new();
    let good = fx.installed(&[".py"]);
    let traversal = LanguagePin {
        grammar_sha256: "../../x".into(),
        ..good.clone()
    };
    assert!(fx.adapters(&[("python", &traversal)]).is_err());
    assert!(fx.adapters(&[("Python", &good)]).is_err());
    assert!(fx.adapters(&[("a/b", &good)]).is_err());
    let err = fx.error(&[("python", &good), ("stubs", &good)]);
    assert!(err.contains("already claimed by `python`"), "{err}");
}

#[test]
fn a_script_shim_or_a_missing_worker_is_refused_only_when_a_pack_is_pinned() {
    let fx = Fixture::new();
    let pin = fx.installed(&[".py"]);
    let pins: BTreeMap<String, LanguagePin> = [("python".to_owned(), pin)].into();
    let none = BTreeMap::new();
    for worker in [
        "concord.cmd",
        "concord.BAT",
        "concord.ps1",
        "no-such-worker",
    ] {
        let worker = fx.cache.dir().join(worker);
        let call = |pins| adapters_for(pins, &fx.cache, &worker, 1, Timeouts::default(), &[]);
        assert!(call(&pins).is_err(), "{}", worker.display());
        assert!(call(&none).unwrap().is_empty());
    }
}
