# Grafts That Leave No Space Behind Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Merged, removed and abandoned grafts stop using disk: they are deleted when nothing in them is unique, archived lean when something is, archives and records expire, and cleanup runs on its own in a detached process.

**Architecture:** One rule, `space::unique_work`, decides what is unique. Retirement gains a second journaled path beside `Retire`: `Discard`, which renames the graft (or an old archive) aside to `.retired/.discarding-<id>` and finalizes a retired record with no archive. Every tree is deleted later, outside the project lock, by `registry::delete_set_aside`, which the detached `prune --apply --background` (spawned after `add`, `merge` and `remove`) or a manual `prune --apply` runs. Restore of a deleted graft replays the original `add` request at the recorded HEAD.

**Tech Stack:** Rust 1.89 (anyhow, serde, clap, schemars, rmcp), Git CLI, Node 24 e2e suite (`e2e/*.ts`).

**Spec:** `docs/superpowers/specs/2026-12-02-graft-space-design.md`

## Global Constraints

- Work only in this graft: `/Users/michaelprince/Documents/Development/Development/Personal/git-graft.graft/space-lifecycle`. Ordinary Git; never `git worktree`, never the primary checkout.
- Commit messages: one plain sentence in the repository's style (for example "Delete merged grafts instead of archiving them"). No `Co-Authored-By` or any attribution trailer.
- Build env (Forge's sandbox blocks sccache and registry writes): run `cargo fetch --locked` once from a normal shell; then every cargo command as `RUSTC_WRAPPER="" CARGO_BUILD_BUILD_DIR=target/build cargo <cmd> --offline …`. For `npm test` also set `CARGO_NET_OFFLINE=true npm_config_cache=$PWD/target/npm-cache`.
- Per task: `cargo fmt --all --check`, `cargo clippy --locked --all-targets --offline -- -D warnings`, the task's unit tests, and the e2e group the task names (`node e2e/run.ts --group <group>`). Full `cargo test --locked --offline` and `npm test` run once, in Task 11.
- Release is **0.4.0**. Default expiry **7 days**. Background cleanup at most **once an hour** per project (`THROTTLE_SECS = 3600`).
- Work that exists nowhere else: commits or refs no primary branch contains (`unmerged_refs` filtered by `in_primary_branches`), a stash, tracked changes, untracked non-ignored files, `--include` copies the graft changed, nested Git repositories, external linked checkouts. Every other ignored file is disposable.
- Never delete unique work before its archive expires. Never touch a locked graft, a graft with a journal (`transition`), a pending merge plan, a Git operation in progress, or a held graft lock.
- Every deletion is set aside first (rename within `.retired/`, same filesystem), then deleted; an interrupted deletion is finished by the next cleanup. Never follow a symbolic link or reparse point: move links themselves, delete only real directories (`set_aside()`), rely on `fs::remove_dir_all`'s no-follow behaviour.
- `add` and `merge` never delete trees and never wait for cleanup: they rename aside, print their reply, then start the detached process.
- MCP hosts without `--allow-exec` never cause a hook to run, including through background cleanup.
- Records written by 0.4.0 are not readable by 0.3.0 (retired records without an archive); say "Don't downgrade afterwards" in the upgrade note.
- Changelog per CONTRIBUTING: one bullet per change, under 40 words, no error codes or JSON fields, bold upgrade note at the top of `## [Unreleased]`. Docs voice: short, plain, see existing `docs/*.md`.

## Review Focus

- **Squash merge** (`merge --squash`): the graft's commits are in no primary branch, yet the merge took them; the graft must be deleted, not archived. Test: Task 5 `squash_merge_deletes_the_graft` (e2e) and Task 3 `the_merged_tip_counts_as_merged`.
- **An edited `--include` copy** (such as `.env` changed in the graft): ignored but unique; merge archives it, plain `remove` refuses, prune keeps it while slimming. Tests: Task 3 `changed_include_copies_are_unique_and_kept_by_discards`, Task 5 e2e `merge archives an edited include copy`.
- **An ignored symlink to a directory outside the graft** (`build -> /elsewhere`): discarding must move the link, never empty its target. Test: Task 3 `discarding_ignored_files_moves_links_not_their_targets`.
- **Background cleanup started by an MCP host without `--allow-exec`**: no `pre-archive` hook may run; an expired graft that has such hooks is kept untouched. Test: Task 8 `skipped_hooks_keep_the_graft_untouched`.
- **Restore after the deleted graft's commit left the primary** (branch reset, `git gc`): refuse with `restore_unavailable`, keep the record. Test: Task 7 e2e `restore refuses when the deleted graft's commit is gone`.

---

## File Structure

- `src/config.rs` — new per-repository key `recovery_days`.
- `src/workspace/registry.rs` — record model (`Transition::Discard`, `head`, `rebuilt`), `Keep`, discard journal, set-aside deleter, expiry of archive-less records, landed-archive upgrade pass, `Reopen` for restore, prune host trait, slimming.
- `src/workspace/space.rs` (new) — `unique_work`, `disposable_ignored`, `discard_ignored`.
- `src/include.rs` — `split_changed_copies`.
- `src/workspace/cleanup.rs` (new) — prune command body (moved from `run_found`), background run, throttle, lock, log, detached spawn.
- `src/workspace.rs` — `clean`, `retire_lean`, merge/remove/restore flows, receipts, cleanup notes.
- `src/workspace/hook.rs` — `Runner::pause`.
- `src/api.rs`, `src/cli.rs`, `src/main.rs`, `src/mcp.rs` — hidden flags, help text, cleanup start, tool descriptions.
- `e2e/harness.ts`, `e2e/lifecycle.ts`, other `e2e/*.ts` — default `GIT_GRAFT_NO_CLEANUP=1`, new scenarios, updated expectations.
- Docs: `README.md`, `scripts/charts/charts.js`, `docs/assets/lifecycle.*`, `docs/operations.md`, `docs/safety.md`, `docs/man/git-graft.1`, `CHANGELOG.md`, `Cargo.toml`, `Cargo.lock`.

---

### Task 1: `recovery_days` in `.graftconfig`

**Files:**
- Modify: `src/config.rs` (`Config`, `Part` visitor ~447-485, `File::deserialize` ~506-534, `merge` ~1103, tests)

**Interfaces:**
- Produces: `pub(crate) const DEFAULT_RECOVERY_DAYS: u64 = 7;` `Config { recovery: Option<u64>, .. }`, `impl Config { pub(crate) fn recovery_days(&self) -> u64 }` (configured value, else 7). Valid values 0..=3650; 0 means retired grafts expire at the next cleanup. Set at top level or under `repositories.<key>`, like `include`; the local file's value replaces the shared one.

- [ ] **Step 1: Write the failing tests** in `config.rs` tests:

```rust
#[test]
fn recovery_days_default_to_seven_and_the_local_file_wins() {
    let tmp = primary();
    assert_eq!(Config::read(tmp.path()).unwrap().recovery_days(), 7);
    write(tmp.path(), SHARED, r#"{"recovery_days": 30}"#);
    assert_eq!(Config::read(tmp.path()).unwrap().recovery_days(), 30);
    write(tmp.path(), LOCAL, r#"{"recovery_days": 0}"#);
    assert_eq!(Config::read(tmp.path()).unwrap().recovery_days(), 0);
}

#[test]
fn recovery_days_out_of_range_or_not_a_number_is_refused() {
    for body in [r#"{"recovery_days": 3651}"#, r#"{"recovery_days": -1}"#, r#"{"recovery_days": "7"}"#] {
        let tmp = primary();
        write(tmp.path(), SHARED, body);
        let error = format!("{:#}", Config::read(tmp.path()).unwrap_err());
        assert!(error.contains("recovery_days") && error.contains(SHARED), "{body}: {error}");
    }
}
```
Add one case to the existing `repositories` test that sets `{"repositories": {"app": {"recovery_days": 2}}}` and asserts `2` for `app`.

- [ ] **Step 2:** `RUSTC_WRAPPER="" CARGO_BUILD_BUILD_DIR=target/build cargo test --offline --lib config::tests::recovery_days` — FAIL (no method).
- [ ] **Step 3: Implement.** Add `recovery_days: Option<u64>` to `Part` and `Written`, accept the key in the `Part` visitor and its `unknown_field` list, validate the range in `check_part` with message `recovery_days must be a whole number of days from 0 to 3650`, take `local.or(shared)` in `merge`.
- [ ] **Step 4:** rerun Step 2 plus `cargo test --offline --lib config::` — PASS.
- [ ] **Step 5: Commit** `git commit -am "Read recovery_days from .graftconfig"`.

---

### Task 2: Deleted grafts in the registry (`Discard` journal)

**Files:**
- Modify: `src/workspace/registry.rs` (`Record` ~52, `Transition` ~108, `summary` ~234, `validate_record` ~556, `archived()` ~1026, `upgraded_identity`, `begin_retirement` ~2121, `retire` ~2228, `resume` ~1643, `recoverable` ~2356, tests)
- Modify: `src/workspace.rs` (callers of `registry::retire`)

**Interfaces:**
- Produces:
  - `pub enum Keep { Archive, Nothing }`
  - `pub fn retire(p: &Project, name: &str, lease: &str, status: Status, unmerged_head: Option<&str>, keep: Keep) -> Result<Record>` — a pending `Retire` or `Discard` journal is resumed whatever `keep` says.
  - `Transition::Discard { status: Status }` (serde tag `"discard"`): source is `r.path` for an active graft, `r.archive` for a retired one; destination `archives_dir(p, true)?.join(format!("{DISCARDING}{id}"))`.
  - `const DISCARDING: &str = ".discarding-";` `const IGNORED: &str = ".ignored-";`
  - `pub(super) fn archives_dir(p: &Project, create: bool) -> Result<PathBuf>` (the marked `.retired` directory).
  - `Record.head: Option<String>` — HEAD when the files were deleted (None when unborn); `Record.rebuilt: Option<String>` — lease of the graft a restore rebuilt (Task 7). Both `#[serde(default, skip_serializing_if = "Option::is_none")]`.
  - `Record::retiring_to()` returns the status of a `Discard` too, while the record is not yet retired.
  - `Summary.restore: Option<&'static str>` — `"archive"` or `"rebuild"` for a retired record that can be restored.

- [ ] **Step 1: Write failing tests** (registry tests, existing `Fixture`):

```rust
#[test]
fn deleting_a_graft_sets_it_aside_and_keeps_a_restorable_record() -> Result<()> {
    let f = Fixture::new()?; let p = &f.project;
    let r = f.expired_at_base("done")?;
    let head = git::oid(&r.path, "HEAD")?;
    let _lock = workspace_lock(p, &r.name)?;
    let gone = retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Nothing)?;
    assert!(!r.path.exists());
    assert!(archives_dir(p, false)?.join(format!("{DISCARDING}{}", r.id)).is_dir());
    assert_eq!((gone.status, gone.archive.clone(), gone.head.clone()), (Status::Dropped, None, Some(head)));
    assert!(gone.archived.is_some());
    assert_eq!(load_retired(p, &r.name, &r.lease)?.id, r.id);
    let listed = recoverable(p)?;
    assert_eq!((listed[0].available, listed[0].restore), (true, Some("rebuild")));
    assert_eq!(code(&authenticate(p, &r.name, &r.lease).unwrap_err()), "graft_archived");
    // A replay returns the same record and changes nothing.
    assert_eq!(retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Nothing)?.id, r.id);
    Ok(())
}

#[test]
fn an_interrupted_deletion_is_finished_by_a_retry() -> Result<()> {
    // Journal Discard, rename the graft aside by hand, leave the record unfinished:
    // the retry finalizes it; a journal whose source was replaced by another
    // directory is refused and leaves that directory in place.
}

#[test]
fn a_locked_graft_is_never_deleted() -> Result<()> {
    // lock(); retire(.., Keep::Nothing) errs; work_in(path) unchanged.
}
```

- [ ] **Step 2:** `cargo test --offline --lib workspace::registry::tests::deleting` (and the two others) — FAIL to compile.
- [ ] **Step 3: Implement.**
  - `begin_retirement(p, r, status, unmerged_head, keep)`: for `Keep::Nothing` on an `Active` graft, check `require_unlocked`, the plan/status match, `verify_current`, `require_movable_git`, an unoccupied destination on the same filesystem; set `r.head` (`None` when unborn), `r.unmerged_head`, `r.transition = Discard { status }`; `persist`; `resume`. `Keep::Archive` is today's path.
  - `resume` for `Discard`: if the source exists, `relocate(p, r, &source, &aside, false)` (it verifies identity and puts a changed directory back); if neither source nor aside exists, finalize (the files are already gone). Then `r.status = status`, `r.archive = None`, `r.archived` = now for an active source and unchanged for a retired one, clear the transition, `persist`.
  - `validate_record`: a retired record with no transition may have `archive: None`; `Discard` requires `status.retired()`, no lock, `(status == Landed) == plan.is_some()`, and either an `Active` record with no archive or a retired record with `r.status == status` and an archive. `rebuilt` only on a retired record without an archive.
  - `summary` phase `"retiring"` for `Discard`; `recoverable`: a retired record without an archive is `available` when `rebuilt.is_none() && (head.is_some() || orphan request)`, `restore: Some("rebuild")`; with an archive, `Some("archive")` when available.
  - `archived()`: for a record without an archive, message `Graft {name} was {merged|removed} and its files were deleted. Run `git graft restore {name} --lease <this lease>` (MCP: graft_restore) to rebuild it from its last commit`; when `rebuilt` is set, `… was already restored; use the lease that restore returned`. Add `"files": "archived"|"deleted"` to details.
  - Update callers in `workspace.rs` to pass `Keep::Archive` (behaviour unchanged until Task 5).
- [ ] **Step 4:** run Step 2 tests and `cargo test --offline --lib workspace::registry` — PASS.
- [ ] **Step 5: Commit** "Journal the deletion of a graft beside its archive".

---

### Task 3: What is unique, and discarding ignored files

**Files:**
- Create: `src/workspace/space.rs` (`mod space;` in `src/workspace.rs`)
- Modify: `src/include.rs` (beside `without_unchanged_copies` ~516)
- Modify: `src/workspace/registry.rs` (make `unmerged_refs` take a path, `in_primary_branches`, `has_linked_checkouts`, `is_nested_git_error` `pub(super)`; make the test `Fixture`, `work_in`, `code` and the `tests` module `pub(in crate::workspace)` under `#[cfg(test)]`)

**Interfaces:**
- Consumes: `registry::archives_dir`, `IGNORED` (Task 2); `super::without_graft_files`.
- Produces:
  - `pub(super) struct Found { pub reason: &'static str, pub what: String }` — `reason` is the prune reason it maps to: `"nested_git_metadata"`, `"linked_checkouts"`, `"dirty"`, `"changed"`; `what` describes it ("a stash", "untracked files", "changed included file .env", "commits on branch graft/x").
  - `pub(super) fn unique_work(r: &Record, path: &Path, primary: &Path, merged: Option<&str>) -> Result<Vec<Found>>` — errs when a Git operation is in progress (`git::check_idle`). Order: nested, linked checkouts, file changes, refs. A ref whose oid equals `merged` or is in a primary branch is not unique.
  - `pub(super) fn disposable_ignored(r: &Record, path: &Path) -> Result<Vec<git::Change>>` — the `!!` entries minus changed include copies.
  - `pub(super) fn discard_ignored(p: &Project, r: &Record) -> Result<usize>` — renames each disposable entry of `r.path` into a fresh `archives_dir(p, true)?/.ignored-<uuid>/<n>`; returns the count. Refuses (moves nothing further) when a parent component of an entry is a link or reparse point. Uses `Change::name` bytes, not the lossy `path`.
  - `registry::unmerged_refs_at(r: &Record, path: &Path) -> Result<Vec<(String, Option<String>)>>` (`unmerged_refs(r)` becomes `unmerged_refs_at(r, &r.path)`).
  - `include::split_changed_copies(graft: &Path, storage: &Value, ignored: Vec<git::Change>) -> (Vec<git::Change>, Vec<git::Change>)` — (changed copies, other ignored): an entry is a changed copy when it equals, contains or lies inside a path in the include manifest.

- [ ] **Step 1: Write failing tests** in `space.rs` using the registry `Fixture`:

```rust
#[test]
fn only_work_found_nowhere_else_is_unique() -> Result<()> {
    // Fixture graft with: ignored build/out (.git/info/exclude) -> not unique;
    // untracked notes -> Found{reason:"dirty"}; stash -> {"changed","a stash"};
    // a commit then merged into the primary's main by fetch+merge -> not unique.
    assert!(unique_work(&clean_with_build, &clean_with_build.path, &p.repo, None)?.is_empty());
    assert_eq!(reasons(&unique_work(&stash, &stash.path, &p.repo, None)?), ["changed"]);
}

#[test]
fn the_merged_tip_counts_as_merged() -> Result<()> {
    // commit in the graft; no primary branch contains it (squash case)
    let tip = git::oid(&r.path, "HEAD")?;
    assert_eq!(reasons(&unique_work(&r, &r.path, &p.repo, None)?), ["changed"]);
    assert!(unique_work(&r, &r.path, &p.repo, Some(&tip))?.is_empty());
}

#[test]
fn changed_include_copies_are_unique_and_kept_by_discards() -> Result<()> {
    // storage {"included":{"files":1}} + manifest for .env as include::copy writes it;
    // edit .env; ignored build/ too.
    assert_eq!(whats(&unique_work(&r, &r.path, &p.repo, None)?), ["changed included file .env"]);
    assert_eq!(discard_ignored(p, &r)?, 1);
    assert!(r.path.join(".env").exists() && !r.path.join("build").exists());
}

#[cfg(unix)]
#[test]
fn discarding_ignored_files_moves_links_not_their_targets() -> Result<()> {
    // outside dir with file; graft/build -> outside (ignored); graft/deep/x where deep -> outside
    discard_ignored(p, &r)?;
    assert!(outside.join("keep").exists());
    assert!(r.path.join("build").symlink_metadata().is_err());
}

#[test]
fn a_nested_repository_or_linked_checkout_is_unique() -> Result<()> { /* reasons nested_git_metadata, linked_checkouts */ }
```

- [ ] **Step 2:** `cargo test --offline --lib workspace::space` — FAIL.
- [ ] **Step 3: Implement** the interfaces above. `unique_work` composes `check_relocation_tree(path)` (nested error -> Found), `has_linked_checkouts`, `without_graft_files(path, &r.storage, git::changes(path)?)` split by `split_changed_copies` (tracked and `??` -> `"dirty"`; changed copies -> `"dirty"`; other `!!` dropped), then `unmerged_refs_at` filtered.
- [ ] **Step 4:** `cargo test --offline --lib workspace::` — PASS (registry tests still pass with `unmerged_refs_at`).
- [ ] **Step 5: Commit** "Decide what in a graft exists nowhere else".

---

### Task 4: Deleting set-aside trees, and expiry of every retired record

**Files:**
- Modify: `src/workspace/registry.rs` (`purge_archives` ~2679, `purgeable` ~2635, `Purgeable`, `purge_archived` test helper ~2771, tests ~3293-3510)

**Interfaces:**
- Consumes: `DISCARDING`, `IGNORED`, `PURGING`, `set_aside`, `remove_tree`, `read_record`.
- Produces:
  - `pub(super) fn delete_set_aside(p: &Project) -> Result<Value>` → `{"directories": n, "failed": [{"path", "error"}]}`. Runs without the project lock; the caller holds the cleanup lock (Task 9). Deletes real directories in `.retired/` named `.ignored-*` always; `.discarding-<id>` when record `<id>` is absent or has no `Discard` journal; `.purging-<id>` when record `<id>` is absent. Rereads the directory until a pass deletes nothing, so trees set aside meanwhile are taken. A failure is reported and the rest continue.
  - `purge_archives` no longer deletes trees: it sets archives aside and removes records (unchanged order); trees go to `delete_set_aside`.
  - `purgeable` also returns retired records with no archive and no journal, by `archived.unwrap_or(heartbeat)`; their report has `"path": null` and only the record is removed.
  - Test helper `purge_archived(p, days, apply)` calls `delete_set_aside` after `purge_archives`.

- [ ] **Step 1: Write failing tests:**

```rust
#[test]
fn set_aside_trees_are_deleted_only_when_nothing_can_still_need_them() -> Result<()> {
    // .ignored-x (dir) -> deleted; .discarding-<live journal id> -> kept;
    // .discarding-<finalized id> -> deleted; .purging-<id with record> -> kept;
    // .purging-<no record> -> deleted; a symlink named .ignored-link -> its target untouched, link kept.
    let report = delete_set_aside(p)?;
    assert_eq!(report["directories"], 3);
}

