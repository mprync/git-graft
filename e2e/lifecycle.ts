import assert from 'node:assert/strict';
import { execFile, spawn as spawnProcess } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, renameSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { leaveIndexedCheckoutJournal } from './checkout-journal.ts';
import { objectResult, parseExact, type Scenario } from './harness.ts';

type Context = Parameters<Scenario['run']>[0];

function object(value: unknown): Record<string, unknown> {
  assert.ok(value && typeof value === 'object' && !Array.isArray(value));
  return value as Record<string, unknown>;
}
function array(value: unknown): unknown[] {
  assert.ok(Array.isArray(value));
  return value;
}
function drop(ctx: Context, name: string, lease: string, ...args: string[]): Record<string, unknown> {
  return ctx.cli(['remove', name, '--lease', lease, ...args]);
}
/** Archive a graft by giving it work found nowhere else, then remove --discard. */
function archive(ctx: Context, name: string, w: { path: string; lease: string }): Record<string, unknown> {
  writeFileSync(join(w.path, 'notes'), 'unique notes\n');
  const receipt = drop(ctx, name, w.lease, '--discard');
  assert.equal(receipt.archived, true);
  return receipt;
}
function commit(ctx: Context, cwd: string, message: string): void {
  ctx.git(['add', '-A'], cwd);
  ctx.git(['commit', '-m', message], cwd);
}
function names(value: unknown): unknown[] {
  return array(value).map((item) => object(item).name);
}
/** Expire a graft's lease so prune considers it, as 24 idle hours would. */
function expire(ctx: Context, id: unknown): void {
  assert(typeof id === 'string');
  const file = join(ctx.repo, '.git', 'graft', 'workspaces', 'records', `${id}.json`);
  // Records hold 64-bit file IDs, which plain JSON.parse would round on NTFS.
  writeFileSync(file, JSON.stringify({ ...object(parseExact(readFileSync(file, 'utf8'))), heartbeat: 0 }));
}
/** Every ref, the stash, the index and every file status of a checkout. */
function work(ctx: Context, path: string): string {
  return [
    ctx.git(['for-each-ref', '--format=%(refname) %(objectname)'], path),
    ctx.git(['rev-parse', 'HEAD'], path),
    ctx.git(['ls-files', '--stage'], path),
    ctx.git(['status', '--porcelain=v1', '--ignored=matching'], path),
  ].join('\n--\n');
}
function reasons(result: Record<string, unknown>): Record<string, unknown> {
  return Object.fromEntries(array(result.retained).map(object).map((item) => [item.name, item.reason]));
}
/** The log of the cleanup Graft runs on its own, once `until` holds for it.
 * Waits up to 30 seconds. */
async function cleanupLog(ctx: Context, until: (log: Record<string, unknown>) => boolean): Promise<Record<string, unknown>> {
  const file = join(ctx.repo, '.git', 'graft', 'cleanup.log');
  const deadline = Date.now() + 30_000;
  for (;;) {
    // The log is written atomically, so it is never read half written.
    const log = existsSync(file) ? object(JSON.parse(readFileSync(file, 'utf8'))) : undefined;
    if (log && until(log)) return log;
    assert(Date.now() < deadline, `background cleanup did not finish: ${log ? JSON.stringify(log) : 'no log'}`);
    await delay(100);
  }
}
/** One MCP tool call through the shipped server: initialize, then tools/call. */
async function mcpTool(ctx: Context, name: string, args: Record<string, unknown>): Promise<{ isError: boolean; content: Record<string, unknown> }> {
  const child = spawnProcess(ctx.bin, ['--repo', ctx.repo, 'mcp'], { cwd: ctx.repo, env: ctx.env, stdio: ['pipe', 'pipe', 'pipe'] });
  const closed = new Promise<void>((resolve) => child.once('close', () => resolve()));
  const lines = createInterface({ input: child.stdout, crlfDelay: Infinity })[Symbol.asyncIterator]();
  const reply = async (id: number): Promise<Record<string, unknown>> => {
    const timeout = delay(30_000).then(() => { throw new Error(`MCP request ${id} timed out`); });
    for (;;) {
      const next = await Promise.race([lines.next(), timeout]);
      assert(!next.done, 'MCP server closed early');
      const message = object(JSON.parse(next.value));
      if (message.id === id) return object(message.result);
    }
  };
  try {
    const send = (message: Record<string, unknown>) => child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', ...message })}\n`);
    send({ id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'lifecycle-e2e', version: '1.0.0' } } });
    await reply(1);
    send({ method: 'notifications/initialized' });
    send({ id: 2, method: 'tools/call', params: { name, arguments: args } });
    const result = await reply(2);
    ctx.coverTool(name);
    return { isError: result.isError === true, content: object(result.structuredContent) };
  } finally {
    child.stdin.end();
    await Promise.race([closed, delay(10_000).then(() => child.kill())]);
  }
}

