//! Language packs for Concord: the built-in list, the hash-verified cache,
//! the worker protocol and the adapter that extracts through a child process.
//!
//! A pack is a tree-sitter grammar compiled to WebAssembly plus a tags query,
//! both pinned by SHA-256. This crate never parses and never downloads: the
//! grammar runs in a worker process that this crate only starts, feeds and
//! kills, so a grammar that loops forever costs one timeout and nothing else.

#![forbid(unsafe_code)]

mod adapter;
mod builtin;
mod cache;
mod client;
mod protocol;

pub use adapter::{
    PackAdapter, RESERVED_EXTENSIONS, RESERVED_NAMES, adapters_for, extension_taken,
};
pub use builtin::{builtin, builtin_pin};
pub use cache::{Cache, MAX_PACK_FILE_BYTES, sha256_hex};
pub use client::{Client, ExtractError, FileFailure, Timeouts};
pub use protocol::{
    FrameError, MAX_FRAME_BYTES, PROTOCOL_VERSION, Ready, Request, Response, read_frame, serve,
    write_frame,
};