#[test]
fn deleted_grafts_expire_with_their_records() -> Result<()> {
    // retire(.., Keep::Nothing); age record 8 days; purge_archived(p, 7, true) names it with path null,
    // record file gone, load_retired errs; a 1-day-old one stays.
}
```
Existing purge tests keep their assertions (the helper now deletes trees).

- [ ] **Step 2:** `cargo test --offline --lib workspace::registry::tests::set_aside workspace::registry::tests::deleted_grafts` — FAIL.
- [ ] **Step 3: Implement** as specified.
- [ ] **Step 4:** `cargo test --offline --lib workspace::registry` — PASS.
- [ ] **Step 5: Commit** "Delete set-aside trees outside the project lock and expire deleted grafts".

---

### Task 5: Merge leaves nothing behind

**Files:**
- Modify: `src/workspace.rs` (`clean` ~559, `clean_tracked` ~611, `receipt` ~628, `land_workspace` ~704, new `retire_lean`, unit test ~1349)
- Modify: `src/api.rs` (`Land.discard_ignored` ~316)
- Test: `e2e/lifecycle.ts` (new scenarios; fix the lifecycle-group scenarios this breaks)

**Interfaces:**
- Consumes: `unique_work`, `discard_ignored` (Task 3); `registry::retire(.., Keep)` (Task 2).
- Produces:
  - `fn clean(path: &Path, retiring: Retiring, storage: &Value) -> Result<()>` — refuses tracked changes and untracked files; for `Retiring::Remove` also changed include copies, listed with status `"included"`. Disposable ignored files are never listed. Message: `The graft has {n} local changes. {remedy}`.
  - `fn retire_lean(p: &Project, r: &Record, status: Status, unmerged_head: Option<&str>) -> Result<Value>` — resumes a pending journal; otherwise `merged = r.plan.tip` for `Landed`, `unique_work(r, &r.path, &p.repo, merged)`: empty → `retire(.., Keep::Nothing)`; else `discard_ignored` then `retire(.., Keep::Archive)`. Returns `receipt`.
  - `receipt` adds `"archived": r.archive.is_some()`.
  - `Land.discard_ignored`: `#[arg(long, hide = true)]`, `#[schemars(skip)]`, doc "Accepted for older scripts. Ignored files never stop a merge." — no effect.