export const cases: Scenario[] = [
  {
    name: 'doctor list status and isolated workspace',
    run(ctx) {
      const doctor = ctx.cli(['doctor']);
      assert.ok(doctor.git && doctor.common_dir && doctor.source_storage);
      assert.equal(typeof objectResult(doctor.file_sharing).shared, 'boolean', 'doctor reports whether grafts share files');
      assert.equal(typeof objectResult(doctor.history_sharing).shared, 'boolean', 'doctor reports whether grafts share Git history');
      assert.equal(objectResult(doctor.history_sharing).scope, objectResult(doctor.source_storage).scope, 'both probes name the same scope');
      assert.equal(doctor.git, ctx.git(['--version']));
      assert.equal(doctor.git_minimum, '2.46.0');
      assert.equal(doctor.git_supported, true);
      assert.equal(array(ctx.cli(['list']).workspaces).length, 0);
      const w = ctx.spawn('agent');
      assert.equal(JSON.stringify(ctx.cli(['doctor'])).includes(w.lease), false, 'doctor exposed the active lease');
      assert.equal(ctx.git(['branch', '--show-current'], w.path), 'graft/agent');
      assert.equal(ctx.git(['branch', '--show-current']), 'main');
      assert.ok(names(ctx.cli(['list']).workspaces).includes('agent'));
      let status = ctx.cli(['status', 'agent']);
      assert.equal(status.path, w.path);
      assert.equal(status.phase, 'ready');
      assert.equal(status.change_count, 0);
      writeFileSync(join(w.path, 'tracked.txt'), 'committed\n');
      commit(ctx, w.path, 'workspace commit');
      writeFileSync(join(w.path, 'tracked.txt'), 'dirty\n');
      writeFileSync(join(w.path, 'untracked.txt'), 'new');
      assert.equal(readFileSync(join(ctx.repo, 'tracked.txt'), 'utf8'), 'initial\n');
      status = ctx.cli(['status', 'agent']);
      assert.equal(status.head, ctx.git(['rev-parse', 'HEAD'], w.path));
      const changes = array(status.changes).map(object);
      assert.ok(changes.some((v) => v.path === 'tracked.txt'));
      assert.ok(changes.some((v) => v.path === 'untracked.txt'));
      ctx.fail(['add', 'agent']);
      ctx.fail(['remove', 'agent', '--lease', w.lease]);
      assert.equal(readFileSync(join(w.path, 'tracked.txt'), 'utf8'), 'dirty\n');
      drop(ctx, 'agent', w.lease, '--discard');
      assert.equal(existsSync(w.path), false);
      assert.equal(JSON.stringify(ctx.cli(['doctor'])).includes(w.lease), false, 'doctor exposed the retired lease');
    },
  },
  {
    name: 'a native linked checkout stays intact while Graft uses the primary',
    run(ctx) {
      const linked = join(ctx.root, 'native linked checkout');
      ctx.git(['worktree', 'add', '-qb', 'other', linked]);
      writeFileSync(join(linked, 'tracked.txt'), 'native user edit\n');
      const head = ctx.git(['rev-parse', 'HEAD'], linked);
      assert.match(String(ctx.fail(['add', 'native-input'], linked).message), /primary repository/i);
      const w = ctx.spawn('agent');
      assert.ok(names(ctx.cli(['list']).workspaces).includes('agent'));
      assert.equal(ctx.git(['rev-parse', 'HEAD'], w.path), head);
      drop(ctx, 'agent', w.lease);
      assert.equal(existsSync(w.path), false);
      assert.equal(ctx.git(['rev-parse', 'HEAD'], linked), head);
      assert.equal(readFileSync(join(linked, 'tracked.txt'), 'utf8'), 'native user edit\n');
    },
  },
  {
    name: 'remove refuses untracked and unmerged work, and prune deletes ignored build output',
    run(ctx) {
      const w = ctx.spawn('agent');
      writeFileSync(join(w.path, 'untracked'), 'keep');
      ctx.fail(['remove', 'agent', '--lease', w.lease]);
      assert.equal(readFileSync(join(w.path, 'untracked'), 'utf8'), 'keep');
      rmSync(join(w.path, 'untracked'));
      writeFileSync(join(w.path, 'tracked.txt'), 'committed\n');
      commit(ctx, w.path, 'unmerged');
      ctx.fail(['remove', 'agent', '--lease', w.lease]);
      assert.equal(ctx.git(['show', 'HEAD:tracked.txt'], w.path), 'committed');
      drop(ctx, 'agent', w.lease, '--discard');
      // Ignored build output is not work: an expired graft holding only it goes.
      const built = ctx.spawn('built');
      mkdirSync(join(built.path, '.git', 'info'), { recursive: true });
      writeFileSync(join(built.path, '.git', 'info', 'exclude'), 'build/\n');
      mkdirSync(join(built.path, 'build'));
      writeFileSync(join(built.path, 'build', 'output'), 'build output');
      expire(ctx, built.result.id);
      assert.equal(reasons(ctx.cli(['prune'])).built, 'eligible');
      assert.equal(reasons(ctx.cli(['prune', '--apply'])).built, 'deleted');
      assert.equal(existsSync(built.path), false);
    },
  },
  {
    name: 'land invoked from the workspace it retires',
    run(ctx) {
      const w = ctx.spawn('agent');
      writeFileSync(join(w.path, 'tracked.txt'), 'integrate\n');
      const result = ctx.cli(['merge', 'agent', '--lease', w.lease, '--commit', 'integrate'], w.path);
      assert.equal(result.commit, ctx.git(['rev-parse', 'main']));
      assert.equal(existsSync(w.path), false);
      assert.equal(ctx.git(['branch', '--list', 'graft/agent']), '');
    },
  },
  {
    name: 'merge deletes the graft with its build output and keeps undo and restore',
    run(ctx) {
      const w = ctx.spawn('built');
      mkdirSync(join(w.path, 'target'));
      writeFileSync(join(w.path, 'target', 'out'), 'x');
      writeFileSync(join(w.path, 'feature.txt'), 'f\n');
      commit(ctx, w.path, 'feature');
      const merged = ctx.cli(['merge', 'built', '--lease', w.lease]);
      assert.equal(merged.archived, false);
      assert.equal(existsSync(w.path), false);
      // A replay, with the flag older scripts pass, returns the same receipt.
      assert.equal(ctx.cli(['merge', 'built', '--lease', w.lease, '--discard-ignored']).commit, merged.commit);
      const archives = join(ctx.root, 'project.graft', '.retired');
      assert.equal(readdirSync(archives).filter((n) => n.startsWith('.discarding-')).length, 1);
      // Deletes the set-aside tree; background cleanup is not started in tests.
      ctx.cli(['prune', '--apply']);
      assert.deepEqual(readdirSync(archives).filter((n) => /^\.(discarding|ignored|purging)-/.test(n)), []);
      const undone = ctx.cli(['merge', 'built', '--undo', '--lease', w.lease]);
      assert.equal(readFileSync(join(ctx.repo, 'tracked.txt'), 'utf8'), 'initial\n');
      assert.equal(existsSync(join(ctx.repo, 'feature.txt')), false);
      assert.equal(undone.target, 'main');
    },
  },
  {
    name: 'cleanup runs on its own after merge and at most hourly',
    async run(ctx) {
      const archives = join(ctx.root, 'project.graft', '.retired');
      const discarding = () => (existsSync(archives) ? readdirSync(archives) : []).filter((n) => n.startsWith('.discarding-'));
      // Both grafts are added while cleanup is off, so the first merge starts
      // the first cleanup.
      const grafts = ['first', 'second'].map((name) => {
        const w = ctx.spawn(name);
        mkdirSync(join(w.path, 'target'));
        for (let i = 0; i < 2000; i++) writeFileSync(join(w.path, 'target', `out-${i}`), 'x');
        writeFileSync(join(w.path, `${name}.txt`), `${name}\n`);
        commit(ctx, w.path, name);
        return { name, ...w };
      });
      delete ctx.env.GIT_GRAFT_NO_CLEANUP;
      const [first, second] = grafts;
      assert.equal(ctx.cli(['merge', first.name, '--lease', first.lease]).archived, false);
      // Merge replies before its tree is deleted. A fast disk may already
      // have deleted it, in which case there is nothing to see.
      const pending = existsSync(join(archives, `.discarding-${String(first.result.id)}`));
      ctx.measure('set_aside_tree_seen_after_merge', pending);
      const full = await cleanupLog(ctx, (log) => log.full === true && discarding().length === 0);
      assert.equal(full.error, undefined, JSON.stringify(full));
      assert.deepEqual(discarding(), []);
      assert.equal(existsSync(first.path), false);
      // Within the hour, a merge only deletes what it set aside.
      assert.equal(ctx.cli(['merge', second.name, '--lease', second.lease]).archived, false);
      const quick = await cleanupLog(ctx, (log) => log.full === false && discarding().length === 0);
      assert.equal(quick.error, undefined, JSON.stringify(quick));
      assert.equal(object(object(quick.result).deleted).directories, 1, JSON.stringify(quick));
      assert.deepEqual(discarding(), []);
    },
  },
  {
    name: 'background cleanup started by an MCP host without --allow-exec runs no hook',
    async run(ctx) {
      const marker = join(ctx.root, 'pre-archive-ran');
      const script = join(ctx.root, 'pre-archive.cjs');
      writeFileSync(script, `require('node:fs').appendFileSync(${JSON.stringify(marker)}, 'ran\\n');`);
      writeFileSync(join(ctx.repo, '.graftconfig'), JSON.stringify({ hooks: { teardown: { event: 'pre-archive', argv: [process.execPath, script] } } }));
      commit(ctx, ctx.repo, 'configure grafts');
      ctx.cli(['hook', 'trust']);
      const idle = ctx.spawn('idle');
      expire(ctx, idle.result.id);
      const w = ctx.spawn('merged');
      writeFileSync(join(w.path, 'feature.txt'), 'f\n');
      commit(ctx, w.path, 'feature');
      delete ctx.env.GIT_GRAFT_NO_CLEANUP;
      const tool = await mcpTool(ctx, 'graft_merge', { name: 'merged', lease: w.lease });
      assert.equal(tool.isError, false, JSON.stringify(tool.content));
      const log = await cleanupLog(ctx, (entry) => entry.full === true);
      assert.equal(log.error, undefined, JSON.stringify(log));
      assert.equal(reasons(object(log.result)).idle, 'hooks_not_run', JSON.stringify(log));
      assert.equal(existsSync(marker), false, 'a pre-archive hook ran for an MCP host without --allow-exec');
      assert.equal(readFileSync(join(idle.path, 'tracked.txt'), 'utf8'), 'initial\n');
    },
  },
  {
    name: 'squash_merge_deletes_the_graft',
    run(ctx) {
      const w = ctx.spawn('squashed');
      writeFileSync(join(w.path, 'feature.txt'), 'squashed\n');
      commit(ctx, w.path, 'feature');
      const merged = ctx.cli(['merge', 'squashed', '--lease', w.lease, '--squash']);
      assert.equal(merged.archived, false);
      assert.equal(existsSync(w.path), false);
      assert.equal(readFileSync(join(ctx.repo, 'feature.txt'), 'utf8'), 'squashed\n');
    },
  },
  {
    name: 'merge archives a graft with a stash, without its ignored files',
    run(ctx) {
      const w = ctx.spawn('stashed');
      writeFileSync(join(w.path, 'tracked.txt'), 'stashed edit\n');
      ctx.git(['stash', 'push', '-q'], w.path);
      mkdirSync(join(w.path, 'target'));
      writeFileSync(join(w.path, 'target', 'out'), 'x');
      writeFileSync(join(w.path, 'feature.txt'), 'f\n');
      commit(ctx, w.path, 'feature');
      const merged = ctx.cli(['merge', 'stashed', '--lease', w.lease]);
      assert.equal(merged.archived, true);
      assert.equal(existsSync(w.path), false);
      const entry = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'stashed');
      assert(entry && typeof entry.archive_path === 'string');
      assert.equal(existsSync(join(entry.archive_path, 'target')), false);
      assert.equal(readFileSync(join(entry.archive_path, 'feature.txt'), 'utf8'), 'f\n');
      assert.equal(ctx.git(['show', 'refs/stash:tracked.txt'], entry.archive_path), 'stashed edit');
      assert.equal(ctx.cli(['merge', 'stashed', '--lease', w.lease]).archived, true);
    },
  },
  {
    name: 'merge archives an edited include copy',
    run(ctx) {
      writeFileSync(join(ctx.repo, '.gitignore'), 'ignored/\nnode_modules/\ntarget/\n.venv/\n.env\n');
      commit(ctx, ctx.repo, 'ignore .env');
      writeFileSync(join(ctx.repo, '.env'), 'SECRET=1\n');
      const w = ctx.spawn('configured', ['--include', '.env']);
      assert.equal(readFileSync(join(w.path, '.env'), 'utf8'), 'SECRET=1\n');
      writeFileSync(join(w.path, '.env'), 'SECRET=2\n');
      writeFileSync(join(w.path, 'feature.txt'), 'f\n');
      commit(ctx, w.path, 'feature');
      const merged = ctx.cli(['merge', 'configured', '--lease', w.lease]);
      assert.equal(merged.archived, true);
      const entry = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'configured');
      assert(entry && typeof entry.archive_path === 'string');
      assert.equal(readFileSync(join(entry.archive_path, '.env'), 'utf8'), 'SECRET=2\n');
      assert.equal(readFileSync(join(ctx.repo, '.env'), 'utf8'), 'SECRET=1\n');
    },
  },
  {
    name: 'restore rebuilds a merged graft at its merged commit and runs post-add hooks',
    run(ctx) {
      writeFileSync(join(ctx.repo, '.gitignore'), 'ignored/\nnode_modules/\ntarget/\n.venv/\n.env\n');
      const script = join(ctx.root, 'post-add.cjs');
      writeFileSync(script, "const fs=require('node:fs'); fs.mkdirSync('ignored',{recursive:true}); fs.appendFileSync('ignored/post-add','ran\\n');");
      writeFileSync(join(ctx.repo, '.graftconfig'), JSON.stringify({ hooks: { setup: { event: 'post-add', argv: [process.execPath, script] } } }));
      commit(ctx, ctx.repo, 'configure grafts');
      ctx.cli(['hook', 'trust']);
      writeFileSync(join(ctx.repo, '.env'), 'SECRET=1\n');
      const w = ctx.spawn('rebuilt', ['--include', '.env']);
      assert.equal(readFileSync(join(w.path, 'ignored', 'post-add'), 'utf8'), 'ran\n');
      writeFileSync(join(w.path, 'feature.txt'), 'f\n');
      commit(ctx, w.path, 'feature');
      const merged = ctx.cli(['merge', 'rebuilt', '--lease', w.lease]);
      assert.equal(merged.archived, false);
      assert.equal(existsSync(w.path), false);
      const entry = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'rebuilt');
      assert.equal(entry?.restore, 'rebuild');
      // Undo needs only the record, so it works before the graft is rebuilt.
      ctx.cli(['merge', 'rebuilt', '--undo', '--lease', w.lease]);
      assert.equal(existsSync(join(ctx.repo, 'feature.txt')), false);
      // Undo appends a commit that reverses the merge. Once the branch is
      // reset past the merge, the merged tip leaves the primary; the private
      // merge store keeps it.
      ctx.git(['reset', '-q', '--hard', String(merged.previous)]);
      for (const file of ['FETCH_HEAD', 'ORIG_HEAD']) rmSync(join(ctx.repo, '.git', file), { force: true });
      ctx.git(['reflog', 'expire', '--expire=now', '--all']);
      ctx.git(['gc', '-q', '--prune=now']);
      assert.notEqual(ctx.command('git', ['cat-file', '-e', `${String(merged.graft_tip)}^{commit}`]).status, 0);

      // A rebuild that fails, here on a hook that needs trust, can be retried.
      writeFileSync(join(ctx.repo, '.graftconfig'), JSON.stringify({ hooks: { setup: { event: 'post-add', argv: [process.execPath, script, 'changed'] } } }));
      assert.equal(ctx.fail(['restore', 'rebuilt', '--lease', w.lease]).code, 'hooks_untrusted');
      const retry = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'rebuilt');
      assert.deepEqual([retry?.available, retry?.restore], [true, 'rebuild']);
      const stale = ctx.fail(['remove', 'rebuilt', '--lease', w.lease]);
      assert.equal(stale.code, 'graft_archived');
      assert.match(String(stale.message), /to rebuild it from its last commit/);
      ctx.cli(['hook', 'trust']);

      const restored = ctx.cli(['restore', 'rebuilt', '--lease', w.lease]);
      assert(typeof restored.lease === 'string' && typeof restored.path === 'string');
      assert.notEqual(restored.lease, w.lease);
      assert.equal(restored.path, w.path);
      assert.equal(ctx.git(['rev-parse', 'HEAD'], restored.path), merged.graft_tip);
      assert.equal(ctx.git(['branch', '--show-current'], restored.path), 'graft/rebuilt');
      assert.equal(ctx.git(['status', '--porcelain'], restored.path), '');
      assert.equal(readFileSync(join(restored.path, 'feature.txt'), 'utf8'), 'f\n');
      assert.equal(readFileSync(join(restored.path, '.env'), 'utf8'), 'SECRET=1\n');
      assert.equal(readFileSync(join(restored.path, 'ignored', 'post-add'), 'utf8'), 'ran\n');
      const hooks = array(restored.hooks).map(object);
      assert.deepEqual(hooks.map((hook) => [hook.event, hook.status]), [['post-add', 'ok']]);

      // A retry returns the same graft without running its hooks again.
      const again = ctx.cli(['restore', 'rebuilt', '--lease', w.lease]);
      assert.equal(again.lease, restored.lease);
      assert.equal(again.hooks, undefined);
      assert.equal(readFileSync(join(restored.path, 'ignored', 'post-add'), 'utf8'), 'ran\n');
      // The primary gains no refs from the rebuild.
      assert.equal(ctx.git(['for-each-ref', '--format=%(refname)', 'refs/graft']), '');
      const done = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'rebuilt' && item.phase === 'landed');
      assert.deepEqual([done?.available, done?.restore], [false, undefined]);
    },
  },
  {
    name: 'restore rebuilds a squash-merged graft from the merge store',
    run(ctx) {
      const w = ctx.spawn('squash-rebuilt');
      writeFileSync(join(w.path, 'feature.txt'), 'one\n');
      commit(ctx, w.path, 'first');
      writeFileSync(join(w.path, 'feature.txt'), 'two\n');
      commit(ctx, w.path, 'second');
      const merged = ctx.cli(['merge', 'squash-rebuilt', '--lease', w.lease, '--squash']);
      assert.equal(merged.archived, false);
      const restored = ctx.cli(['restore', 'squash-rebuilt', '--lease', w.lease]);
      assert(typeof restored.path === 'string');
      assert.equal(ctx.git(['rev-parse', 'HEAD'], restored.path), merged.graft_tip);
      assert.equal(ctx.git(['rev-list', '--count', 'HEAD'], restored.path), '3');
      assert.equal(ctx.git(['for-each-ref', '--format=%(refname)', 'refs/graft']), '');
    },
  },
  {
    name: 'restore refuses when the deleted graft\'s commit is gone',
    run(ctx) {
      const before = ctx.git(['rev-parse', 'main']);
      const w = ctx.spawn('lost');
      writeFileSync(join(w.path, 'feature.txt'), 'f\n');
      commit(ctx, w.path, 'feature');
      const head = ctx.git(['rev-parse', 'HEAD'], w.path);
      // Merged by Git, not by Graft, so plain remove deletes the graft.
      ctx.git(['fetch', '-q', w.path, 'HEAD']);
      ctx.git(['merge', '-q', '--ff-only', 'FETCH_HEAD']);
      assert.equal(drop(ctx, 'lost', w.lease).archived, false);
      ctx.cli(['prune', '--apply']);
      ctx.git(['reset', '-q', '--hard', before]);
      for (const file of ['FETCH_HEAD', 'ORIG_HEAD']) rmSync(join(ctx.repo, '.git', file), { force: true });
      ctx.git(['reflog', 'expire', '--expire=now', '--all']);
      ctx.git(['gc', '-q', '--prune=now']);
      assert.notEqual(ctx.command('git', ['cat-file', '-e', `${head}^{commit}`]).status, 0);

      for (let attempt = 0; attempt < 2; attempt++) {
        const refused = ctx.fail(['restore', 'lost', '--lease', w.lease]);
        assert.equal(refused.code, 'restore_unavailable');
        assert.equal(object(refused.details).head, head);
        assert.match(String(refused.message), /no longer in the primary/);
      }
      const entry = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'lost');
      assert.equal(entry?.restore, 'rebuild');
      assert.equal(existsSync(w.path), false);
    },
  },
  {
    name: 'cache purge requires apply, preserves unknown data and validates layers',
    run(ctx) {
      writeFileSync(join(ctx.repo, 'package.json'), JSON.stringify({ name: 'fixture', version: '1.0.0' }));
      writeFileSync(join(ctx.repo, 'package-lock.json'), JSON.stringify({
        name: 'fixture', version: '1.0.0', lockfileVersion: 3, packages: { '': { name: 'fixture', version: '1.0.0' } },
      }));
      commit(ctx, ctx.repo, 'Layer fixture');
      const w = ctx.spawn('agent');
      ctx.cli(['exec', 'agent', '--lease', w.lease, '--', process.execPath, '-e', '']);
      const cacheDir = join(ctx.repo, '.git', 'graft', 'cache');
      const layerDir = join(ctx.repo, '.git', 'graft', 'layers');
      const npm = join(cacheDir, 'npm');
      writeFileSync(join(npm, 'entry'), 'package cache');
      const foreignCache = join(cacheDir, 'fixture');
      const foreignLayer = join(layerDir, 'fixture');
      writeFileSync(foreignCache, 'user cache note');
      writeFileSync(foreignLayer, 'user layer note');
      const modules = join(w.path, 'node_modules', 'example');
      mkdirSync(modules, { recursive: true });
      writeFileSync(join(modules, 'index.js'), 'module.exports = 1;\n');
      function save(key: string): string {
        const layer = ctx.cli(['deps','layer','save','agent','--lease',w.lease, '--key', key, '--copy']);
        assert.equal(typeof layer.digest, 'string');
        return join(layerDir, String(layer.digest));
      }
      const verified = save('verified');
      const changed = save('changed');
      const change = join(changed, 'user-note.txt');
      writeFileSync(change, 'preserve changed layer');
      assert.equal(object(ctx.cli(['prune', '--purge-cache']).cache).eligible, false);
      assert.equal(object(ctx.cli(['prune', '--purge-cache', '--apply']).cache).purged, false);
      assert.ok(existsSync(npm));
      assert.ok(existsSync(verified));
      drop(ctx, 'agent', w.lease, '--discard');
      ctx.cli(['prune', '--apply']);
      assert.ok(existsSync(npm));
      assert.ok(existsSync(verified));
      const preview = object(ctx.cli(['prune', '--purge-cache']).cache);
      assert.equal(preview.eligible, true);
      assert.equal(preview.purged, false);
      assert.ok(existsSync(verified));
      // An explicitly saved layer is user data: every platform keeps it until `deps layer remove`.
      assert(typeof w.result.base === 'string');
      const base = join(ctx.repo, '.git', 'graft', 'bases', w.result.base);
      const packages = ['npm', 'pnpm', 'bun', 'cargo', 'uv', 'sccache'].map(name => join(cacheDir, name));
      const removable = [...packages, ...(existsSync(base) ? [base] : [])];
      const blocked = [foreignCache, foreignLayer, changed];
      const candidates = array(preview.candidates);
      for (const path of removable) assert(candidates.includes(path), `Expected a purge candidate at ${path}`);
      for (const path of [...blocked, verified]) assert(!candidates.includes(path), `Unexpected purge candidate at ${path}`);
      const applied = object(ctx.cli(['prune', '--purge-cache', '--apply']).cache);
      assert.equal(applied.purged, true);
      assert.deepEqual(array(applied.removed).sort(), candidates.sort());
      for (const report of [preview, applied]) {
        const retained = array(report.blocked).map(row => object(row).path);
        for (const path of blocked) assert(retained.includes(path), `Expected blocked cache at ${path}`);
        assert.deepEqual(array(report.kept).map(object), [{ path: verified, reason: 'saved_layer' }]);
      }
      assert.equal(existsSync(base), false);
      assert.equal(existsSync(npm), false);
      assert.equal(readFileSync(join(verified, 'node_modules', 'example', 'index.js'), 'utf8'), 'module.exports = 1;\n');
      assert.equal(readFileSync(foreignCache, 'utf8'), 'user cache note');
      assert.equal(readFileSync(foreignLayer, 'utf8'), 'user layer note');
      assert.equal(readFileSync(change, 'utf8'), 'preserve changed layer');
    },
  },
  {
    name: 'exec holds workspace lock on every platform',
    async run(ctx) {
      const w = ctx.spawn('agent');
      const started = join(ctx.root, 'started');
      const release = join(ctx.root, 'release');
      const script = `const fs=require('node:fs'); fs.writeFileSync(process.argv[1],'started'); const end=Date.now()+15000; const timer=setInterval(()=>{if(fs.existsSync(process.argv[2])){clearInterval(timer);process.exit(0)} if(Date.now()>end){clearInterval(timer);process.exit(2)}},25)`;
      const child = spawnProcess(ctx.bin, ['--repo', ctx.repo, '--json', 'exec', 'agent', '--lease', w.lease, '--', process.execPath, '-e', script, started, release], { env: ctx.env, stdio: ['ignore', 'pipe', 'pipe'] });
      let stderr = '';
      child.stderr.setEncoding('utf8');
      child.stderr.on('data', (data: string) => { stderr += data; });
      child.stdout.resume();
      const exit = new Promise<number | null>((resolve, reject) => {
        child.once('error', reject);
        child.once('close', resolve);
      });
      try {
        const deadline = Date.now() + 10000;
        while (!existsSync(started) && Date.now() < deadline) await delay(25);
        assert.ok(existsSync(started), `exec did not start: ${stderr}`);
        assert.equal(ctx.fail(['remove', 'agent', '--lease', w.lease, '--discard']).code, 'workspace_busy');
        assert.equal(ctx.fail(['move', 'agent', join(ctx.root, 'busy move'), '--lease', w.lease]).code, 'workspace_busy');
        assert.ok(existsSync(w.path));
        const peer = ctx.spawn('peer');
        drop(ctx, 'peer', peer.lease);
        assert.equal(existsSync(peer.path), false);
        writeFileSync(release, 'release');
        assert.equal(await exit, 0, stderr);
        ctx.coverCli('exec');
        drop(ctx, 'agent', w.lease);
      } finally {
        if (!existsSync(release)) writeFileSync(release, 'release');
        if (child.exitCode === null && child.signalCode === null) child.kill();
        await exit.catch(() => undefined);
      }
    },
  },
  {
    name: 'hidden index flags protect local edits from prune and land',
    run(ctx) {
      const w = ctx.spawn('agent');
      const base = ctx.git(['rev-parse', 'HEAD']);
      for (const flag of ['assume-unchanged', 'skip-worktree']) {
        writeFileSync(join(w.path, 'tracked.txt'), flag + '\n');
        ctx.git(['update-index', '--' + flag, 'tracked.txt'], w.path);
        assert.equal(ctx.fail(['remove', 'agent', '--lease', w.lease]).code, 'hidden_changes');
        assert.equal(ctx.fail(['merge', 'agent', '--lease', w.lease]).code, 'hidden_changes');
        assert.equal(readFileSync(join(w.path, 'tracked.txt'), 'utf8'), flag + '\n');
        assert.equal(ctx.git(['rev-parse', 'HEAD']), base);
        ctx.git(['update-index', '--no-' + flag, 'tracked.txt'], w.path);
      }
      drop(ctx, 'agent', w.lease, '--discard');
      ctx.cli(['restore', 'agent', '--lease', w.lease]);
      assert.equal(readFileSync(join(w.path, 'tracked.txt'), 'utf8'), 'skip-worktree\n');
    },
  },
  {
    name: 'symlink redirection is refused',
    run(ctx) {
      const w = ctx.spawn('agent');
      const moved = join(ctx.root, 'moved');
      renameSync(w.path, moved);
      try {
        symlinkSync(moved, w.path, process.platform === 'win32' ? 'junction' : 'dir');
      } catch (error) {
        ctx.unavailable(`Cannot create directory symlink to verify redirection protection: ${String(error)}`);
      }
      try {
        ctx.fail(['remove', 'agent', '--lease', w.lease, '--discard']);
        assert.ok(existsSync(moved));
      } finally {
        unlinkSync(w.path);
      }
      renameSync(moved, w.path);
      drop(ctx, 'agent', w.lease);
    },
  },
  {
    name: 'graft request id survives disconnect and rejects adoption',
    run(ctx) {
      const id = 'b4826629-f8e7-4736-ac38-f2950d40f642';
      const other = '938fb238-a7d9-4c90-a572-13c701d535a1';
      const first = ctx.spawn('agent', ['--request-id', id]);
      assert.equal(first.lease, id);
      const original = ctx.git(['rev-parse', 'HEAD']);
      assert.equal(first.result.base, original);
      writeFileSync(join(ctx.repo, 'new.txt'), 'next\n');
      commit(ctx, ctx.repo, 'advance main');
      const retry = ctx.spawn('agent', ['--request-id', id]);
      assert.equal(retry.lease, id);
      assert.equal(retry.path, first.path);
      assert.equal(retry.result.base, original);
      assert.equal(ctx.git(['rev-parse', 'HEAD'], first.path), original);
      ctx.fail(['add', 'agent', '--request-id', other]);
      ctx.fail(['add', 'agent', '--request-id', id, '--base', 'main']);
      ctx.fail(['add', 'agent', '--request-id', id, '--sparse', 'different']);
      assert.equal(ctx.git(['rev-parse', 'HEAD'], first.path), original);
      drop(ctx, 'agent', id);
      ctx.fail(['add', 'another', '--request-id', id]);
    },
  },
  {
    name: 'concurrent retries of the same graft creation reserve one identity',
    async run(ctx) {
      const id = '80dd84ae-2182-42d5-ad09-1b14d6d9480a';
      const args = ['--repo', ctx.repo, '--json', 'add', 'concurrent', '--request-id', id];
      const spawn = promisify(execFile);
      const attempts = await Promise.allSettled(Array.from({ length: 3 }, () =>
        spawn(ctx.bin, args, { cwd: ctx.repo, env: ctx.env, timeout: 30_000 })));
      const results = attempts.map(attempt => {
        assert.equal(attempt.status, 'fulfilled', attempt.status === 'rejected' ? String(attempt.reason) : undefined);
        return object(JSON.parse(attempt.value.stdout));
      });
      const [first, ...retries] = results;
      assert.equal(first.lease, id);
      assert(typeof first.path === 'string');
      for (const retry of retries) assert.deepEqual(retry, first);
      assert.deepEqual(names(ctx.cli(['list']).workspaces), ['concurrent']);
      assert.equal(ctx.git(['rev-parse', 'HEAD'], first.path), ctx.git(['rev-parse', 'HEAD']));
      ctx.git(['fsck', '--full'], first.path);
      drop(ctx, 'concurrent', id);
      ctx.coverCli('add');
    },
  },
  {
    name: 'prune replay and reused slug reject stale lease',
    run(ctx) {
      const first = ctx.spawn('agent');
      const result = drop(ctx, 'agent', first.lease);
      assert.deepEqual(drop(ctx, 'agent', first.lease), result);
      const next = ctx.spawn('agent');
      assert.notEqual(first.lease, next.lease);
      ctx.fail(['heartbeat', 'agent', '--lease', first.lease]);
      assert.deepEqual(drop(ctx, 'agent', first.lease, '--discard'), result);
      ctx.fail(['restore', 'agent', '--lease', first.lease]);
      assert.ok(existsSync(next.path));
      assert.equal(ctx.cli(['status', 'agent']).id, next.result.id);
      ctx.cli(['heartbeat', 'agent', '--lease', next.lease]);
      drop(ctx, 'agent', next.lease);
    },
  },
  {
    name: 'remove keeps a stash, branches, tags and detached commits unless discard is given',
    async run(ctx) {
      const cases: [string, (path: string) => void, RegExp][] = [
        ['stash', (path) => {
          writeFileSync(join(path, 'tracked.txt'), 'stashed edit\n');
          ctx.git(['stash', 'push', '-q'], path);
        }, /a stash/],
        ['branch', (path) => ctx.git(['branch', 'extra'], path), /branch extra/],
        ['tag', (path) => ctx.git(['tag', 'v1'], path), /tag v1/],
        ['detached', (path) => {
          ctx.git(['checkout', '-q', '--detach'], path);
          writeFileSync(join(path, 'tracked.txt'), 'detached commit\n');
          commit(ctx, path, 'detached');
        }, /HEAD is detached, commits on the detached HEAD/],
        ['committed', (path) => {
          writeFileSync(join(path, 'tracked.txt'), 'unmerged commit\n');
          commit(ctx, path, 'unmerged');
        }, /commits on branch graft\/committed/],
      ];
      for (const [name, setup, found] of cases) {
        const w = ctx.spawn(name);
        setup(w.path);
        const before = work(ctx, w.path);
        const refused = ctx.fail(['remove', name, '--lease', w.lease]);
        assert.equal(refused.code, 'unmerged_work', name);
        assert.match(String(refused.message), found);
        assert.equal(String(refused.message).includes(w.lease), false);
        const tool = await mcpTool(ctx, 'graft_remove', { name, lease: w.lease });
        assert.equal(tool.isError, true, name);
        assert.equal(tool.content.code, 'unmerged_work');
        assert.match(String(tool.content.message), found);
        assert.equal(work(ctx, w.path), before, `remove changed ${name}`);
        const receipt = name === 'stash'
          ? (await mcpTool(ctx, 'graft_remove', { name, lease: w.lease, discard: true })).content
          : drop(ctx, name, w.lease, '--discard');
        assert.equal(receipt.action, 'remove');
        assert.equal(receipt.archived, true, `remove --discard deleted the ${name} graft`);
        assert.equal(receipt.recovery_lease, w.lease);
        assert.equal(existsSync(w.path), false);
        const restored = ctx.cli(['restore', name, '--lease', w.lease]);
        assert.equal(work(ctx, String(restored.path)), before, `the archive lost work of ${name}`);
      }
    },
  },
  {
    name: 'remove names each local change with its status and archives them only with discard',
    async run(ctx) {
      const w = ctx.spawn('edited');
      writeFileSync(join(w.path, 'tracked.txt'), 'uncommitted edit\n');
      writeFileSync(join(w.path, 'notes.txt'), 'untracked notes\n');
      const exclude = join(ctx.git(['rev-parse', '--absolute-git-dir'], w.path), 'info', 'exclude');
      mkdirSync(dirname(exclude), { recursive: true });
      writeFileSync(exclude, 'build/\n');
      mkdirSync(join(w.path, 'build'));
      writeFileSync(join(w.path, 'build', 'out.txt'), 'ignored output\n');
      const before = work(ctx, w.path);
      const expected = {
        paths: [
          { path: 'tracked.txt', status: 'modified' },
          { path: 'notes.txt', status: 'untracked' },
        ],
        count: 2,
        discard_archives: true,
      };
      const refused = ctx.fail(['remove', 'edited', '--lease', w.lease]);
      assert.equal(refused.code, 'local_changes', String(refused.message));
      assert.deepEqual(refused.details, expected);
      assert.match(String(refused.message), /remove --discard/);
      const tool = await mcpTool(ctx, 'graft_remove', { name: 'edited', lease: w.lease });
      assert.equal(tool.isError, true);
      assert.equal(tool.content.code, 'local_changes');
      assert.deepEqual(tool.content.details, expected);
      assert.equal(work(ctx, w.path), before, 'a refused remove changed the graft');
      assert.equal(readFileSync(join(w.path, 'build', 'out.txt'), 'utf8'), 'ignored output\n');
      const receipt = drop(ctx, 'edited', w.lease, '--discard');
      assert.equal(receipt.action, 'remove');
      assert.equal(receipt.archived, true);
      const restored = String(ctx.cli(['restore', 'edited', '--lease', w.lease]).path);
      assert.equal(readFileSync(join(restored, 'tracked.txt'), 'utf8'), 'uncommitted edit\n');
      assert.equal(readFileSync(join(restored, 'notes.txt'), 'utf8'), 'untracked notes\n');
      // Build output exists elsewhere, so the archive does not keep it.
      assert.equal(existsSync(join(restored, 'build')), false);
    },
  },
  {
    name: 'remove deletes a merged graft even with ignored files',
    run(ctx) {
      const w = ctx.spawn('built');
      mkdirSync(join(w.path, 'ignored'));
      writeFileSync(join(w.path, 'ignored', 'x'), 'build output\n');
      const receipt = drop(ctx, 'built', w.lease);
      assert.equal(receipt.action, 'remove');
      assert.equal(receipt.removed, true);
      assert.equal(receipt.archived, false);
      assert.equal(receipt.recovery_lease, w.lease);
      assert.equal(existsSync(w.path), false);
      assert.deepEqual(drop(ctx, 'built', w.lease), receipt);
      assert.equal(array(ctx.cli(['list']).workspaces).length, 0);
    },
  },
  {
    name: 'remove --discard archives only when unique work remains',
    run(ctx) {
      const kept = ctx.spawn('noted');
      writeFileSync(join(kept.path, 'notes'), 'unique notes\n');
      mkdirSync(join(kept.path, 'ignored'));
      writeFileSync(join(kept.path, 'ignored', 'x'), 'build output\n');
      const archived = drop(ctx, 'noted', kept.lease, '--discard');
      assert.equal(archived.archived, true);
      assert.equal(archived.recovery_lease, kept.lease);
      assert.equal(existsSync(kept.path), false);
      const entry = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'noted');
      assert(entry && typeof entry.archive_path === 'string');
      assert.equal(readFileSync(join(entry.archive_path, 'notes'), 'utf8'), 'unique notes\n');
      assert.equal(existsSync(join(entry.archive_path, 'ignored')), false);
      assert.equal(drop(ctx, 'noted', kept.lease, '--discard').archived, true);

      const built = ctx.spawn('built');
      mkdirSync(join(built.path, 'ignored'));
      writeFileSync(join(built.path, 'ignored', 'x'), 'build output\n');
      const deleted = drop(ctx, 'built', built.lease, '--discard');
      assert.equal(deleted.action, 'remove');
      assert.equal(deleted.archived, false);
      assert.equal(deleted.recovery_lease, built.lease);
      assert.equal(existsSync(built.path), false);
      assert.deepEqual(drop(ctx, 'built', built.lease, '--discard'), deleted);
    },
  },
  {
    name: 'plain remove still refuses an edited include copy',
    run(ctx) {
      writeFileSync(join(ctx.repo, '.gitignore'), 'ignored/\nnode_modules/\ntarget/\n.venv/\n.env\n');
      commit(ctx, ctx.repo, 'ignore .env');
      writeFileSync(join(ctx.repo, '.env'), 'SECRET=1\n');
      const w = ctx.spawn('configured', ['--include', '.env']);
      writeFileSync(join(w.path, '.env'), 'SECRET=2\n');
      const refused = ctx.fail(['remove', 'configured', '--lease', w.lease]);
      assert.equal(refused.code, 'local_changes', String(refused.message));
      assert.deepEqual(refused.details, {
        paths: [{ path: '.env', status: 'included' }],
        count: 1,
        discard_archives: true,
      });
      assert.equal(readFileSync(join(w.path, '.env'), 'utf8'), 'SECRET=2\n');
      const archived = drop(ctx, 'configured', w.lease, '--discard');
      assert.equal(archived.archived, true);
      const entry = array(ctx.cli(['list']).recoverable).map(object).find((item) => item.name === 'configured');
      assert(entry && typeof entry.archive_path === 'string');
      assert.equal(readFileSync(join(entry.archive_path, '.env'), 'utf8'), 'SECRET=2\n');
    },
  },
  {
    name: 'prune --purge-archives deletes archives of the age given, with their recovery records',
    run(ctx) {
      const kept = ctx.spawn('kept');
      const gone = ctx.spawn('gone');
      const archived = archive(ctx, 'gone', gone);
      const recovery = String(archived.recovery_lease);
      const archives = join(ctx.root, 'project.graft', '.retired');
      const ids = () => (existsSync(archives) ? readdirSync(archives) : []).filter(name => /^[0-9a-f-]{36}$/.test(name));
      const before = ids();
      assert.equal(before.length, 1);

      // Without the option nothing is said about archives; a larger age finds none.
      const plain = ctx.cli(['prune']);
      assert.deepEqual(plain.archives, { requested: false, older_than_days: 7, purged: [] });
      assert.deepEqual(objectResult(ctx.cli(['prune', '--purge-archives', '1']).archives).purged, []);
      const preview = objectResult(ctx.cli(['prune', '--purge-archives', '0']).archives);
      assert.equal(preview.requested, true);
      assert.equal(preview.older_than_days, 0);
      assert(Array.isArray(preview.purged) && preview.purged.length === 1);
      const entry = objectResult(preview.purged[0]);
      assert.equal(entry.name, 'gone');
      assert.equal(typeof entry.archived_at, 'number');
      assert.deepEqual(ids(), before);
      assert(!JSON.stringify(preview).includes(recovery));

      const applied = ctx.cli(['prune', '--apply', '--purge-archives', '0']);
      const purged = objectResult(applied.archives).purged;
      assert(Array.isArray(purged) && purged.length === 1);
      assert.deepEqual(ids(), []);
      const listed = ctx.cli(['list']);
      assert(Array.isArray(listed.recoverable));
      assert(listed.recoverable.map(objectResult).every(item => item.name !== 'gone'));
      assert.notEqual(ctx.fail(['restore', 'gone', '--lease', recovery]).code, undefined);
      // An active graft is never touched.
      assert.equal(ctx.cli(['status', 'kept']).phase, 'ready');
      ctx.cli(['remove', 'kept', '--lease', kept.lease]);
    },
  },
  {
    name: 'prune --apply --purge-archives deletes the archives its preview names, not the grafts it deletes',
    run(ctx) {
      const gone = ctx.spawn('gone');
      archive(ctx, 'gone', gone);
      const idle = ctx.spawn('idle');
      expire(ctx, idle.result.id);
      const preview = objectResult(ctx.cli(['prune', '--purge-archives', '0']).archives);
      assert.deepEqual(array(preview.purged).map(object).map(item => item.name), ['gone']);

      const applied = ctx.cli(['prune', '--apply', '--purge-archives', '0']);
      assert.equal(reasons(applied).idle, 'deleted');
      const archives = objectResult(applied.archives);
      assert.deepEqual(archives.purged, preview.purged);
      assert.equal('error' in archives, false);
      assert.equal(existsSync(idle.path), false);
      const recoverable = array(ctx.cli(['list']).recoverable).map(object);
      assert.equal(recoverable.find(item => item.name === 'idle')?.restore, 'rebuild');
    },
  },
  {
    name: 'prune --purge-archives refuses an archive directory that is a link',
    run(ctx) {
      const gone = ctx.spawn('gone');
      archive(ctx, 'gone', gone);
      const archives = join(ctx.root, 'project.graft', '.retired');
      const moved = join(ctx.root, 'moved-archives');
      const data = join(ctx.root, 'elsewhere', '.purging-data');
      mkdirSync(data, { recursive: true });
      writeFileSync(join(data, 'file'), 'data');
      renameSync(archives, moved);
      try {
        symlinkSync(dirname(data), archives, process.platform === 'win32' ? 'junction' : 'dir');
      } catch (error) {
        ctx.unavailable(`Cannot create directory symlink to verify redirection protection: ${String(error)}`);
      }
      try {
        ctx.fail(['prune', '--purge-archives', '0']);
        ctx.fail(['prune', '--apply', '--purge-archives', '0']);
        assert.equal(readFileSync(join(data, 'file'), 'utf8'), 'data');
      } finally {
        unlinkSync(archives);
      }
      renameSync(moved, archives);
      ctx.cli(['restore', 'gone', '--lease', gone.lease]);
    },
  },
  {
    name: 'prune --apply reports what it deleted when the purge of archives fails',
    run(ctx) {
      const gone = ctx.spawn('gone');
      archive(ctx, 'gone', gone);
      const archives = join(ctx.root, 'project.graft', '.retired');
      // A plain file under the name a purge sets aside is no archive: the
      // purge leaves it and goes on.
      const stray = join(archives, '.purging-stray');
      writeFileSync(stray, 'not an archive');
      const idle = ctx.spawn('idle');
      expire(ctx, idle.result.id);
      // POSIX refuses to rename a directory over a plain file; Windows may
      // replace the file instead, so the failure is checked on POSIX only.
      const blocked = join(archives, `.purging-${String(gone.result.id)}`);
      if (process.platform !== 'win32') {
        writeFileSync(blocked, '');
        // The command fails, and its error carries the whole reply.
        const failed = ctx.fail(['prune', '--apply', '--purge-archives', '0']);
        assert.equal(failed.code, 'purge_failed');
        const applied = objectResult(failed.details);
        assert.equal(applied.applied, true);
        assert.equal(reasons(applied).idle, 'deleted');
        assert.deepEqual(objectResult(applied.archives).purged, []);
        assert.ok(existsSync(join(archives, String(gone.result.id))));
        unlinkSync(blocked);
      }
      const applied = ctx.cli(['prune', '--apply', '--purge-archives', '0']);
      const report = objectResult(applied.archives);
      // The graft the failed run deleted has expired by now too.
      const expired = process.platform !== 'win32' ? ['gone', 'idle'] : ['gone'];
      assert.deepEqual(array(report.purged).map(object).map(item => item.name).sort(), expired);
      assert.equal(readFileSync(stray, 'utf8'), 'not an archive');
    },
  },
  {
    name: 'prune --purge-archives finishes an interrupted purge whatever the age given',
    run(ctx) {
      const gone = ctx.spawn('gone');
      archive(ctx, 'gone', gone);
      // A purge stopped after it set the archive aside, before it removed
      // the record: the graft is still listed but cannot be restored.
      const archives = join(ctx.root, 'project.graft', '.retired');
      const id = String(gone.result.id);
      renameSync(join(archives, id), join(archives, `.purging-${id}`));
      const listed = () => array(ctx.cli(['list']).recoverable).map(object).some(item => item.name === 'gone');
      assert.ok(listed());

      const preview = objectResult(ctx.cli(['prune', '--purge-archives', '30']).archives);
      assert.deepEqual(array(preview.purged).map(object).map(item => item.name), ['gone']);
      const applied = objectResult(ctx.cli(['prune', '--apply', '--purge-archives', '30']).archives);
      assert.deepEqual(applied.purged, preview.purged);
      assert.equal(existsSync(join(archives, `.purging-${id}`)), false);
      assert.equal(listed(), false);
    },
  },
  {
    name: 'prune expires retired grafts after recovery_days, at least a day',
    run(ctx) {
      writeFileSync(join(ctx.repo, '.graftconfig'), JSON.stringify({ recovery_days: 0 }));
      commit(ctx, ctx.repo, 'expire retired grafts as soon as allowed');
      const w = ctx.spawn('merged');
      writeFileSync(join(w.path, 'feature.txt'), 'f\n');
      commit(ctx, w.path, 'feature');
      ctx.cli(['merge', 'merged', '--lease', w.lease]);
      // 0 counts as one day, so a graft retired just now is kept.
      const fresh = objectResult(ctx.cli(['prune']).archives);
      assert.deepEqual([fresh.requested, fresh.older_than_days, fresh.purged], [false, 1, []]);
      const file = join(ctx.repo, '.git', 'graft', 'workspaces', 'records', `${String(w.result.id)}.json`);
      const record = object(parseExact(readFileSync(file, 'utf8')));
      writeFileSync(file, JSON.stringify({ ...record, archived: Math.floor(Date.now() / 1000) - 25 * 60 * 60 }));
      const preview = objectResult(ctx.cli(['prune']).archives);
      assert.deepEqual(array(preview.purged).map(object).map(item => item.name), ['merged']);
      const applied = ctx.cli(['prune', '--apply']);
      const archives = objectResult(applied.archives);
      assert.deepEqual(array(archives.purged).map(object).map(item => item.name), ['merged']);
      assert.deepEqual(applied.merged_archives, []);
      assert.equal(ctx.fail(['restore', 'merged', '--lease', w.lease]).code, 'lease_mismatch');
    },
  },
  {
    name: 'prune previews and applies only expired grafts with nothing unmerged or running',
    async run(ctx) {
      const clean = ctx.spawn('clean');
      const ignored = ctx.spawn('ignored');
      mkdirSync(join(ignored.path, '.git', 'info'), { recursive: true });
      writeFileSync(join(ignored.path, '.git', 'info', 'exclude'), 'build/\n');
      mkdirSync(join(ignored.path, 'build'));
      writeFileSync(join(ignored.path, 'build', 'output'), 'build output');
      const tagged = ctx.spawn('tagged');
      ctx.git(['tag', 'keep'], tagged.path);
      const locked = ctx.spawn('locked');
      ctx.cli(['lock', 'locked', '--lease', locked.lease, '--reason', 'keep']);
      const running = ctx.spawn('running');
      const started = join(ctx.root, 'started');
      const release = join(ctx.root, 'release');
      const script = `const fs=require('node:fs'); fs.writeFileSync(process.argv[1],'started'); const end=Date.now()+30000; const timer=setInterval(()=>{if(fs.existsSync(process.argv[2])){clearInterval(timer);process.exit(0)} if(Date.now()>end){clearInterval(timer);process.exit(2)}},25)`;
      const child = spawnProcess(ctx.bin, ['--repo', ctx.repo, '--json', 'exec', 'running', '--lease', running.lease, '--', process.execPath, '-e', script, started, release], { env: ctx.env, stdio: ['ignore', 'pipe', 'pipe'] });
      let stderr = '';
      child.stderr.setEncoding('utf8').on('data', (data: string) => { stderr += data; });
      child.stdout.resume();
      const exit = new Promise<number | null>((resolve, reject) => {
        child.once('error', reject);
        child.once('close', resolve);
      });
      try {
        const deadline = Date.now() + 10000;
        while (!existsSync(started) && Date.now() < deadline) await delay(25);
        assert.ok(existsSync(started), `exec did not start: ${stderr}`);
        const grafts = [clean, ignored, tagged, locked, running];
        for (const w of grafts) expire(ctx, w.result.id);
        const kept = [tagged, locked, running].map((w) => [w, work(ctx, w.path)] as const);
        const expected = { clean: 'eligible', ignored: 'eligible', locked: 'locked', running: 'busy', tagged: 'changed' };
        const preview = ctx.cli(['prune']);
        assert.equal(preview.applied, false);
        assert.deepEqual(reasons(preview), expected);
        assert.equal('damaged_records' in preview, false);
        assert.ok(existsSync(clean.path));
        const applied = ctx.cli(['prune', '--apply']);
        assert.deepEqual(reasons(applied), { ...expected, clean: 'deleted', ignored: 'deleted' });
        assert.equal(JSON.stringify([preview, applied]).includes(clean.lease), false, 'prune disclosed a lease');
        assert.equal(existsSync(clean.path), false);
        assert.equal(existsSync(ignored.path), false);
        for (const [w, before] of kept) assert.equal(work(ctx, w.path), before, `prune changed ${w.path}`);
        assert.deepEqual(applied.deleted, { directories: 2, failed: [] });
        writeFileSync(release, 'release');
        assert.equal(await exit, 0, stderr);
      } finally {
        if (!existsSync(release)) writeFileSync(release, 'release');
        if (child.exitCode === null && child.signalCode === null) child.kill();
        await exit.catch(() => undefined);
      }
      ctx.cli(['restore', 'clean', '--lease', clean.lease]);
    },
  },
  {
    name: 'an agent whose graft was pruned is told it was deleted and can restore it',
    async run(ctx) {
      const w = ctx.spawn('idle');
      const head = ctx.git(['rev-parse', 'HEAD'], w.path);
      expire(ctx, w.result.id);
      assert.equal(reasons(ctx.cli(['prune', '--apply'])).idle, 'deleted');
      for (const args of [
        ['heartbeat', 'idle', '--lease', w.lease],
        ['exec', 'idle', '--lease', w.lease, '--', process.execPath, '-e', ''],
        ['merge', 'idle', '--lease', w.lease],
        ['lock', 'idle', '--lease', w.lease],
      ]) {
        const error = ctx.fail(args);
        assert.equal(error.code, 'graft_archived', args[0]);
        assert.match(String(error.message), /was removed and its files were deleted/);
        assert.match(String(error.message), /git graft restore idle --lease/);
        assert.equal(object(error.details).archived_by, 'remove_or_prune');
        assert.equal(object(error.details).files, 'deleted');
        assert.equal(JSON.stringify(error).includes(w.lease), false, `${args[0]} disclosed the lease`);
      }
      const tool = await mcpTool(ctx, 'graft_renew', { name: 'idle', lease: w.lease });
      assert.equal(tool.isError, true);
      assert.equal(tool.content.code, 'graft_archived');
      const restored = ctx.cli(['restore', 'idle', '--lease', w.lease]);
      assert.equal(ctx.git(['rev-parse', 'HEAD'], String(restored.path)), head);
      ctx.cli(['heartbeat', 'idle', '--lease', String(restored.lease)]);
    },
  },
  {
    name: 'remove discard after a merge landed reports the later commits as unmerged',
    run(ctx) {
      const w = ctx.spawn('advanced');
      writeFileSync(join(w.path, 'feature.txt'), 'merged\n');
      commit(ctx, w.path, 'merged feature');
      const tip = ctx.git(['rev-parse', 'HEAD'], w.path);
      // Stop the merge after Git commits the destination, leaving its plan
      // pending, then commit in the graft before it is archived.
      leaveIndexedCheckoutJournal(ctx, ['merge', 'advanced', '--lease', w.lease]);
      assert.equal(ctx.git(['rev-parse', 'main']), tip);
      writeFileSync(join(w.path, 'later.txt'), 'later work\n');
      commit(ctx, w.path, 'later work');
      const later = ctx.git(['rev-parse', 'HEAD'], w.path);
      assert.notEqual(later, tip, 'the graft did not gain a commit');
      const receipt = drop(ctx, 'advanced', w.lease, '--discard');
      assert.equal(receipt.action, 'remove');
      assert.equal(receipt.unmerged_commits, true);
      assert.equal(receipt.head, later);
      assert.equal(receipt.graft_tip, tip);
      assert.equal(receipt.commit, tip);
      assert.deepEqual(drop(ctx, 'advanced', w.lease, '--discard'), receipt);
      assert.equal(ctx.fail(['heartbeat', 'advanced', '--lease', w.lease]).code, 'graft_archived');
      const restored = ctx.cli(['restore', 'advanced', '--lease', w.lease]);
      assert.equal(ctx.git(['rev-parse', 'HEAD'], String(restored.path)), later);
    },
  },
  {
    name: 'a torn record is reported and kept while other grafts keep working',
    run(ctx) {
      const torn = ctx.spawn('torn');
      const other = ctx.spawn('other');
      assert(typeof torn.result.id === 'string');
      const file = join(ctx.repo, '.git', 'graft', 'workspaces', 'records', `${torn.result.id}.json`);
      const bytes = readFileSync(file);
      writeFileSync(file, bytes.subarray(0, bytes.length >> 1));
      const damaged = readFileSync(file);
      const listed = ctx.cli(['list']);
      assert.deepEqual(names(listed.workspaces), ['other']);
      const report = array(listed.damaged_records).map(object);
      assert.equal(report.length, 1);
      assert.equal(report[0].file, file);
      assert.equal(JSON.stringify(listed).includes(torn.lease), false, 'list disclosed a damaged record lease');
      assert.equal(ctx.fail(['heartbeat', 'torn', '--lease', torn.lease]).code, 'record_damaged');
      expire(ctx, other.result.id);
      const pruned = ctx.cli(['prune', '--apply']);
      assert.deepEqual(reasons(pruned), { other: 'deleted' }, JSON.stringify(pruned.retained));
      assert.equal(array(pruned.damaged_records).length, 1);
      ctx.cli(['restore', 'other', '--lease', other.lease]);
      assert.deepEqual(readFileSync(file), damaged);
      assert.equal(readFileSync(join(torn.path, 'tracked.txt'), 'utf8'), 'initial\n');
    },
  },
  {
    name: 'one record naming another primary is damaged while the rest keep working',
    run(ctx) {
      const foreign = ctx.spawn('foreign');
      const other = ctx.spawn('other');
      assert(typeof foreign.result.id === 'string');
      const file = join(ctx.repo, '.git', 'graft', 'workspaces', 'records', `${foreign.result.id}.json`);
      const record = object(parseExact(readFileSync(file, 'utf8')));
      writeFileSync(file, JSON.stringify({ ...record, project: join(ctx.root, 'another primary') }));
      const edited = readFileSync(file);
      // Only a primary whose records all name one other path counts as moved.
      const listed = ctx.cli(['list']);
      assert.deepEqual(names(listed.workspaces), ['other']);
      const report = array(listed.damaged_records).map(object);
      assert.equal(report.length, 1);
      assert.match(String(report[0].error), /different primary/);
      assert.equal(ctx.fail(['heartbeat', 'foreign', '--lease', foreign.lease]).code, 'record_damaged');
      ctx.cli(['heartbeat', 'other', '--lease', other.lease]);
      assert.deepEqual(readFileSync(file), edited);
      assert.equal(readFileSync(join(foreign.path, 'tracked.txt'), 'utf8'), 'initial\n');
    },
  },
];
