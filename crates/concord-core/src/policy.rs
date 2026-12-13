use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Per-rule weights. Severity of a hit is `weight x path confidence`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Weights {
    pub write_write: f64,
    pub contract_read: f64,
    pub contract_closure: f64,
    pub delete_rename_reference: f64,
    /// Advisory rule: one changes a contract, the other reads a symbol in
    /// its impact closure. The default never reaches the block threshold.
    pub closure_read: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            write_write: 1.0,
            contract_read: 1.0,
            contract_closure: 0.9,
            delete_rename_reference: 1.0,
            closure_read: 0.4,
        }
    }
}

/// Merge-time settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerifyPolicy {
    /// Branch that `verify` and the pre-push hook check against by default.
    pub target: String,
    /// Test runner as an argument vector. It is executed without a shell.
    pub test_command: Vec<String>,
    /// Flag placed before each selected test, for example `--tests`.
    pub test_arg: Option<String>,
    /// When set, all tests become one argument: `test_arg` followed by the
    /// names joined with this separator (Maven: `-Dtest=` and `,`).
    pub test_join: Option<String>,
}

impl Default for VerifyPolicy {
    fn default() -> Self {
        Self {
            target: "main".into(),
            test_command: Vec::new(),
            test_arg: None,
            test_join: None,
        }
    }
}

impl VerifyPolicy {
    /// Full argument vector for the selected tests, or `None` when no runner
    /// is configured.
    pub fn test_argv(&self, tests: &[String]) -> Option<Vec<String>> {
        if self.test_command.is_empty() {
            return None;
        }
        let mut argv = self.test_command.clone();
        let flag = self.test_arg.clone().unwrap_or_default();
        match &self.test_join {
            Some(sep) if !tests.is_empty() => argv.push(format!("{flag}{}", tests.join(sep))),
            Some(_) => {}
            None => {
                for t in tests {
                    if !flag.is_empty() {
                        argv.push(flag.clone());
                    }
                    argv.push(t.clone());
                }
            }
        }
        Some(argv)
    }
}

/// A language pack pinned by content: a tree-sitter grammar compiled to
/// WebAssembly and its tags query, each fetched from a URL and accepted only
/// when its SHA-256 matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanguagePin {
    /// File extensions the pack claims, with the leading dot.
    pub extensions: Vec<String>,
    /// `https` URL of the grammar (`.wasm`).
    pub grammar: String,
    /// Lowercase hex SHA-256 of the grammar.
    pub grammar_sha256: String,
    /// `https` URL of the tags query (`tags.scm`).
    pub tags: String,
    /// Lowercase hex SHA-256 of the tags query.
    pub tags_sha256: String,
}

/// `^[a-z0-9][a-z0-9_-]{0,31}$`. The name becomes a symbol key prefix, a
/// store key segment and a C string handed to the grammar loader, so it
/// carries no separator, no NUL and nothing outside this set.
fn valid_language_name(name: &str) -> bool {
    let tail = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    match name.as_bytes() {
        [first, rest @ ..] => {
            (first.is_ascii_lowercase() || first.is_ascii_digit())
                && rest.len() <= 31
                && rest.iter().copied().all(tail)
        }
        [] => false,
    }
}

/// `^\.[A-Za-z0-9_+-]{1,16}$`
fn valid_extension(ext: &str) -> bool {
    ext.strip_prefix('.').is_some_and(|rest| {
        (1..=16).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
    })
}