- [ ] **Step 1: Write failing tests.** Update `local_changes_name_each_path_with_its_status` to the new `clean` signature: `build/` no longer appears (count 2 for Remove), and add an included-copy case expecting `{"path": ".env", "status": "included"}` for Remove only. Add e2e scenarios to `e2e/lifecycle.ts`:

```ts
{ name: 'merge deletes the graft with its build output and keeps undo and restore', run(ctx) {
  const w = ctx.spawn('built');
  mkdirSync(join(w.path, 'target')); writeFileSync(join(w.path, 'target', 'out'), 'x');
  writeFileSync(join(w.path, 'feature.txt'), 'f\n'); commit(ctx, w.path, 'feature');
  const merged = ctx.cli(['merge', 'built', '--lease', w.lease]);
  assert.equal(merged.archived, false); assert.equal(existsSync(w.path), false);
  assert.equal(ctx.cli(['merge', 'built', '--lease', w.lease, '--discard-ignored']).commit, merged.commit); // replay, flag accepted
  ctx.cli(['prune', '--apply']); // deletes the set-aside tree (cleanup is off in tests)
  assert.deepEqual(readdirSync(join(ctx.root, 'project.graft', '.retired')).filter(n => n.startsWith('.')), []);
} },
{ name: 'squash_merge_deletes_the_graft', … merge --squash → archived false },
{ name: 'merge archives a graft with a stash, without its ignored files', … archived true; archive has no target/, stash ref present },
{ name: 'merge archives an edited include copy', … add --include .env, edit .env, commit other work, merge → archived true, archive/.env edited },
```

