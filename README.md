# Concord

Semantic admission control for parallel coding agents.

Agents declare what they intend to change before they edit. Concord maps the
declaration to code symbols, follows the dependency graph, and answers
`admit`, `admit_with_warning` or `block`. A granted intent holds a lease with
a fencing token. At merge time `concord verify` checks the branch against
what was declared and against what the target branch changed meanwhile.

The design is in `Concord semantic admission control for parallel coding agents.docx`.
How agents use it, and its limits, are in [docs/AGENTS.md](docs/AGENTS.md).

## Requirements

- Rust 1.85 or later
- git 2.38 or later on `PATH`
- Optional: [Mergiraf](https://mergiraf.org) on `PATH`; `concord hooks install`
  then configures it as the merge driver for Kotlin and Java

## Build and test

```sh
cargo build --release
cargo test --workspace
cargo test --release -p concord-cli --test latency -- --ignored --nocapture
```

The last command measures the round trip of `declare` against a running
`concord mcp` process (design target: under 100 ms).

## Use

```sh
cargo install --path crates/concord-cli
concord index            # build the graph for HEAD
concord hooks install    # pre-commit and pre-push hooks
concord mcp              # serve the six operations as MCP tools over stdio
```

## Crates

| Crate | Purpose |
|---|---|
| `concord-core` | Intents, conflict rules, impact closure, policy. No I/O. |
| `concord-graph` | Symbol graph, snapshots per git tree, git access. |
| `concord-lang-kotlin`, `concord-lang-java` | Symbol and reference extraction with tree-sitter. |
| `concord-store` | Leases, fencing tokens and the graph cache in SQLite. |
| `concord-verify` | Merge-time check: trial merge, scope audit, semantic conflicts. |
| `concord-mcp` | The operations and the MCP stdio server. |
| `concord-cli` | The `concord` binary and the git hooks. |

Languages: Kotlin and Java, plus Gradle and Maven dependencies and Flyway
migrations.
