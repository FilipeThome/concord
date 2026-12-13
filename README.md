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
- A C compiler (tree-sitter and its WebAssembly runtime are built from C)
- Windows (MSVC): tree-sitter's C code must be compiled with
  `-DLIBWASM_STATIC`, or loading a language pack crashes. The repository's
  `.cargo/config.toml` sets it, so build from a checkout. `cargo install --git`
  does not read that file: set `CFLAGS_x86_64_pc_windows_msvc=-DLIBWASM_STATIC`
  (or the `aarch64` variant) in the environment first.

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

## Language packs

Kotlin and Java have hand-written adapters. Any other language with a
tree-sitter grammar can be added as a *language pack*: the grammar compiled to
WebAssembly plus its `tags.scm` query, both pinned by SHA-256 in
`concord.toml`.

```sh
concord lang list                          # built-in packs; pinned packs and whether they are installed
concord lang add python                    # a built-in pack: download, verify, pin in concord.toml
concord lang add python --from <dir>       # the same from files named by their SHA-256, offline
concord lang add mylang --grammar https://example.com/mylang.wasm \
    --tags https://example.com/tags.scm --ext .my   # a custom pack: hashes computed and printed
concord lang sync                          # install every pack pinned at the policy ref
concord lang sync --from <dir>             # the same from a directory, without network
```

Built-in packs: python, go, rust, javascript, typescript, tsx, c, cpp,
c_sharp, ruby, php.

`lang add` writes `[languages.<name>]` into the work-tree `concord.toml`. The
pack is inert until that file is committed on the policy ref (usually `main`);
then every machine runs `concord lang sync`. A repository that pins a pack
which is not installed is refused rather than indexed without it.

Downloads happen only in `lang add` and `lang sync`: `https` only, at most 3
redirects (each re-checked), connect, read and total timeouts, at most 16 MiB
per grammar and 256 KiB per tags query, `User-Agent: concord/<version>` and no
other identifying header. A grammar is only ever parsed inside a
`concord pack-worker` child process that is killed when it is too slow.
How packs change what agents see is in
[skills/concord/references/guide.md](skills/concord/references/guide.md).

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
| `concord-lang-generic` | Extraction for any tree-sitter WebAssembly grammar and tags query. |
| `concord-packs` | Built-in pack list, verified pack cache, worker protocol and pack adapter. |
| `concord-store` | Leases, fencing tokens and the graph cache in SQLite. |
| `concord-verify` | Merge-time check: trial merge, scope audit, semantic conflicts. |
| `concord-mcp` | The operations and the MCP stdio server. |
| `concord-cli` | The `concord` binary, the git hooks, the skill installer, pack downloads and the pack worker. |

Languages: Kotlin and Java, plus Gradle and Maven dependencies and Flyway
migrations, plus any language pinned as a language pack.
