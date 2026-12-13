//! Generic language front end for Concord: extraction from a tree-sitter
//! grammar compiled to WebAssembly and a `tags.scm` query.
//!
//! The crate is pure: no filesystem, no network, no process. The grammar runs
//! inside a WebAssembly store that cannot be interrupted from outside, so the
//! caller is expected to run an [`Extractor`] in a process it can kill.

#![forbid(unsafe_code)]

mod assemble;
mod error;

pub use error::ExtractError;

use assemble::{Hit, Role};
use concord_graph::FileFacts;
use std::ops::ControlFlow;
use std::time::{Duration, Instant};
use tree_sitter::{
    ParseOptions, ParseState, Parser, Query, QueryCursor, StreamingIterator, Tree, WasmStore,
    wasmtime::Engine,
};

/// Bump when the facts extracted from the same grammar, query and text
/// change, so that cached facts are invalidated.
pub const EXTRACTOR_VERSION: u32 = 1;

/// Bounds on the work one file may cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Longest accepted source text, in bytes.
    pub max_source_bytes: usize,
    /// Most query matches that may be in progress at once. Beyond it
    /// tree-sitter drops matches, which would give partial facts.
    pub max_matches: u32,
    /// Wall-clock time one parse may take. It is checked between parser
    /// steps and does not interrupt a grammar's external scanner.
    pub parse_budget: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_source_bytes: 2 * 1024 * 1024,
            max_matches: 65_536,
            parse_budget: Duration::from_secs(5),
        }
    }
}

/// One loaded language pack: a grammar and its tags query.
pub struct Extractor {
    /// Key prefix of every symbol, the pack name.
    name: String,
    /// Owns the WebAssembly store the grammar runs in.
    parser: Parser,
    query: Query,
    /// What each capture of `query` means, by capture index.
    roles: Vec<Role>,
    limits: Limits,
}

impl std::fmt::Debug for Extractor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Extractor")
            .field("name", &self.name)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// `^[a-z0-9][a-z0-9_-]{0,31}$`, the same rule the policy applies to pack
/// names. It also rules out an interior NUL, on which `load_language` panics.
fn valid_name(name: &str) -> bool {
    let tail_ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    match name.as_bytes() {
        [first, rest @ ..] => {
            (first.is_ascii_lowercase() || first.is_ascii_digit())
                && rest.len() <= 31
                && rest.iter().all(|b| tail_ok(*b))
        }
        [] => false,
    }
}

impl Extractor {
    /// Loads a grammar and compiles its tags query, with default [`Limits`].
    ///
    /// `name` is the grammar's exported name (`python`, `c_sharp`) and becomes
    /// the language prefix of every key. Every failure is an
    /// [`ExtractError`]: a bad name, bytes that are not this grammar, a query
    /// that does not compile against it.
    pub fn new(name: &str, grammar_wasm: &[u8], tags_query: &str) -> anyhow::Result<Extractor> {
        if !valid_name(name) {
            return Err(ExtractError::InvalidName(name.to_string()).into());
        }
        let grammar = |e: &dyn std::fmt::Display| ExtractError::Grammar {
            name: name.to_string(),
            reason: e.to_string(),
        };
        let engine = Engine::default();
        let mut store = WasmStore::new(&engine).map_err(|e| grammar(&e))?;
        let language = store
            .load_language(name, grammar_wasm)
            .map_err(|e| grammar(&e))?;
        let mut parser = Parser::new();
        parser.set_wasm_store(store).map_err(|e| grammar(&e))?;
        parser.set_language(&language).map_err(|e| grammar(&e))?;
        let query = Query::new(&language, tags_query).map_err(|e| ExtractError::Query {
            name: name.to_string(),
            reason: e.to_string(),
        })?;
        let roles = query
            .capture_names()
            .iter()
            .map(|capture| Role::of(capture))
            .collect();
        Ok(Extractor {
            name: name.to_string(),
            parser,
            query,
            roles,
            limits: Limits::default(),
        })
    }

