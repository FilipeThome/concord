# Working with Concord

Copy this section into the repository's `AGENTS.md` (or `CLAUDE.md`). It tells coding agents how to coordinate through Concord.

## Rules for agents

1. **Declare before you edit.** Call the `declare` tool (or `concord declare intent.json`) with:
   - `writes`: every symbol you will modify, each tagged `body`, `contract`, `add`, `delete` or `rename`.
   - `reads`: every function, class or type you will call or use, including the callees of any new code you add.
   - `base`: the commit your work starts from.
2. **Act on the verdict.**
   - `admit`: start. Keep the `lease_id` and `fencing_token`.
   - `admit_with_warning`: start, and read the reasons. They name the other agent and the dependency path.
   - `block`: do not edit. Re-plan around the conflict, or declare again with `"queue": true` and wait until `estimated_release`.
3. **Extend when the scope grows.** Before touching a symbol outside your grant, call `extend` with the extra writes and reads.
4. **Heartbeat on long tasks.** Call `heartbeat` before the lease's `expires_at`. An expired lease cannot be renewed; declare again.
5. **Export your lease for git.** Set `CONCORD_LEASE` and `CONCORD_TOKEN` in the environment you commit from. The pre-commit hook rejects a stale token.
6. **Verify before you request a merge.** Call `verify` with your branch, lease and token. Fix every semantic conflict it reports, then run the tests it lists.
7. **Release when you are done.** Call `release`, or pass `release: true` to `verify`, once the work is merged or abandoned.

## Change kinds

| Kind | Use when |
|---|---|
| `body` | Only the implementation changes. Callers are unaffected. |
| `contract` | The signature, visibility, annotations, thrown types or supertypes change. |
| `add` | The symbol does not exist yet. Give the key it will have, for example `kotlin:com.shop.IdempotencyStore`. |
| `delete` | The symbol is removed. |
| `rename` | The symbol gets a new name. |

A `body` write never conflicts with another agent's read. Declaring `contract` when you only change a body blocks other agents for no reason; declaring `body` when you change a contract is reported by `verify`.

## Symbol patterns

| Pattern | Matches |
|---|---|
| `kotlin:com.shop.OrderService#charge(Money,CardToken)` | One overload |
| `OrderService#charge` | Every overload of `charge` |
| `OrderService#*` | Every member of the class |
| `com.shop.OrderService` | The class and its members |
| `src/main/kotlin/com/shop/OrderService.kt` | The file and everything in it |
| `flyway:12@db/migration`, `flyway:12` | A migration version in one directory; in every directory |
| `gradle:org.x:lib`, `maven:org.x:lib` | A build dependency |

Use `query` with `kind: "resolve"` to see what a pattern matches, `callers` or `closure` to see who depends on a symbol, and `holders` to see who holds it.

## Limits to know

