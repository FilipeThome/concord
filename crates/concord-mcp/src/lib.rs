//! Concord operations and the MCP server.
//!
//! [`ops::Repo`] implements the six operations (declare, extend, heartbeat,
//! release, verify, query) plus index, status and the commit-hook check. The
//! CLI and the MCP server both call it, so they cannot diverge.

pub mod ops;
pub mod server;