- [ ] **Step 2:** `cargo test --offline --lib workspace::tests` FAIL; `node e2e/run.ts --group lifecycle` FAIL on the new scenarios.
- [ ] **Step 3: Implement.** In `land_workspace`: drop the ignored-files `ensure!` (~734-741); `apply` calls `clean(&r.path, Retiring::Merge, &r.storage)`; after `land::apply` and the HEAD check, `retire_lean(p, &r, Status::Landed, None)`; the `retiring_to()` replay calls `retire_lean` too.
- [ ] **Step 4:** both commands from Step 2 — PASS.
- [ ] **Step 5: Commit** "Delete merged grafts instead of archiving them".

---

### Task 6: Remove deletes, `remove --discard` archives only unique work

**Files:**
- Modify: `src/workspace.rs` (`drop_workspace` ~796)
- Test: `e2e/lifecycle.ts`

**Interfaces:**
- Consumes: `retire_lean`, `clean` (Task 5).

- [ ] **Step 1: Write failing e2e scenarios:**
  - `remove deletes a merged graft even with ignored files`: graft with `ignored/x`, `remove` → `removed: true, archived: false, recovery_lease` present, path gone.
  - `remove --discard archives only when unique work remains`: graft with untracked `notes` → `archived: true` and the archive has `notes` but no `ignored/`; a second graft with only `ignored/` → `archived: false`.
  - `plain remove still refuses an edited include copy` → `local_changes` naming `.env` as `included`.
  Update scenarios `remove names each local change…` and `remove keeps a stash…` for the new statuses and receipts.
