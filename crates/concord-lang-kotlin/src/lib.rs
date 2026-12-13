//! Kotlin front end for Concord.
//!
//! Extraction uses tree-sitter only; no compiler is involved, so edges are
//! approximate and carry a confidence (see `concord_graph::resolve_refs`).

mod extract;

use concord_core::Edge;
use concord_graph::{
    FileContext, FileFacts, LanguageAdapter, LanguageId, RawRef, SourceFile, SymbolIndex,
    resolve_refs,
};

/// Adapter for `.kt` files. Gradle scripts (`.kts`) belong to the artifacts
/// adapter.
pub struct KotlinAdapter;

impl LanguageAdapter for KotlinAdapter {
    fn language(&self) -> LanguageId {
        LanguageId("kotlin".into())
    }

    fn version(&self) -> u32 {
        // 2: data class `componentN()` symbols and destructuring references.
        // 3: destructuring in loops and lambdas; element types of collections.
        3
    }

    fn handles(&self, path: &str) -> bool {
        path.ends_with(".kt")
    }

    fn extract(&self, file: &SourceFile) -> anyhow::Result<FileFacts> {
        Ok(extract::extract(file.text))
    }

    fn resolve(&self, ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge> {
        resolve_refs(ctx, refs, index)
    }
}
