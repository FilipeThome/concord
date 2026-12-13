use concord_core::LanguagePin;

/// One row of the built-in list. Every hash was computed from the file at
/// its URL and the pair was checked to load and to answer a tags query.
struct Row {
    name: &'static str,
    extensions: &'static [&'static str],
    grammar: &'static str,
    grammar_sha256: &'static str,
    tags: &'static str,
    tags_sha256: &'static str,
}

const ROWS: &[Row] = &[
    Row {
        name: "python",
        extensions: &[".py"],
        grammar: "https://github.com/tree-sitter/tree-sitter-python/releases/download/v0.25.0/tree-sitter-python.wasm",
        grammar_sha256: "16108b50df4ee9a30168794252ab55e7c93bfc5765d7fa0aa3e335752c515f47",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-python/v0.25.0/queries/tags.scm",
        tags_sha256: "d0f3e577878167bfabc30e526e497bce58d1699b9bcabf8ab3a50698efb5ca3e",
    },
    Row {
        name: "go",
        extensions: &[".go"],
        grammar: "https://github.com/tree-sitter/tree-sitter-go/releases/download/v0.25.0/tree-sitter-go.wasm",
        grammar_sha256: "9504573f352b20be7f2f1911754d710622aedc15afff16d5ed8fb5645681aee7",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-go/v0.25.0/queries/tags.scm",
        tags_sha256: "d1a9b1f678fe0278b85054e2dc56a28ef26aa478b8c88fb2b0dd83cdcdb9db35",
    },
    Row {
        name: "rust",
        extensions: &[".rs"],
        grammar: "https://github.com/tree-sitter/tree-sitter-rust/releases/download/v0.24.2/tree-sitter-rust.wasm",
        grammar_sha256: "24c89bd9252255e4aebbcbd7d2d308bd92c86dd95a130fdc80efa49577b8d738",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-rust/v0.24.2/queries/tags.scm",
        tags_sha256: "f22867fdebde5cb091861c08d34690dc2540f4318068bf81be9f6b0d348ab8c1",
    },
    Row {
        name: "javascript",
        extensions: &[".js", ".mjs", ".cjs", ".jsx"],
        grammar: "https://github.com/tree-sitter/tree-sitter-javascript/releases/download/v0.25.0/tree-sitter-javascript.wasm",
        grammar_sha256: "5fb488d0cabb4775a594bab85682de5ad6ce83c0d6ac997a9f82dd084d571240",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-javascript/v0.25.0/queries/tags.scm",
        tags_sha256: "6ef988cce5a428a15b5460e3ee96f1478705f965fc6e848a91a18bfa6c6f0212",
    },
    Row {
        name: "typescript",
        extensions: &[".ts", ".mts", ".cts"],
        grammar: "https://github.com/tree-sitter/tree-sitter-typescript/releases/download/v0.23.2/tree-sitter-typescript.wasm",
        grammar_sha256: "778025db5a8be0e70f8ccc3671e486dfeddd048c25d9e8a70c26de2e1bf6f97d",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-typescript/v0.23.2/queries/tags.scm",
        tags_sha256: "b391288bcc71b513a5df7c9bb232d8bc7418d7e274b125aa0aa4bdd6121a0338",
    },
    Row {
        name: "tsx",
        extensions: &[".tsx"],
        grammar: "https://github.com/tree-sitter/tree-sitter-typescript/releases/download/v0.23.2/tree-sitter-tsx.wasm",
        grammar_sha256: "79e5da75ea62855a0cd67177685f0164eac87d5f630b3cbe1e0a099751ad30f8",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-typescript/v0.23.2/queries/tags.scm",
        tags_sha256: "b391288bcc71b513a5df7c9bb232d8bc7418d7e274b125aa0aa4bdd6121a0338",
    },
    Row {
        name: "c",
        extensions: &[".c", ".h"],
        grammar: "https://github.com/tree-sitter/tree-sitter-c/releases/download/v0.24.2/tree-sitter-c.wasm",
        grammar_sha256: "83e8d7902b9d7f8c7c5cd4bd9acb5c7eb5faf42c09f85546b183964d3b5f48f9",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-c/v0.24.2/queries/tags.scm",
        tags_sha256: "774ca67cfe23b0e0d1d3a4f01788049a822beb1311feee72b20a595a37be1e28",
    },
    Row {
        name: "cpp",
        extensions: &[".cc", ".cpp", ".cxx", ".hpp", ".hh", ".hxx"],
        grammar: "https://github.com/tree-sitter/tree-sitter-cpp/releases/download/v0.23.4/tree-sitter-cpp.wasm",
        grammar_sha256: "174eb0deb75b2ec7881bcacda9f995648d8e683956e5c2267e69ab6dc503fcbf",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-cpp/v0.23.4/queries/tags.scm",
        tags_sha256: "029731ca946e32f919491d9f76c85a50e5deb5ad1934e37fd6849312c0d4a705",
    },
    Row {
        name: "c_sharp",
        extensions: &[".cs"],
        grammar: "https://github.com/tree-sitter/tree-sitter-c-sharp/releases/download/v0.24.0/tree-sitter-c_sharp.wasm",
        grammar_sha256: "e137386fcdfc2562a058f8048c76ab77b0663a318cb62d8026cd4d2e94944231",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-c-sharp/v0.24.0/queries/tags.scm",
        tags_sha256: "4ed08da0162ecd48206ac34bebe7ea9757a8c7b617f6ad8f70c168d685d514fe",
    },
    Row {
        name: "ruby",
        extensions: &[".rb"],
        grammar: "https://github.com/tree-sitter/tree-sitter-ruby/releases/download/v0.23.1/tree-sitter-ruby.wasm",
        grammar_sha256: "09a96427d7c72f0613ed470cd9812223fc4a91d6a9c025c0235cc6bd59ff96f4",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-ruby/v0.23.1/queries/tags.scm",
        tags_sha256: "ed1e7dc07a95b87aef267e7f9715c6717a70f09efbd7b6f48bbd51c7b7510cf3",
    },
    Row {
        name: "php",
        extensions: &[".php"],
        grammar: "https://github.com/tree-sitter/tree-sitter-php/releases/download/v0.25.2/tree-sitter-php.wasm",
        grammar_sha256: "481279390e8643a5072d86662c393961102ee97f69feaedf34082a3a88f223ec",
        tags: "https://raw.githubusercontent.com/tree-sitter/tree-sitter-php/v0.25.2/queries/tags.scm",
        tags_sha256: "4ac5e30f99f3abe5417dcb42219e0790c66f9b4bb3be071bc60160dd012f3cd8",
    },
];

