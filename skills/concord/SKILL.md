---
name: concord
description: Coordinate parallel coding agents through Concord. Declare the symbols you will change before you edit, act on the admit or block verdict, and verify before you request a merge. Use before editing code in a repository that has a concord.toml, Concord git hooks, or a `concord` MCP server.
---

<!-- concord skill (managed by `concord skill install`) -->

# Working with Concord

Concord is admission control for agents that work on one repository in parallel. You declare what you will change, Concord answers `admit`, `admit_with_warning` or `block`, and an admitted intent holds a lease until you release it.

Use the `concord` MCP tools when your client has them. Otherwise run the `concord` command; each rule gives both forms. If neither is available, tell the user that Concord is not installed and do not edit files it protects.

## Rules

1. **Declare before you edit.** Call `declare` (CLI: `concord declare intent.json`, or `concord declare -` with the JSON on standard input):

   ```json
   {
     "agent": "your-name",
     "base": "HEAD",
     "description": "add idempotency to charge",
     "writes": [{ "symbol": "OrderService#charge", "change": "contract" }],
     "reads": ["Gateway#authorize"]
   }
   ```

   - `writes`: every symbol you will modify, each tagged `body`, `contract`, `add`, `delete` or `rename`.
   - `reads`: every function, class or type you will call or use, including the callees of new code.
   - `base`: the commit your work starts from.
2. **Act on the verdict.**
   - `admit`: start. Keep the `lease_id` and `fencing_token`.
   - `admit_with_warning`: start, and read the reasons. They name the other agent and the dependency path.
   - `block`: do not edit. Plan around the conflict, or declare again with `"queue": true` and wait until `estimated_release`.
3. **Extend when the scope grows.** Before you touch a symbol outside your grant, call `extend` (CLI: `concord extend --lease <id> --write '<symbol>=<change>' --read <symbol>`).
4. **Heartbeat on long tasks.** Call `heartbeat` before the lease's `expires_at` (CLI: `concord heartbeat --lease <id>`). An expired lease cannot be renewed; declare again.
5. **Export your lease for git.** Set `CONCORD_LEASE` and `CONCORD_TOKEN` in the environment you commit from. The pre-commit hook rejects a stale token.
6. **Verify before you request a merge.** Call `verify` with your branch, lease and token (CLI: `concord verify --branch <branch> --lease <id> --token <token>`). Fix every semantic conflict it reports, then run the tests it lists.
7. **Release when you are done.** Call `release` (CLI: `concord release --lease <id>`), or pass `release: true` to `verify`, once the work is merged or abandoned.

## Choosing the change kind

Use `body` when only the implementation changes and `contract` when the signature, visibility, annotations, thrown types or supertypes change. Use `add` for a symbol that does not exist yet, and `delete` or `rename` when it goes away or changes name. Declaring `contract` for a body change blocks other agents for no reason. Declaring `body` for a contract change is reported by `verify`.

## Looking before you declare

- `query` with `kind: "resolve"` shows what a pattern matches (CLI: `concord query resolve <symbol>`).
- `query` with `callers`, `callees` or `closure` shows what depends on a symbol.
- `query` with `holders` shows who holds it (CLI: `concord why <symbol>`). `concord status` lists every lease and the queue.

The CLI prints JSON and exits 0 on success, 2 when the answer is no (a blocked intent, a failed verification, a rejected commit) and 1 on an error.

## Reference

Symbol patterns, the limits of the analysis, setup and `concord.toml` are in `references/guide.md` of the Concord skill. `concord skill install` puts the skill in `.agents/skills/concord/` and `.claude/skills/concord/`. Read the guide before you declare a migration, a build dependency, a delete, a rename or a file move.