/// `^[0-9a-f]{64}$`. The hash names the cached file, so this is also what
/// keeps a pin from pointing outside the cache directory.
fn valid_sha256(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `https://` followed by something, without whitespace or control
/// characters.
fn valid_url(url: &str) -> bool {
    url.strip_prefix("https://").is_some_and(|rest| {
        !rest.is_empty() && !url.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

impl LanguagePin {
    /// Checks the pin of the pack called `name` on its own. That no two packs
    /// claim one extension is checked by [`Policy::from_toml`].
    pub fn validate(&self, name: &str) -> Result<(), PolicyError> {
        let invalid = |what: &str| {
            // The name is only echoed once it is known to be harmless.
            let shown = if valid_language_name(name) { name } else { "?" };
            Err(PolicyError::Invalid(format!("languages.{shown}: {what}")))
        };
        if !valid_language_name(name) {
            return invalid(
                "a language name is 1 to 32 characters of a-z, 0-9, `_` and `-`, \
                 starting with a letter or digit",
            );
        }
        if self.extensions.is_empty() {
            return invalid("extensions must not be empty");
        }
        if !self.extensions.iter().all(|e| valid_extension(e)) {
            return invalid(
                "an extension is a dot followed by 1 to 16 characters of \
                 A-Z, a-z, 0-9, `_`, `+` and `-`",
            );
        }
        if !(valid_url(&self.grammar) && valid_url(&self.tags)) {
            return invalid(
                "grammar and tags must be https:// URLs without whitespace or control characters",
            );
        }
        if !(valid_sha256(&self.grammar_sha256) && valid_sha256(&self.tags_sha256)) {
            return invalid("grammar_sha256 and tags_sha256 must be 64 lowercase hex digits");
        }
        Ok(())
    }
}

/// Repository policy, read from `concord.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    /// Severity at or above which an intent is blocked.
    pub block_threshold: f64,
    /// Severity at or above which an intent is admitted with a warning.
    pub warn_threshold: f64,
    /// Hop limit of the impact closure.
    pub max_hops: usize,
    /// Paths whose confidence falls below this are not followed.
    pub min_confidence: f64,
    /// Under strict policy undeclared writes fail `verify` and the commit hook.
    pub strict: bool,
    /// Symbol patterns (`*` wildcard) on which any overlap blocks.
    pub hot_symbols: Vec<String>,
    pub weights: Weights,
    pub verify: VerifyPolicy,
    /// Language packs by name. The name is the symbol key prefix of the
    /// pack's symbols.
    pub languages: BTreeMap<String, LanguagePin>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            block_threshold: 0.6,
            warn_threshold: 0.25,
            max_hops: 2,
            min_confidence: 0.25,
            strict: false,
            hot_symbols: Vec::new(),
            weights: Weights::default(),
            verify: VerifyPolicy::default(),
            languages: BTreeMap::new(),
        }
    }
}

/// Invalid `concord.toml`.
#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("concord.toml: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("concord.toml: {0}")]
    Invalid(String),
}

impl Policy {
    /// Parses `concord.toml` text. Missing keys take their defaults; unknown
    /// keys are rejected so a typo cannot silently disable a rule.
    pub fn from_toml(text: &str) -> Result<Policy, PolicyError> {
        let p: Policy = toml::from_str(text)?;
        let unit = |name: &str, v: f64| {
            if (0.0..=1.0).contains(&v) {
                Ok(())
            } else {
                Err(PolicyError::Invalid(format!("{name} must be in [0, 1]")))
            }
        };
        unit("block_threshold", p.block_threshold)?;
        unit("warn_threshold", p.warn_threshold)?;
        unit("min_confidence", p.min_confidence)?;
        if p.warn_threshold > p.block_threshold {
            return Err(PolicyError::Invalid(
                "warn_threshold must not exceed block_threshold".into(),
            ));
        }
        for (n, w) in [
            ("weights.write_write", p.weights.write_write),
            ("weights.contract_read", p.weights.contract_read),
            ("weights.contract_closure", p.weights.contract_closure),
            (
                "weights.delete_rename_reference",
                p.weights.delete_rename_reference,
            ),
            ("weights.closure_read", p.weights.closure_read),
        ] {
            if !(w.is_finite() && w >= 0.0) {
                return Err(PolicyError::Invalid(format!(
                    "{n} must be a non-negative number"
                )));
            }
        }
        let mut claimed: BTreeMap<&str, &str> = BTreeMap::new();
        for (name, pin) in &p.languages {
            pin.validate(name)?;
            for ext in &pin.extensions {
                if let Some(other) = claimed.insert(ext, name) {
                    return Err(PolicyError::Invalid(format!(
                        "languages.{name}: extension {ext} is already claimed by `{other}`"
                    )));
                }
            }
        }
        Ok(p)
    }

