//! Java front end for Concord.
//!
//! Extraction uses tree-sitter only. Overloads are keyed by erased parameter
//! types, constructors belong to the class contract, and Spring wiring
//! (`@Autowired` fields, `@Bean` methods) is recorded as annotation
//! references, which resolve to `references` edges.

mod extract;

use concord_core::Edge;
use concord_graph::{
    FileContext, FileFacts, LanguageAdapter, LanguageId, RawRef, SourceFile, SymbolIndex,
    resolve_refs,
};

/// Adapter for `.java` files.
pub struct JavaAdapter;

impl LanguageAdapter for JavaAdapter {
    fn language(&self) -> LanguageId {
        LanguageId("java".into())
    }

    fn version(&self) -> u32 {
        1
    }

    fn handles(&self, path: &str) -> bool {
        path.ends_with(".java")
    }

    fn extract(&self, file: &SourceFile) -> anyhow::Result<FileFacts> {
        Ok(extract::extract(file.text))
    }

    fn resolve(&self, ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge> {
        resolve_refs(ctx, refs, index)
    }
}
