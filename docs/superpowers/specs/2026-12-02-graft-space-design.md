# Grafts that leave no space behind

## Why

Grafts exist to save disk, yet a machine running agents for a few weeks holds 70 GB of them. In one project: 68 landed archives and 15 dropped ones, the latest 2.9 GB (1.9 GB of it `node_modules`), plus 104 active grafts of which 52 are past their lease. 27 of those 52 are kept only by ignored build output, and 16 are already fully in `main`.

Three causes:

1. `merge` moves the whole checkout into `.retired/` instead of deleting it, though its commits are on the destination. `--discard-ignored`, which agents pass to get past the ignored-files refusal, keeps build output in that archive.
2. Archives never expire. Only a manual `prune --purge-archives DAYS --apply` deletes them.
3. Prune counts ignored files as dirty, and nothing runs prune unless asked, so abandoned grafts stay forever.

## The rule

An archive exists only while it holds work that exists nowhere else, and only for a limited time. Archives are something an agent keeps on purpose and comes back to, not a side effect of finishing.

Work that exists nowhere else: commits or refs that no primary branch contains (what `unmerged_refs` reports, filtered with `in_primary_branches` as `remove` already does), a stash, changes to tracked files, untracked files that are not ignored, `--include` copies the graft has changed, and nested Git repositories. Every other ignored file is disposable, whatever ignores it (`.gitignore`, `.git/info/exclude` or a global excludes file), and unchanged `--include` copies come from the primary. *(Builder check: in-primary commits, changed includes and nested repositories settled as my call.)*

## Goals

- A merged graft leaves no files behind.
- An abandoned graft is cleaned up without anyone running a command: deleted when it holds nothing unique, slimmed to just its changes when it does.
- Disk use from grafts stays bounded with default settings: nobody has to run `git config`, set a cron job or remember to purge.
- `merge --undo` and `restore` keep working for merged grafts.

## Non-goals

- The dependency cache, shared layers and `gc`.
- Archive compression or deduplication.

## Anti-goals

- Deleting work that exists nowhere else before its archive expires.
- Slowing down `add` or `merge`. Cleanup never runs in their critical path.
- Touching a locked graft, or one in the middle of an operation.

## Approaches considered

1. **Merged grafts leave nothing; dropped archives are lean and expire; prune runs on its own** (chosen). Meets "grafts never take up space". The cost: restoring a merged graft rebuilds it from the merged commit, without its old build output or ignored files.
2. Strip ignored files from every archive, keep archives otherwise as today. Smaller change, but archives still pile up without bound.
3. Delete archives on a timer only. Space still peaks between purges, and merged grafts keep costing space for no benefit.

## Design

### Merge

- Ignored files no longer block `merge`. They are deleted with the graft. `--discard-ignored` stays accepted, hidden, and does nothing, so existing scripts and agent prompts keep working.
- Tracked changes and untracked files still refuse with `local_changes`, as today.
- The `pre-archive` hooks run where they run today, before landing, and a failure still refuses the merge.
- Once the merge has landed, Graft deletes the graft directory if nothing unique remains. If the graft still holds work the merge did not take (a stash, other branches or tags, commits no primary branch contains), it is archived without its ignored files instead, and that archive ages like a dropped one. *(My call, from the rule.)* The record stays, with status `landed`, no archive path and the merge plan, so `merge --undo` (which needs only the plan) and `restore` keep working until the record expires.
- Deletion is crash-safe: the directory is first renamed aside, the same way `--purge-archives` sets an archive aside under `.retired/.purging-ID`, and a retry or the next cleanup finishes an interrupted deletion.

### Remove

- `remove` without `--discard` already refuses unless nothing unique is left, so it now deletes the graft instead of archiving it. The record stays as for a merged graft.
- `remove --discard` deletes ignored files, then archives the graft only if work that exists nowhere else remains. Otherwise it deletes it. The receipt says which happened; `recovery_lease` is returned either way.

### Restore

- Restoring an archive works as today and consumes the archive.
- Restoring a merged or removed graft that has no archive rebuilds it through the `add` path: same name, same branch, at the recorded tip (the merge plan's tip for a merged graft, the recorded HEAD for a removed one), with the original request's `sparse`, `history`, `include` and dependency choices. It returns a new active lease, as restore does today. Hooks run as for `add` (`post-add`), not `post-restore`.

### Prune

- Ignored files no longer make a graft `dirty`.
- An expired graft with nothing unique is deleted, its record kept as for a removed graft.
- An expired graft that holds unique work (uncommitted edits, untracked files, a stash, unmerged commits or refs) is **slimmed in place**: Graft deletes only its disposable ignored files and leaves the graft active with its lease and work. It is never archived or expired automatically; it stays in `list` until someone merges or removes it. Slimming needs the same idle check as archiving (no operation in progress), runs no hooks, and is reported in the prune entry. *(Decided in review.)*
- Locked grafts, grafts mid-operation and grafts whose hooks fail are kept untouched, as today.
- So automatic archives come only from `merge` leaving unique work behind; `remove --discard` is the deliberate way to archive.
- Archives and records of retired grafts expire a number of days after they were retired. Expiry deletes the archive (if any) and the record, using the existing `--purge-archives` machinery. Default 7 days, set in `.graftconfig`. `--purge-archives DAYS` still works for an explicit run.

### Cleanup without being asked

After `add`, `merge` and `remove` return, Graft starts a detached `prune --apply` for the project, including expiry. It runs at most once an hour per project (a timestamp under `.git/graft/`), holds the usual locks, and never delays or fails the command that started it. Its output goes to a log under `.git/graft/` that keeps only the last run. It runs the `pre-archive` hooks as a manual prune does. The MCP server does the same after its matching tools.

### Upgrading

The first cleanup after upgrading checks each existing archive against the rule. Landed archives with nothing unique are deleted at once. Every other archive, including landed ones with an `unmerged_head`, a stash or other refs, expires by the age it already has *(my call: the anti-goal forbids deleting unique work early)*, so the existing 70 GB goes away without action. The changelog says so in a bold note.

## Release

Behaviour changes for `merge`, `remove`, `restore` and prune, so this ships as 0.4.0. Update the README (line about archives, lifecycle diagram via `scripts/charts`), `docs/safety.md`, `docs/operations.md` (prune, restore, error codes, hooks), the man page and the MCP tool descriptions, and add changelog bullets under `Unreleased`.

## Left to the builder

- The `.graftconfig` key name and its exact semantics at 0, following existing key conventions.
- Record and receipt fields that describe "deleted, not archived" (for example `archive_path: null` plus a field naming what was kept), as long as `list` shows merged and removed grafts as restorable until they expire.
- How the detached cleanup process is spawned on each platform, and its throttle file format.
- Test coverage: unit tests in `registry.rs` and `workspace.rs` following the existing fixtures, and the e2e lifecycle suite.