    /// True when `symbol` matches a hot-symbol pattern.
    pub fn is_hot(&self, symbol: &str) -> bool {
        self.hot_symbols.iter().any(|p| glob_match(p, symbol))
    }
}

/// Matches `text` against a pattern in which `*` stands for any run of
/// characters. Everything else is literal.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &text[first.len()..];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_empty() {
        let p = Policy::from_toml("").unwrap();
        assert_eq!(p, Policy::default());
        assert_eq!(p.max_hops, 2);
        assert_eq!(p.min_confidence, 0.25);
    }

    #[test]
    fn parses_overrides() {
        let p = Policy::from_toml(
            "max_hops = 3\nstrict = true\nhot_symbols = [\"flyway:*\"]\n[weights]\ncontract_closure = 0.5\n[verify]\ntest_command = [\"./gradlew\", \"test\"]\ntest_arg = \"--tests\"\n",
        )
        .unwrap();
        assert_eq!(p.max_hops, 3);
        assert!(p.strict);
        assert_eq!(p.weights.contract_closure, 0.5);
        assert_eq!(p.weights.write_write, 1.0);
        assert!(p.is_hot("flyway:12"));
        assert!(!p.is_hot("kotlin:a.B"));
        assert_eq!(
            p.verify.test_argv(&["a.T".into(), "b.U".into()]).unwrap(),
            ["./gradlew", "test", "--tests", "a.T", "--tests", "b.U"]
        );
    }

    #[test]
    fn maven_style_joined_tests() {
        let v = VerifyPolicy {
            test_command: vec!["mvn".into(), "test".into()],
            test_arg: Some("-Dtest=".into()),
            test_join: Some(",".into()),
            ..Default::default()
        };
        assert_eq!(
            v.test_argv(&["T".into(), "U".into()]).unwrap(),
            ["mvn", "test", "-Dtest=T,U"]
        );
        assert_eq!(VerifyPolicy::default().test_argv(&["T".into()]), None);
    }

    #[test]
    fn rejects_unknown_keys_and_bad_ranges() {
        assert!(Policy::from_toml("max_hop = 3").is_err());
        assert!(Policy::from_toml("block_threshold = 1.5").is_err());
        assert!(Policy::from_toml("warn_threshold = 0.9\nblock_threshold = 0.5").is_err());
    }

    const SHA: &str = "16108b50df4ee9a30168794252ab55e7c93bfc5765d7fa0aa3e335752c515f47";

    fn pin() -> LanguagePin {
        LanguagePin {
            extensions: vec![".py".into()],
            grammar: "https://example.com/python.wasm".into(),
            grammar_sha256: SHA.into(),
            tags: "https://example.com/tags.scm".into(),
            tags_sha256: SHA.into(),
        }
    }

    /// `concord.toml` text pinning the given packs.
    fn pinned(packs: &[(&str, &LanguagePin)]) -> String {
        let policy = Policy {
            languages: packs
                .iter()
                .map(|(name, pin)| (name.to_string(), (*pin).clone()))
                .collect(),
            ..Default::default()
        };
        toml::to_string(&policy).unwrap()
    }

    #[test]
    fn parses_a_language_pin() {
        let text = format!(
            "strict = true\n[languages.python]\nextensions = [\".py\", \".pyi\"]\n\
             grammar = \"https://example.com/python.wasm\"\ngrammar_sha256 = \"{SHA}\"\n\
             tags = \"https://example.com/tags.scm\"\ntags_sha256 = \"{SHA}\"\n"
        );
        let p = Policy::from_toml(&text).unwrap();
        assert!(p.strict);
        let python = &p.languages["python"];
        assert_eq!(python.extensions, [".py", ".pyi"]);
        assert_eq!(python.grammar, "https://example.com/python.wasm");
        assert_eq!(python.tags_sha256, SHA);
        // What is written back parses to the same policy.
        assert_eq!(Policy::from_toml(&toml::to_string(&p).unwrap()).unwrap(), p);
        // The longest name and the names of the built-in packs are valid.
        for name in ["c_sharp", "objective-c", "0", &"a".repeat(32)] {
            assert!(
                Policy::from_toml(&pinned(&[(name, &pin())])).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn rejects_language_names_outside_the_safe_set() {
        let long = "a".repeat(33);
        for name in [
            "", "a/b", "../x", "a:b", "a\0b", "Python", "_x", "-x", "a.b", "a b", "pythön", &long,
        ] {
            let err = pin().validate(name).unwrap_err();
            assert!(matches!(err, PolicyError::Invalid(_)), "{name:?}");
            assert!(
                Policy::from_toml(&pinned(&[(name, &pin())])).is_err(),
                "{name:?}"
            );
        }
    }

    #[test]
    fn rejects_hashes_that_are_not_64_lowercase_hex_digits() {
        let upper = SHA.to_uppercase();
        for hash in ["../../x", "", &SHA[..63], &format!("{SHA}0"), &upper] {
            for grammar in [true, false] {
                let mut bad = pin();
                if grammar {
                    bad.grammar_sha256 = hash.into();
                } else {
                    bad.tags_sha256 = hash.into();
                }
                assert!(
                    Policy::from_toml(&pinned(&[("python", &bad)])).is_err(),
                    "{hash:?}"
                );
            }
        }
    }

    #[test]
    fn rejects_urls_that_are_not_plain_https() {
        for url in [
            "http://example.com/python.wasm",
            "file:///etc/passwd",
            "https://",
            "",
            "HTTPS://example.com/x",
            "https://example.com/a b",
            "https://example.com/a\nb",
            "https://example.com/a\u{7f}",
            " https://example.com/x",
        ] {
            for grammar in [true, false] {
                let mut bad = pin();
                if grammar {
                    bad.grammar = url.into();
                } else {
                    bad.tags = url.into();
                }
                assert!(
                    Policy::from_toml(&pinned(&[("python", &bad)])).is_err(),
                    "{url:?}"
                );
            }
        }
    }

    #[test]
    fn rejects_bad_missing_and_duplicate_extensions() {
        let with = |extensions: &[&str]| LanguagePin {
            extensions: extensions.iter().map(|e| e.to_string()).collect(),
            ..pin()
        };
        for extensions in [
            &[][..],
            &["py"],
            &["."],
            &[".a/b"],
            &[".py", ".p y"],
            &[".abcdefghijklmnopq"],
        ] {
            let bad = with(extensions);
            assert!(
                Policy::from_toml(&pinned(&[("python", &bad)])).is_err(),
                "{extensions:?}"
            );
        }
        assert!(Policy::from_toml(&pinned(&[("cpp", &with(&[".c++", ".h_x", ".C-1"]))])).is_ok());

        // One extension, two packs: which one parses the file would depend on
        // their order.
        let both = pinned(&[("python", &pin()), ("stubs", &with(&[".pyi", ".py"]))]);
        assert!(Policy::from_toml(&both).is_err());
        assert!(Policy::from_toml(&pinned(&[("python", &with(&[".py", ".py"]))])).is_err());
        let apart = pinned(&[("python", &pin()), ("stubs", &with(&[".pyi"]))]);
        assert_eq!(Policy::from_toml(&apart).unwrap().languages.len(), 2);
    }

    #[test]
    fn rejects_unknown_and_missing_pin_fields() {
        let text = pinned(&[("python", &pin())]);
        assert!(Policy::from_toml(&format!("{text}command = \"x\"\n")).is_err());
        assert!(Policy::from_toml("[languages.python]\nextensions = [\".py\"]\n").is_err());
    }

    #[test]
    fn glob() {
        assert!(glob_match(
            "file:db/migration/*",
            "file:db/migration/V1__a.sql"
        ));
        assert!(glob_match("*Router*", "kotlin:app.Router#route()"));
        assert!(glob_match("a*b*c", "aXbYc"));
        assert!(!glob_match("a*b*c", "aXcYb"));
        assert!(!glob_match("ab*b", "ab"));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "exact2"));
    }
}