impl Row {
    fn pin(&self) -> LanguagePin {
        LanguagePin {
            extensions: self.extensions.iter().map(|e| (*e).to_owned()).collect(),
            grammar: self.grammar.to_owned(),
            grammar_sha256: self.grammar_sha256.to_owned(),
            tags: self.tags.to_owned(),
            tags_sha256: self.tags_sha256.to_owned(),
        }
    }
}

/// The packs Concord knows by name, in a fixed order. The name is the
/// grammar's exported name, which is what the grammar loader needs.
///
/// Being listed here installs nothing: a pack takes effect only once its pin
/// is committed in `concord.toml` and its files are in the cache.
pub fn builtin() -> Vec<(&'static str, LanguagePin)> {
    ROWS.iter().map(|row| (row.name, row.pin())).collect()
}

/// The built-in pin called `name`.
pub fn builtin_pin(name: &str) -> Option<LanguagePin> {
    ROWS.iter().find(|row| row.name == name).map(Row::pin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_built_in_entry_passes_the_validation_of_a_policy_pin() {
        let all = builtin();
        assert_eq!(all.len(), 11);
        for (name, pin) in &all {
            pin.validate(name).unwrap();
            for url in [&pin.grammar, &pin.tags] {
                assert!(url.starts_with("https://"), "{name}: {url}");
            }
            for hash in [&pin.grammar_sha256, &pin.tags_sha256] {
                assert_eq!(hash.len(), 64, "{name}");
                assert!(
                    hash.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn built_in_names_and_extensions_are_claimed_once() {
        let all = builtin();
        let names: BTreeSet<&str> = all.iter().map(|(name, _)| *name).collect();
        assert_eq!(names.len(), all.len());
        let extensions: Vec<&String> = all.iter().flat_map(|(_, pin)| &pin.extensions).collect();
        let unique: BTreeSet<&String> = extensions.iter().copied().collect();
        assert_eq!(unique.len(), extensions.len());
        // Kotlin and Java keep their hand-written adapters.
        assert!(!unique.iter().any(|e| *e == ".kt" || *e == ".java"));
    }

    #[test]
    fn a_built_in_pin_is_found_by_name() {
        let python = builtin_pin("python").unwrap();
        assert_eq!(python.extensions, [".py"]);
        assert_eq!(
            python.grammar_sha256,
            "16108b50df4ee9a30168794252ab55e7c93bfc5765d7fa0aa3e335752c515f47"
        );
        assert_eq!(builtin_pin("c_sharp").unwrap().extensions, [".cs"]);
        assert_eq!(builtin_pin("cobol"), None);
    }
}