    /// Replaces the bounds applied to every later [`Extractor::extract`].
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Extractor {
        self.limits = limits;
        self
    }

    /// Symbols, references and hashes of one file.
    ///
    /// The result depends only on the grammar, the query and `text`. A text
    /// over the size limit, a parse that ran out of budget and a query that
    /// exceeded the match limit are errors: partial facts are never returned.
    pub fn extract(&mut self, text: &str) -> anyhow::Result<FileFacts> {
        if text.len() > self.limits.max_source_bytes {
            return Err(ExtractError::SourceTooLarge {
                bytes: text.len(),
                max: self.limits.max_source_bytes,
            }
            .into());
        }
        let source = text.as_bytes();
        let tree = self.parse(source)?;

        let mut hits = Vec::new();
        let mut cursor = QueryCursor::new();
        cursor.set_match_limit(self.limits.max_matches);
        {
            let mut matches = cursor.matches(&self.query, tree.root_node(), source);
            while let Some(m) = matches.next() {
                let mut name = None;
                let mut tagged = None;
                for capture in m.captures() {
                    match self.roles.get(capture.index as usize) {
                        Some(Role::Name) => {
                            name.get_or_insert(capture.node);
                        }
                        Some(Role::Tagged(what)) => {
                            tagged.get_or_insert((capture.node, *what));
                        }
                        Some(Role::Other) | None => {}
                    }
                }
                if let (Some(name), Some((node, what))) = (name, tagged) {
                    hits.push(Hit { node, name, what });
                }
            }
        }
        if cursor.did_exceed_match_limit() {
            return Err(ExtractError::MatchLimitExceeded {
                limit: self.limits.max_matches,
            }
            .into());
        }
        Ok(assemble::facts(&self.name, source, hits))
    }

    fn parse(&mut self, source: &[u8]) -> Result<Tree, ExtractError> {
        let budget = self.limits.parse_budget;
        let started = Instant::now();
        let mut out_of_time = |_: &ParseState| {
            if started.elapsed() >= budget {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let options = ParseOptions::new().progress_callback(&mut out_of_time);
        let tree = self.parser.parse_with_options(
            &mut |offset, _| source.get(offset..).unwrap_or_default(),
            None,
            Some(options),
        );
        tree.ok_or_else(|| {
            // A stopped parse would otherwise resume on the next text.
            self.parser.reset();
            ExtractError::ParseStopped { budget }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::valid_name;

    #[test]
    fn grammar_names_follow_the_policy_rule() {
        for ok in ["python", "c_sharp", "tsx", "0a", "a-b", &"a".repeat(32)] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "Python",
            "_x",
            "-x",
            "a/b",
            "a:b",
            "a\0b",
            "a b",
            "é",
            &"a".repeat(33),
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn what_a_capture_means_comes_from_its_name() {
        use crate::assemble::{Role, What};
        use concord_core::SymbolKind;
        use concord_graph::RefKind;
        let def = |k| Role::Tagged(What::Def(k));
        let reference = |k| Role::Tagged(What::Ref(k));
        assert_eq!(Role::of("name"), Role::Name);
        assert_eq!(Role::of("doc"), Role::Other);
        assert_eq!(Role::of("definition.class"), def(SymbolKind::Class));
        assert_eq!(Role::of("definition.interface"), def(SymbolKind::Class));
        assert_eq!(Role::of("definition.module"), def(SymbolKind::Class));
        assert_eq!(Role::of("definition.function"), def(SymbolKind::Function));
        assert_eq!(Role::of("definition.method"), def(SymbolKind::Function));
        assert_eq!(Role::of("definition.constant"), def(SymbolKind::Property));
        assert_eq!(Role::of("reference.call"), reference(RefKind::Call));
        assert_eq!(Role::of("reference.class"), reference(RefKind::Type));
        assert_eq!(Role::of("reference.type"), reference(RefKind::Type));
        assert_eq!(
            Role::of("reference.implementation"),
            reference(RefKind::Super)
        );
        assert_eq!(Role::of("reference.send"), reference(RefKind::Type));
    }
}
