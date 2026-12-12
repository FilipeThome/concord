//! MCP over stdio: newline-delimited JSON-RPC 2.0.
//!
//! Only protocol messages are written to the output; diagnostics go to
//! stderr. Tool arguments are data: they are deserialized into typed
//! requests and never reach a shell.

use crate::ops::{ExtendRequest, QueryRequest, Repo};
use anyhow::{Result, anyhow};
use concord_core::Intent;
use concord_verify::VerifyRequest;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{BufRead, Write};

const PROTOCOL_VERSION: &str = "2025-06-18";

fn write_decl() -> Value {
    json!({
        "type": "object",
        "properties": {
            "symbol": {"type": "string", "description": "Symbol pattern: a key, `Type#member`, `Type#*`, a file path, or a new key for `add`"},
            "change": {"type": "string", "enum": ["body", "contract", "add", "delete", "rename"]}
        },
        "required": ["symbol", "change"]
    })
}

/// The six operations as MCP tools.
fn tools() -> Value {
    let strings = json!({"type": "array", "items": {"type": "string"}});
    json!([
        {
            "name": "declare",
            "description": "Declare an intent before editing. Returns admit, admit_with_warning or block, with the lease id and fencing token when admitted. List every symbol you will modify in `writes` and every API you will call in `reads`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "base": {"type": "string", "description": "Commit the work starts from"},
                    "description": {"type": "string"},
                    "writes": {"type": "array", "items": write_decl()},
                    "reads": strings,
                    "ttl_seconds": {"type": "integer", "minimum": 1},
                    "queue": {"type": "boolean", "description": "When blocked, wait in the queue instead of being rejected"}
                },
                "required": ["agent", "base"]
            }
        },
        {
            "name": "extend",
            "description": "Add symbols to an active intent. Returns the verdict for the added symbols only.",
            "inputSchema": {
                "type": "object",
                "properties": {"lease_id": {"type": "string"}, "writes": {"type": "array", "items": write_decl()}, "reads": strings},
                "required": ["lease_id"]
            }
        },
        {
            "name": "heartbeat",
            "description": "Renew a lease. Returns the new expiry.",
            "inputSchema": {
                "type": "object",
                "properties": {"lease_id": {"type": "string"}, "ttl_seconds": {"type": "integer", "minimum": 1}},
                "required": ["lease_id"]
            }
        },
        {
            "name": "release",
            "description": "End an intent (merged or abandoned). Returns the queued intents that were granted as a result.",
            "inputSchema": {"type": "object", "properties": {"lease_id": {"type": "string"}}, "required": ["lease_id"]}
        },
        {
            "name": "verify",
            "description": "Merge-time validation of a branch: undeclared writes, semantic conflicts with the target branch, tests to run. Call before requesting a merge.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": {"type": "string"},
                    "target": {"type": "string", "description": "Defaults to verify.target in concord.toml"},
                    "lease": {"type": "string"},
                    "token": {"type": "integer"},
                    "release": {"type": "boolean"},
                    "run_tests": {"type": "boolean"}
                },
                "required": ["branch"]
            }
        },
        {
            "name": "query",
            "description": "Explain the graph: what a pattern resolves to, callers, callees, impact closure, or who holds a symbol.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["resolve", "callers", "callees", "closure", "holders"]},
                    "symbol": {"type": "string"},
                    "rev": {"type": "string"},
                    "hops": {"type": "integer", "minimum": 0}
                },
                "required": ["kind", "symbol"]
            }
        }
    ])
}

fn to_value<T: Serialize>(v: Result<T>) -> Result<Value> {
    Ok(serde_json::to_value(v?)?)
}

/// Runs one tool. `name` selects among a fixed set; `args` is deserialized
/// into that operation's request type.
pub fn call_tool(repo: &mut Repo, name: &str, args: Value) -> Result<Value> {
    let lease_id = |args: &Value| -> Result<String> {
        args.get("lease_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("lease_id is required"))
    };
    match name {
        "declare" => {
            let intent: Intent = serde_json::from_value(args)?;
            to_value(repo.declare(&intent))
        }
        "extend" => {
            let req: ExtendRequest = serde_json::from_value(args)?;
            to_value(repo.extend(&req))
        }
        "heartbeat" => {
            let ttl = args.get("ttl_seconds").and_then(Value::as_u64);
            to_value(repo.heartbeat(&lease_id(&args)?, ttl))
        }
        "release" => to_value(repo.release(&lease_id(&args)?)),
        "verify" => {
            let mut args = args;
            if args.get("target").is_none_or(Value::is_null) {
                args["target"] = json!("");
            }
            let req: VerifyRequest = serde_json::from_value(args)?;
            to_value(repo.verify(&req))
        }
        "query" => {
            let req: QueryRequest = serde_json::from_value(args)?;
            to_value(repo.query(&req))
        }
        other => Err(anyhow!("unknown tool `{other}`")),
    }
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Handles one JSON-RPC message. Returns `None` for notifications.
pub fn handle(repo: &mut Repo, line: &str) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
    };
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // A message without an id is a notification and gets no answer.
    let id = msg.get("id").cloned()?;
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "concord", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Declare an intent before editing code and verify before requesting a merge."
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(repo, name, args) {
                Ok(v) => {
                    json!({"content": [{"type": "text", "text": v.to_string()}], "structuredContent": v, "isError": false})
                }
                Err(e) => {
                    json!({"content": [{"type": "text", "text": format!("{e:#}")}], "isError": true})
                }
            }
        }
        _ => return Some(error(id, -32601, &format!("method not found: {method}"))),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Serves MCP until the input ends.
pub fn serve(repo: &mut Repo, input: impl BufRead, mut output: impl Write) -> Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle(repo, &line) {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
    }
    Ok(())
}