- [ ] **Step 2:** `node e2e/run.ts --group lifecycle` — FAIL.
- [ ] **Step 3: Implement.** Replace the final `retire(p, .., Status::Dropped)` with `retire_lean(p, &r, Status::Dropped, None)`; the landed-plan branch (`destination_contains`) calls `retire_lean(p, &r, Status::Landed, head.as_deref())`; the `retiring_to() == Some(Landed)` replay too. A placing or `Pending` graft keeps `Keep::Archive` (Graft cannot tell a partial checkout's files apart).
- [ ] **Step 4:** rerun — PASS.
- [ ] **Step 5: Commit** "Delete removed grafts and archive only work that exists nowhere else".

---

### Task 7: Restore rebuilds a deleted graft

**Files:**
- Modify: `src/workspace/registry.rs` (`restore_locked` ~2257, test helper `restore` ~2249)
- Modify: `src/workspace.rs` (`Command::Restore` arm ~1174, new `rebuild_request`)
- Test: registry unit test; `e2e/lifecycle.ts`

**Interfaces:**
- Consumes: `Record.head`, `Record.rebuilt` (Task 2); `spawn` (existing, `workspace.rs:138`).
- Produces:
  - `pub(super) enum Reopen { Archive(Record, Option<WorkspaceLock>), Rebuild(Record) }`; `restore_locked(..) -> Result<Reopen>`. A record without an archive: resume a pending `Discard` first; then if `rebuilt` is `None`, set it to a new UUIDv4 and persist; return `Rebuild`. Test helper `restore` returns the record of either variant.
  - `fn rebuild_request(r: &Record) -> Result<Spawn>` — `r.request` without `project_local_history`/`project_history`, `history: Some(history_of(&r.request))`, `request_id: r.rebuilt`, `base`: `plan.tip` for a `Landed` record, else `r.head` (the spec's "recorded tip"), `orphan: None` when `head` is set (branch = the orphan's name), `branch: None` when it equals `graft/<name>`, `lock: false`, `reason: None`.
  - Faults: `restore_unavailable` when `head` is missing from the primary (`git cat-file -e <oid>^{commit}` in `p.repo`): "The commit graft {name} was deleted at, {oid}, is no longer in the primary, so it cannot be rebuilt", details `{name, head}`; `already_restored` when a retired record has `lease == rebuilt`; `already_exists` (as today) when another graft holds the name.

- [ ] **Step 1: Write failing tests.**

```rust
#[test]
fn restoring_a_deleted_graft_names_one_rebuild_request() -> Result<()> {
    // retire(.., Keep::Nothing); two restore_locked calls return Rebuild with the same rebuilt id.
}
```
E2e: `restore rebuilds a merged graft at its merged commit and runs post-add hooks` (merge, restore → new lease, `git rev-parse HEAD` in the new path equals `graft_tip`, branch `graft/<name>`, `.graftconfig` post-add hook ran, `--include` copy present; a second restore with the old lease returns the same lease; `merge --undo` with the old lease still works before restore); `restore refuses when the deleted graft's commit is gone` (remove a graft whose commit was merged by Git, reset main back, `git reflog expire --expire=now --all && git gc --prune=now`, restore → `restore_unavailable`, `list` still shows it).
- [ ] **Step 2:** `cargo test --offline --lib workspace::registry::tests::restoring_a_deleted` and `node e2e/run.ts --group lifecycle` — FAIL.
- [ ] **Step 3: Implement.** In the `Restore` arm, call `restore_locked` before building the hook runner; `Reopen::Archive` keeps today's code; `Reopen::Rebuild(r)` checks the faults above, then returns `spawn(p, &p.repo, rebuild_request(&r)?, &lock, builds, hooks, pushing)` (post-add hooks, new lease).
- [ ] **Step 4:** rerun — PASS.
- [ ] **Step 5: Commit** "Restore a deleted graft by rebuilding it from its last commit".

---

### Task 8: Prune deletes, slims and expires

**Files:**
- Create: `src/workspace/cleanup.rs` (`pub(crate) mod cleanup;`) — receives the `Command::Gc` arm body from `run_found` (~1225-1286)
- Modify: `src/workspace/registry.rs` (`prune_eligibility` ~2383, `hook_may_clear`, `PreArchive` ~2548, `prune_with` ~2785, `prune_one` ~2834, `Summary`, new `delete_merged_archives`, tests ~3034, ~3913-4075)
- Modify: `src/workspace/hook.rs` (`Runner::pause`)

**Interfaces:**
- Consumes: Tasks 1-4.
- Produces:
  - `pub(super) trait PruneHost { fn pre_archive(&mut self, r: &Record) -> Result<Vec<Value>>; fn between(&mut self) -> Result<bool>; }` replacing `PreArchive`; `between` runs after each graft and returns whether the project lock was released (records are then read again). `prune_with(p: &Project, apply: bool, host: &mut dyn PruneHost) -> Result<Vec<Summary>>`.
  - Prune reasons: `"deleted"` (apply) / `"eligible"` (preview) replace `"archived"` for an expired graft with nothing unique; kept reasons come from `Found.reason` (`nested_git_metadata`, `linked_checkouts`, `dirty`, `changed`); new `"hooks_not_run"` when any `pre-archive` entry is `"skipped"`. Ignored files never make a graft `dirty`.
  - `Summary.slimmed: Option<usize>` — for a kept `dirty`/`changed` graft with no Git operation in progress, the number of disposable ignored paths discarded (apply) or that would be (preview). Slimming runs no hook and never runs on `locked`, `busy`, `transition_in_progress`, `hook_failed`, `hooks_not_run`, `nested_git_metadata` or `linked_checkouts`.
  - `pub(super) fn delete_merged_archives(p: &Project) -> Result<Vec<Value>>` — once per project (marker file `p.state/archives-checked`, written after a pass without error): each `Landed` record with an archive, no journal and no `unmerged_head`, under its graft lock (skip when busy), with a verified archive and `unique_work(r, archive, &p.repo, Some(&plan.tip))` empty, is discarded via `Discard` (keeps its `archived` time). Report entries `{name, id, path}`.
  - `pub(crate) fn Runner::pause(&mut self, p: &Project) -> Result<()>` — release both locks, sleep 10 ms, take them again (`Unlocked` on failure).
  - `cleanup::prune(p: &Project, a: &api::Gc, lock: &File, builds: Option<Held>, policy: hook::Policy) -> Result<Value>` — the command body. With `apply`: `delete_merged_archives`, then expiry with `a.purge_archives.unwrap_or(config.recovery_days())`, prune, then release the project and build locks and run `delete_set_aside` under the cleanup lock (Task 9's `try_lock`; skip when held). Reply: today's keys, plus `"merged_archives": [...]`, `"deleted": {directories, failed}`; `archives.requested` stays "was `--purge-archives` given"; `archives.older_than_days` is the days used. Preview runs no upgrade pass and deletes nothing. Links are pointed back for `"deleted"` entries as for `"archived"`.

- [ ] **Step 1: Write failing tests.** Update `prune_and_remove_keep_every_kind_of_unmerged_work`: `"ignored"` now expects `"eligible"`/`"deleted"` (and its directory gone after apply), `"clean"` expects `"deleted"`; kept cases keep `work_in` unchanged except ignored entries of `dirty`/`changed` grafts after apply. Add:

```rust
#[test]
fn prune_slims_expired_grafts_that_hold_work_and_keeps_their_lease() -> Result<()> {
    // commit + ignored build/: apply -> reason "changed", slimmed Some(1), build/ gone,
    // refs and commit unchanged, authenticate(lease) ok, status Active.
}
#[test]
fn prune_deletes_grafts_whose_commits_a_primary_branch_contains() -> Result<()> { … "deleted" }
#[test]
fn skipped_hooks_keep_the_graft_untouched() -> Result<()> {
    // host whose pre_archive returns [{"status":"skipped"}]: reason "hooks_not_run", work_in unchanged, no slimming.
}
#[test]
fn landed_archives_with_nothing_unique_are_deleted_once() -> Result<()> {
    // retire(.., Landed, Keep::Archive) with a plan whose tip == HEAD; a second with a stash.
    // delete_merged_archives: first -> archive None, archived time kept; second untouched; marker written; second call returns [].
}
```
E2e in `lifecycle.ts`: update `prune refuses untracked ignored and unmerged work` and `prune previews and applies only expired grafts…`; add `prune expires retired grafts after recovery_days` (`.graftconfig` `{"recovery_days": 0}`, merge, `prune --apply` → `archives.purged` names it, restore fails `lease_mismatch`).
- [ ] **Step 2:** `cargo test --offline --lib workspace::registry` and `node e2e/run.ts --group lifecycle` — FAIL.
- [ ] **Step 3: Implement.** `prune_one`: replace the archive-occupancy check with the `.discarding-<id>` destination; eligibility = `check_idle` (else `dirty`, no slim) then `unique_work(r, &r.path, &p.repo, None)`; `hook_may_clear` = idle, no tracked change, no unique ref; deletion via `begin_retirement(.., Status::Dropped, None, Keep::Nothing)`; slimming via `space::discard_ignored`. The resumed-journal branch reports `"deleted"` for `Discard`.
- [ ] **Step 4:** rerun — PASS.
- [ ] **Step 5: Commit** "Prune deletes, slims and expires grafts".

---

### Task 9: Cleanup without being asked

**Files:**
- Modify: `src/workspace/cleanup.rs`, `src/workspace.rs` (`run_found` Spawn/Land/Drop/Gc arms), `src/api.rs` (`Gc`), `src/main.rs`, `src/mcp.rs` (`call_tool` ~253)
- Modify: `e2e/harness.ts` (env), `e2e/lifecycle.ts`

**Interfaces:**
- Consumes: `cleanup::prune` (Task 8), `delete_set_aside` (Task 4).
- Produces:
  - `api::Gc` hidden flags: `#[arg(long, hide = true)] background: bool`, `#[arg(long, hide = true)] skip_hooks: bool` (`skip_hooks` forces `Policy::Skip`).
  - `pub(crate) fn cleanup::note(p: &Project, set_aside: bool)` — records `{repo, state, set_aside}` in a `static Mutex<Option<Due>>`; `run_found` calls it after a successful `Spawn` (`false`), `Land`/`Drop` (`reply["removed"] == true`).
  - `pub(crate) fn cleanup::start(policy: hook::Policy)` — takes the note; returns when `GIT_GRAFT_NO_CLEANUP` is set and non-empty, or when `!set_aside` and `cleanup-at` is younger than `THROTTLE_SECS`; otherwise spawns `current_exe() --repo <repo> --json prune --apply --background [--skip-hooks]` with cwd `state`, stdin/stdout/stderr null, Unix `process_group(0)`, Windows `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`, and a thread that waits on the child. Never returns an error (a failed spawn is ignored).
  - Background run (`prune --background`, inside `cleanup::prune`): take `p.state/cleanup.lock` without waiting (exit with `{"background": "running"}` when held); if `cleanup-at` is due, write it (Unix seconds, atomic) and run the full apply prune with `Runner::pause` as `PruneHost::between` — on `hooks_untrusted` skip graft pruning and record it, still run the upgrade pass and expiry; otherwise only `delete_set_aside`. Write `p.state/cleanup.log` atomically each run: `{"started_at", "finished_at", "full", "result"|"error"}`.
  - `main.rs`: after printing a successful reply, flush stdout, then `workspace::cleanup::start(Policy::Run)`. `mcp.rs`: after `graft_add`, `graft_merge`, `graft_remove` complete, `cleanup::start(self.hooks())`.
  - `e2e/harness.ts`: `GIT_GRAFT_NO_CLEANUP: '1'` in `Context.env`.

- [ ] **Step 1: Write failing tests.** Unit (in `cleanup.rs`): `throttle_is_due_when_missing_garbled_or_an_hour_old` (write `cleanup-at` values `""`, `"x"`, now-3599, now-3600); `a_second_background_run_leaves_while_one_holds_the_lock`. E2e scenario `cleanup runs on its own after merge and at most hourly` (`delete ctx.env.GIT_GRAFT_NO_CLEANUP`): merge a graft with `target/`; poll (≤30 s) until `.retired` holds no `.discarding-*`; `cleanup.log` has `full: true`; a second merge's log has `full: false`; the merge reply arrived before the deletion (`.discarding-<id>` exists right after `merge` when its tree holds 2 000 files — skip that assertion if it was already gone). MCP: `graft_merge` through `mcpTool` from a host without `--allow-exec`, with a `pre-archive` hook in a trusted `.graftconfig` and an expired graft → log shows that graft `hooks_not_run`, hook marker file absent.
- [ ] **Step 2:** `cargo test --offline --lib workspace::cleanup` and `node e2e/run.ts --group lifecycle` — FAIL.
- [ ] **Step 3: Implement** as specified.
- [ ] **Step 4:** rerun, plus `node e2e/run.ts --group mcp` — PASS.
- [ ] **Step 5: Commit** "Clean up grafts in the background after add, merge and remove".

---

### Task 10: Bring the rest of the e2e suite to the new lifecycle

**Files:**
- Modify as needed: `e2e/landing.ts`, `e2e/recovery.ts`, `e2e/undo.ts`, `e2e/mcp.ts`, `e2e/safety.ts`, `e2e/process-faults.ts`, `e2e/workspace.ts`, `e2e/registered-managers.ts`, `e2e/local-history.ts`, `e2e/hooks.ts`, `e2e/agents-bench.ts`, `e2e/workflow-bench.ts`

- [ ] **Step 1:** Run each group (`node e2e/run.ts --group <g>` for landing, recovery, undo, mcp, safety, process-faults, workspace, registered-managers, local-history, hooks) and list the failures.
- [ ] **Step 2:** For each failure decide: expected drift (archive directory after merge/remove now absent or set aside, `--discard-ignored` no longer needed, prune `"archived"` → `"deleted"`, `archives` reply shape, ignored files no longer `dirty`, `"ignored"` → `"included"` in `local_changes`) → update the assertion to the new behaviour; anything else → a bug, fix the code. Never weaken an assertion that work (refs, stash, tracked or untracked files, changed includes) survives a refused or interrupted command. Where a scenario restores a merged graft, assert the rebuilt HEAD instead of the old files.
- [ ] **Step 3:** Benchmarks (`agents-bench.ts`, `workflow-bench.ts`): drop `--discard-ignored`; keep their measurements.
- [ ] **Step 4:** `npm run typecheck` and the groups from Step 1 — PASS.
- [ ] **Step 5: Commit** "Update end-to-end scenarios for grafts that leave no space".

---

### Task 11: Docs, help, MCP descriptions, 0.4.0, full checks

**Files:**
- Modify: `src/cli.rs` (Merge/Remove/Prune/Restore about and after_help ~88-135), `src/main.rs` (`OVERVIEW` "Merge into main and archive the graft", "Reopen an archived graft", "Archiving returns a recovery_lease"), `src/mcp.rs` (tool descriptions ~150-225), `README.md` (~53, ~65, ~165), `scripts/charts/charts.js` (`lifecycle()` ~188), `docs/assets/lifecycle.{light,dark}.svg`, `docs/assets/lifecycle.excalidraw`, `docs/operations.md`, `docs/safety.md`, `docs/man/git-graft.1`, `CHANGELOG.md`, `Cargo.toml`, `Cargo.lock`

- [ ] **Step 1: Help and MCP text.** Merge: "Merge a graft's commits into a local branch, then delete the graft, or archive it if it holds work the merge did not take." Remove: "Delete a graft whose work is merged. Refuses if it has unmerged work unless --discard is given, which archives that work." Prune: "Delete expired grafts that hold nothing unmerged, slim the rest, and expire old archives. Previews unless --apply is given." Restore: "Reopen a merged, removed or archived graft. A deleted graft is rebuilt from its last commit." MCP `graft_merge`, `graft_remove`, `graft_restore`, `graft_list` ("List active grafts and those that can still be restored.") say the same; the server instructions mention nothing about archives that is now false.
- [ ] **Step 2: Docs.** `grep -n -i 'archiv\|discard-ignored\|purge' README.md docs/*.md` and update each: lifecycle and recovery (deleted vs archived, rebuild on restore, `recovery_days`, background cleanup with its log `.git/graft/cleanup.log`, `GIT_GRAFT_NO_CLEANUP=1` to turn it off), prune reasons (`deleted`, `hooks_not_run`, slimming), error codes (`restore_unavailable`, `already_restored`, `local_changes` status `included`), hooks (background prune runs `pre-archive` hooks; MCP hosts without `--allow-exec` keep such grafts), and the `.graftconfig` key. `docs/safety.md`: replace "Archives and recovery records have no automatic expiry" with the 7-day default and what is never deleted.
- [ ] **Step 3: README and diagram.** README line 65: merged grafts leave nothing behind, and `git graft restore` rebuilds one if you need it. In `charts.js` change the last stage to `['done', 'nothing left behind', CHECKOUT, 'git graft list']` keeping element ids; run `node scripts/charts/serve.ts`, open `http://localhost:4517` in Forge's preview browser (`forge.preview_open`), let it write `docs/assets`, then `git checkout -- ` every regenerated asset except `lifecycle.*`. Update the image `alt` text.
- [ ] **Step 4: Version and man page.** Set `version = "0.4.0"` in `Cargo.toml`; `RUSTC_WRAPPER="" CARGO_BUILD_BUILD_DIR=target/build cargo update -p git-graft --offline` (only the package's own entry changes in `Cargo.lock`); `grep -rn '0\.3\.0' --include='*.toml' --include='*.json' --include='*.rb' --include='*.ps1' --include='*.nuspec' .` and update any packaging that pins the crate version. `UPDATE_MAN=1 RUSTC_WRAPPER="" CARGO_BUILD_BUILD_DIR=target/build cargo test --offline manual_page`.
- [ ] **Step 5: Changelog.** Under `## [Unreleased]`, first a bold note: **Upgrade from 0.3.0:** the first cleanup deletes merged archives that hold nothing unmerged, and every other archive older than 7 days (set `recovery_days` in `.graftconfig` to keep them longer). Don't downgrade afterwards. Then bullets (reread the whole section; keep the existing `links` bullet):
  - Changed: `merge` and `remove` delete a graft whose work is merged instead of archiving it; one that still holds unmerged work is archived without its build output. A merged graft used to keep everything, `node_modules` included.
  - Changed: ignored files such as build output no longer stop `merge` or `remove`; `--discard-ignored` is accepted and does nothing.
  - Added: Graft cleans up on its own after `add`, `merge` and `remove`, at most hourly, without slowing them: expired grafts with nothing unmerged are deleted, others lose their build output.
  - Added: archives and recovery records expire after 7 days; `recovery_days` in `.graftconfig` changes that.
  - Changed: `restore` rebuilds a merged or removed graft from its last commit.
  - Changed: `prune` treats work already in a local branch as merged.
- [ ] **Step 6: Full checks.** `cargo fmt --all --check`; `RUSTC_WRAPPER="" CARGO_BUILD_BUILD_DIR=target/build cargo clippy --locked --all-targets --offline -- -D warnings`; `RUSTC_WRAPPER="" CARGO_BUILD_BUILD_DIR=target/build cargo test --locked --offline`; `CARGO_NET_OFFLINE=true npm_config_cache=$PWD/target/npm-cache RUSTC_WRAPPER="" CARGO_BUILD_BUILD_DIR=target/build npm test`; `npm run typecheck`. Expected: all pass (the two `process-faults` "add killed during … checkout" scenarios may fail inside Forge's sandbox with `spawnSync ps EPERM`; rerun that group from a normal shell). Run `npm run bench:workflow` before and after (from `main` and this branch) and confirm `add` and `merge` timings are unchanged within noise.
- [ ] **Step 7: Commit** "Document grafts that leave no space and release 0.4.0".

---

## Spec decisions this plan makes

- Plain `remove` no longer refuses disposable ignored files (the rule says they are not unique); edited include copies still refuse.
- A squash merge's tip counts as merged (`merged` argument of `unique_work`).
- `merge`/`remove` only rename aside; tree deletion happens in the detached process, which starts unthrottled when something was set aside and runs prune and expiry at most hourly.
- Background cleanup from an MCP host without `--allow-exec` passes `--skip-hooks`; grafts with `pre-archive` hooks are kept (`hooks_not_run`).
- The record keeps `head`, the commit a deleted graft is rebuilt at; `rebuilt` makes a repeated restore return the same graft.
- Prune reports `deleted` where it reported `archived`; manual `prune --apply` also expires by `recovery_days`.
- E2E runs with `GIT_GRAFT_NO_CLEANUP=1` except the scenarios that test cleanup itself.

## Self-review

- **Spec coverage:** Merge → Task 5; Remove → Task 6; Restore (archive unchanged, rebuild via `add` with `post-add` hooks) → Tasks 2, 7; Prune (ignored not dirty, delete, slim, untouched cases) → Task 8; expiry with a `.graftconfig` default of 7 → Tasks 1, 4, 8; cleanup without being asked, hourly, logged, MCP too → Task 9; upgrading → Task 8 (`delete_merged_archives`) and the Task 11 note; release items and 0.4.0 → Task 11; e2e drift → Task 10. Anti-goals are Global Constraints, each with a test in Tasks 2, 3 or 8.
- **Step scan:** every code step names its file, signature and pinned values; test steps give names and assertions; no step says "handle edge cases".
- **Type consistency:** `Keep`, `retire(.., keep)`, `archives_dir(p, create)`, `Found { reason, what }`, `unique_work(r, path, primary, merged)`, `discard_ignored(p, r) -> usize`, `delete_set_aside(p) -> Value`, `Reopen`, `PruneHost`, `Summary.slimmed: Option<usize>`, `cleanup::{prune, note, start}` are used with the same names and types in every task.
- **Review Focus:** five lines, each with its test in Tasks 3, 5, 7 or 8.

## Proportion check

The spec is 89 lines; this plan is about 480, roughly five times longer. The extra length comes from the scope (eleven tasks across registry, workspace, hooks, config, CLI, MCP, e2e and docs) and from naming exact signatures. Code blocks are test skeletons only; no function bodies are written out.