- **New callers need a declared read.** Admission sees a new caller only through your `reads`. If you add a call to `OrderService#charge` without listing it, another agent can change that contract in parallel and the conflict is caught only by `verify`.
- **Edges are approximate.** Concord resolves references without a compiler. Low-confidence edges produce warnings, not blocks.
- **Latency.** The 100 ms admission target applies to the long-lived `concord mcp` process, which keeps the graph in memory. Each `concord` CLI call loads the snapshot from disk first.
- **Queued intents** are re-checked when a lease is released, using the resolution stored when they were declared and the policy current at release time.
- **Policy is committed.** Admission reads `concord.toml` from one shared ref: `CONCORD_POLICY_REF`, or the git config key `concord.policyRef`, or `main`, `master` or `origin/HEAD`, whichever exists first. In a repository with none of these, the branch checked out at the first Concord call is recorded in `concord.policyRef` (all work trees share it). An uncommitted edit, or a commit on an agent's own branch, changes nothing. `verify` reads the policy from the target branch, never from the branch under verification.
- **Migrations.** Each directory of migrations is a history of its own. Adding `db/migration/V12__x.sql` also claims `flyway:12@db/migration`, so two agents adding the same version to one directory are blocked even when the file names differ, and the same version in another vendor or service directory is free. `V2`, `V02` and `V2_0` are the same version. Declare a new migration by its file path; `flyway:12` without a directory is refused for a new version and matches every directory for an existing one. `verify` reports a `duplicate_migration` when a merge would leave two files with one version in one directory.
- **Build files.** Gradle dependencies are read line by line: coordinates in quotes (also inside `platform(...)`), `id(...)` and `kotlin(...)` plugins, `kotlin("stdlib")`, and version catalog accessors (`libs.x.y`, keyed `gradle:catalog:libs.x.y`). A library declared by coordinate in one file and through a catalog alias in another is two symbols. Only call lines are read (`implementation(...)`, `api '...'`), not assignments or property access, and a declaration split over several lines is not seen.
- **Readers inside a closure.** When another agent changes a contract and you read a symbol that depends on it, you get `admit_with_warning` with rule `closure_read`: the symbol you read may have to change to adapt. It never blocks, not even on a hot symbol, and `closure_read = 0` turns it off. A `concord.toml` that sets `closure_read` is rejected as an unknown key by Concord builds older than the rule: upgrade every agent's binary before you set it.
- **Removed tests.** `verify` lists in `removed_tests` the test classes that cover a change and do not exist after the merge. With `--run-tests` that fails the check, unless your lease declared the test, its class or its file as `delete` or `rename`.
- **Shared names.** When two files declare the same build dependency, or two modules the same class name, declare the file you edit, not the shared key: every file that gains or changes the declaration needs its own grant, as strong as the change.
- **Deletes, renames and moves.** `contract` on a symbol does not cover deleting or renaming it; declare `delete` or `rename`, or hold its class or file with `contract`. A file that goes away needs `delete` or `rename` on the file. A renamed symbol that lands in another file needs a grant on that file too. Renaming a class whose file is renamed with it (always the case in Java) needs the old file declared `rename` or `delete` and the new file `add`.
- **Modes, links and submodules.** A mode change, a symbolic link and a submodule pointer are changes of their `file:` symbol and are audited like any file. Links and submodules are never parsed as source. With clean/smudge filters, what is committed is what counts.
- **Destructuring.** `val (a, b) = x`, `for ((a, b) in xs)` and `xs.forEach { (a, b) -> }` are linked to the data class's `componentN()`. When the type is visible in the file (a typed name, a constructor call, the element type of a typed collection) the link is exact; otherwise it is made by name at low confidence, like any call on an unknown receiver.

## Setup

```sh
cargo install --path crates/concord-cli   # installs the `concord` binary
concord index                             # build the graph for HEAD
concord hooks install                     # pre-commit and pre-push hooks
```

MCP client configuration:

```json
{ "mcpServers": { "concord": { "command": "concord", "args": ["mcp"] } } }
```

`concord.toml` at the repository root (every key is optional):

```toml
block_threshold = 0.6     # severity at or above which an intent is blocked
warn_threshold = 0.25     # severity at or above which it is admitted with a warning
max_hops = 2              # hop limit of the impact closure
min_confidence = 0.25     # paths below this confidence are not followed
strict = false            # true: undeclared writes fail verify and the commit hook
hot_symbols = ["file:build.gradle.kts", "flyway:*"]   # any overlap blocks

[weights]
write_write = 1.0
contract_read = 1.0
contract_closure = 0.9
delete_rename_reference = 1.0
closure_read = 0.4        # advisory: a read inside another intent's impact closure

[verify]
target = "main"
test_command = ["./gradlew", "test"]   # argument vector, run without a shell
test_arg = "--tests"                   # placed before each selected test class
# Maven: test_command = ["mvn", "test"], test_arg = "-Dtest=", test_join = ","
```

Requirements: git 2.38 or later on `PATH`. State is kept in `.concord/` next to the repository's `.git` directory and is shared by all its work trees.
