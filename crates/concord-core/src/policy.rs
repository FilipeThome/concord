use serde::{Deserialize, Serialize};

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
