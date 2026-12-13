# Concord

Semantic admission control for parallel coding agents.

Agents declare what they intend to change before they edit. Concord maps the
declaration to code symbols, follows the dependency graph, and answers
`admit`, `admit_with_warning` or `block`. A granted intent holds a lease with
a fencing token. At merge time `concord verify` checks the branch against
what was declared and against what the target branch changed meanwhile.

The design is in `Concord semantic admission control for parallel coding agents.docx`.
How agents use it is in the skill, [skills/concord/SKILL.md](skills/concord/SKILL.md);
its limits are in [skills/concord/references/guide.md](skills/concord/references/guide.md).

## Requirements

- Rust 1.89 or later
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
concord skill install    # teach the agents that work here to use Concord
concord mcp              # serve the six operations as MCP tools over stdio
```

MCP client configuration:

```json
{ "mcpServers": { "concord": { "command": "concord", "args": ["mcp"] } } }
```

## Agent skill

`skills/concord` is a skill in the open Agent Skills format (`SKILL.md` with
`name` and `description` front matter). It teaches a coding agent the Concord
workflow through the MCP tools or the CLI.

```sh
concord skill install                      # .agents/skills/concord and .claude/skills/concord in this repository
concord skill install --global             # the same two directories under your home directory
concord skill install --dir <skills-dir>   # <skills-dir>/concord, for an agent that looks elsewhere
concord skill install --agents-md          # also the rules in AGENTS.md, for an agent without skills
```

Running it again updates the installed copy. A file of the same name that is
not the Concord skill is kept unless you pass `--force`. With `strict = true`
in `concord.toml`, declare the installed files (`add` when they are new) before
you commit them.

Without the binary, copy the `skills/concord` directory into your agent's
skills directory.

## Crates

| Crate | Purpose |
|---|---|
| `concord-core` | Intents, conflict rules, impact closure, policy. No I/O. |
| `concord-graph` | Symbol graph, snapshots per git tree, git access. |
| `concord-lang-kotlin`, `concord-lang-java` | Symbol and reference extraction with tree-sitter. |
| `concord-store` | Leases, fencing tokens and the graph cache in SQLite. |
| `concord-verify` | Merge-time check: trial merge, scope audit, semantic conflicts. |
| `concord-mcp` | The operations and the MCP stdio server. |
| `concord-cli` | The `concord` binary, the git hooks and the skill installer. |

Languages: Kotlin and Java, plus Gradle and Maven dependencies and Flyway
migrations.
