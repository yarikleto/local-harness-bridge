import fsPromises from 'node:fs/promises';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import childProcess, { execFileSync } from 'node:child_process';
import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { after, before, mock, test } from 'node:test';
import { buildChildEnv } from '../src/env.ts';
import {
  createWorktree,
  listWorktrees,
  pruneWorktrees,
  removeWorktree,
  worktreeRoot,
  WorktreeError,
} from '../src/worktree.ts';

let base: string;
let repo: string;
const savedDataHome = process.env.XDG_DATA_HOME;

// Fixture commits must not follow a GIT_DIR inherited from a hook into the real repository.
function git(cwd: string, ...args: string[]): string {
  return execFileSync('git', args, { cwd, env: buildChildEnv(process.env), encoding: 'utf8' });
}

before(() => {
  base = realpathSync(mkdtempSync(join(tmpdir(), 'llmb-wt-test-')));
  repo = join(base, 'repo');
  process.env.XDG_DATA_HOME = join(base, 'data');
  execFileSync('mkdir', ['-p', repo]);
  git(repo, 'init', '-q', '-b', 'main');
  writeFileSync(join(repo, 'a.txt'), 'a\n');
  git(repo, 'add', 'a.txt');
  git(repo, '-c', 'user.email=t@example.com', '-c', 'user.name=t', 'commit', '-qm', 'init');
});

after(() => {
  if (savedDataHome === undefined) delete process.env.XDG_DATA_HOME;
  else process.env.XDG_DATA_HOME = savedDataHome;
  rmSync(base, { recursive: true, force: true });
});

test('creates worktrees concurrently outside the repo, on generated and explicit branches', async () => {
  const [generated, explicit] = await Promise.all([
    createWorktree(repo, { name: 'Card #1' }),
    createWorktree(repo, { branch: 'card-2' }),
  ]);
  assert.match(generated.branch ?? '', /^llmb\/card-1\/\d{8}-\d{6}-[0-9a-f]{6}$/);
  assert.equal(explicit.branch, 'card-2');
  for (const tree of [generated, explicit]) {
    assert.equal(tree.managed, true);
    assert.ok(tree.path.startsWith(join(base, 'data', 'llm-bridge', 'worktrees')));
    assert.ok(existsSync(join(tree.path, 'a.txt')));
  }
});

test('returns the existing managed worktree for a branch instead of failing', async () => {
  const first = await createWorktree(repo, { branch: 'card-3' });
  const second = await createWorktree(repo, { branch: 'card-3' });
  assert.equal(second.path, first.path);
});

test('refuses a branch checked out in an unmanaged worktree', async () => {
  await assert.rejects(createWorktree(repo, { branch: 'main' }), WorktreeError);
});

test('creates a new branch from the given base', async () => {
  const tree = await createWorktree(repo, { branch: 'from-base', base: 'main' });
  assert.equal(git(tree.path, 'rev-parse', 'HEAD'), git(repo, 'rev-parse', 'main'));
});

test('keeps branches that sanitize to the same name apart', async () => {
  const [slash, dash] = await Promise.all([
    createWorktree(repo, { branch: 'feat/x' }),
    createWorktree(repo, { branch: 'feat-x' }),
  ]);
  assert.notEqual(slash.path, dash.path);
  assert.equal(slash.branch, 'feat/x');
  assert.equal(dash.branch, 'feat-x');
});

test('refuses to discard uncommitted changes or an unmerged branch without force', async () => {
  const dirty = await createWorktree(repo, { branch: 'dirty-work' });
  writeFileSync(join(dirty.path, 'wip.txt'), 'x');
  await assert.rejects(removeWorktree(repo, dirty.path), /uncommitted changes/);
  assert.ok(existsSync(dirty.path));

  const ahead = await createWorktree(repo, { branch: 'ahead-work' });
  writeFileSync(join(ahead.path, 'new.txt'), 'x');
  git(ahead.path, 'add', 'new.txt');
  git(ahead.path, '-c', 'user.email=t@example.com', '-c', 'user.name=t', 'commit', '-qm', 'agent work');
  await assert.rejects(removeWorktree(repo, ahead.path, { deleteBranch: true }), /not merged/);
  assert.ok(existsSync(ahead.path), 'a refused removal must leave the worktree in place');
  await removeWorktree(repo, ahead.path, { deleteBranch: true, force: true });
  assert.equal(git(repo, 'branch', '--list', 'ahead-work').trim(), '');
});

test('removes a managed worktree with uncommitted changes when forced, deleting its branch', async () => {
  const tree = await createWorktree(repo, { branch: 'to-remove' });
  writeFileSync(join(tree.path, 'dirty.txt'), 'x');
  await removeWorktree(repo, tree.path, { deleteBranch: true, force: true });
  assert.equal(existsSync(tree.path), false);
  assert.equal(
    (await listWorktrees(repo)).some((t) => t.branch === 'to-remove'),
    false,
  );
  assert.equal(git(repo, 'branch', '--list', 'to-remove').trim(), '');
});

test('refuses to remove the main checkout', async () => {
  await assert.rejects(removeWorktree(repo, repo), /not created by llmb/);
});

test('prune deletes directories git no longer tracks', async () => {
  const tree = await createWorktree(repo, { branch: 'stale' });
  git(repo, 'worktree', 'remove', '--force', tree.path);
  execFileSync('mkdir', ['-p', tree.path]);
  const removed = await pruneWorktrees(repo);
  assert.deepEqual(removed, [tree.path]);
  assert.equal(existsSync(tree.path), false);
});

test('prune unlinks outside and dangling symlinks while retaining registered worktrees', async () => {
  const root = await worktreeRoot(repo);
  const outside = join(base, 'outside-prune');
  mkdirSync(outside);
  const sentinel = join(outside, 'sentinel.txt');
  writeFileSync(sentinel, 'keep me');
  const outsideLink = join(root, 'outside-link');
  const danglingLink = join(root, 'dangling-link');
  symlinkSync(outside, outsideLink);
  symlinkSync(join(base, 'missing-target'), danglingLink);
  const registered = await createWorktree(repo, { branch: 'prune-keeps-registered' });
  const registeredAlias = join(root, 'registered-alias');
  symlinkSync(registered.path, registeredAlias);

  const removed = await pruneWorktrees(repo);
  assert.deepEqual(new Set(removed), new Set([outsideLink, danglingLink, registeredAlias]));
  assert.equal(readFileSync(sentinel, 'utf8'), 'keep me');
  for (const path of removed) assert.throws(() => lstatSync(path), { code: 'ENOENT' });
  assert.ok(existsSync(join(registered.path, 'a.txt')));
  assert.ok((await listWorktrees(repo)).some((tree) => tree.path === registered.path));
});

// Keep malformed-root tests away from worktrees created by the other fixtures.
async function withIsolatedRoot(check: (root: string) => Promise<void>): Promise<void> {
  const previous = process.env.XDG_DATA_HOME;
  process.env.XDG_DATA_HOME = join(base, `isolated-${Math.random().toString(16).slice(2)}`);
  try {
    await check(await worktreeRoot(repo));
  } finally {
    process.env.XDG_DATA_HOME = previous;
  }
}

test('prune deliberately returns no removals when the managed root is missing', async () => {
  await withIsolatedRoot(async () => {
    assert.deepEqual(await pruneWorktrees(repo), []);
  });
});

test('prune exposes a non-directory root error', async () => {
  await withIsolatedRoot(async (root) => {
    mkdirSync(dirname(root), { recursive: true });
    writeFileSync(root, 'not a directory');
    await assert.rejects(pruneWorktrees(repo), { code: 'ENOTDIR' });
    assert.equal(readFileSync(root, 'utf8'), 'not a directory');
  });
});

test('prune refuses a symlink as the managed root', async () => {
  await withIsolatedRoot(async (root) => {
    const outside = join(base, 'outside-root');
    mkdirSync(outside);
    writeFileSync(join(outside, 'sentinel.txt'), 'keep root target');
    mkdirSync(dirname(root), { recursive: true });
    symlinkSync(outside, root);
    await assert.rejects(pruneWorktrees(repo), /symlink; refusing to prune/);
    assert.equal(readFileSync(join(outside, 'sentinel.txt'), 'utf8'), 'keep root target');
    assert.ok(lstatSync(root).isSymbolicLink());
  });
});

test('prune propagates permission errors reading the managed root', { skip: process.getuid?.() === 0 }, async () => {
  await withIsolatedRoot(async (root) => {
    mkdirSync(root, { recursive: true });
    chmodSync(root, 0o000);
    try {
      await assert.rejects(pruneWorktrees(repo), { code: 'EACCES' });
    } finally {
      chmodSync(root, 0o700);
    }
  });
});

function legacyRoot(checkout: string): string {
  const label =
    basename(checkout)
      .toLowerCase()
      .replace(/[^a-z0-9._-]+/g, '-')
      .replace(/^-+|-+$/g, '') || 'x';
  return join(
    process.env.XDG_DATA_HOME!,
    'llm-bridge',
    'worktrees',
    `${label}-${createHash('sha256').update(checkout).digest('hex').slice(0, 8)}`,
  );
}

test('main, linked and symlinked checkout paths share identity, reuse, creation and removal', async () => {
  const linked = await createWorktree(repo, { branch: 'identity-linked' });
  const alias = join(base, 'checkout alias');
  symlinkSync(linked.path, alias);
  const root = await worktreeRoot(repo);
  assert.equal(await worktreeRoot(linked.path), root);
  assert.equal(await worktreeRoot(alias), root);
  for (const entry of [repo, linked.path, alias]) {
    assert.deepEqual(await listWorktrees(entry), await listWorktrees(repo));
    assert.equal((await createWorktree(entry, { branch: linked.branch })).path, linked.path);
  }
  for (const [i, entry] of [repo, linked.path, alias].entries()) {
    const created = await createWorktree(entry, { branch: `identity-created-${i}` });
    assert.equal(dirname(created.path), root);
    await removeWorktree(entry, created.path, { deleteBranch: true });
    assert.equal(existsSync(created.path), false);
  }
  const targetAlias = join(base, 'target alias');
  const target = await createWorktree(alias, { branch: 'identity-target' });
  symlinkSync(target.path, targetAlias);
  await removeWorktree(alias, targetAlias, { deleteBranch: true });
  assert.equal(existsSync(target.path), false);
  for (const useAlias of [false, true]) {
    const own = await createWorktree(repo, { branch: `self-removal-${useAlias}` });
    const ownAlias = join(base, `own alias-${useAlias}`);
    symlinkSync(own.path, ownAlias);
    await removeWorktree(useAlias ? ownAlias : own.path, own.path, { deleteBranch: true });
    assert.equal(existsSync(own.path), false);
    assert.equal(git(repo, 'branch', '--list', own.branch!).trim(), '');
  }
});

test('NUL porcelain paths preserve spaces, embedded and trailing newlines through all operations', async () => {
  const unusualRepo = join(base, 'repo with space\nline\n');
  mkdirSync(unusualRepo);
  git(unusualRepo, 'init', '-q', '-b', 'main');
  writeFileSync(join(unusualRepo, 'a'), 'a');
  git(unusualRepo, 'add', 'a');
  git(unusualRepo, '-c', 'user.email=t@example.com', '-c', 'user.name=t', 'commit', '-qm', 'init');
  const previous = process.env.XDG_DATA_HOME;
  process.env.XDG_DATA_HOME = join(base, 'data with space\nline\n');
  try {
    const linkedPath = join(base, 'linked with space\nline\n');
    git(unusualRepo, 'worktree', 'add', '-qb', 'unusual-linked', linkedPath);
    const alias = join(base, 'unusual alias\n');
    symlinkSync(linkedPath, alias);
    for (const entry of [unusualRepo, linkedPath, alias]) {
      const trees = await listWorktrees(entry);
      assert.ok(trees.some((tree) => tree.path === unusualRepo));
      assert.ok(trees.some((tree) => tree.path === linkedPath));
      assert.equal(await worktreeRoot(entry), await worktreeRoot(unusualRepo));
      const created = await createWorktree(entry, { branch: 'unusual-managed' });
      assert.equal(created.managed, true);
      assert.equal((await createWorktree(unusualRepo, { branch: 'unusual-managed' })).path, created.path);
      await removeWorktree(entry, created.path, { deleteBranch: true });
      assert.equal(existsSync(created.path), false);
    }
  } finally {
    process.env.XDG_DATA_HOME = previous;
  }
});

test('legacy main and linked roots remain managed and reusable without moving checkouts', async () => {
  const legacyMainPath = join(legacyRoot(repo), 'old main checkout');
  git(repo, 'worktree', 'add', '-qb', 'legacy-main', legacyMainPath);
  const legacyLinkedPath = join(legacyRoot(legacyMainPath), 'old linked checkout\n');
  git(repo, 'worktree', 'add', '-qb', 'legacy-linked', legacyLinkedPath);
  for (const entry of [repo, legacyMainPath, legacyLinkedPath]) {
    for (const [branch, path] of [
      ['legacy-main', legacyMainPath],
      ['legacy-linked', legacyLinkedPath],
    ]) {
      assert.equal((await listWorktrees(entry)).find((tree) => tree.branch === branch)?.managed, true);
      assert.equal((await createWorktree(entry, { branch })).path, path);
      assert.ok(existsSync(path!));
    }
  }
  const stale = join(legacyRoot(repo), 'legacy stale');
  mkdirSync(stale);
  assert.ok((await pruneWorktrees(legacyLinkedPath)).includes(stale));
  assert.ok(existsSync(legacyMainPath));
  await removeWorktree(repo, legacyLinkedPath, { deleteBranch: true });
  await removeWorktree(repo, legacyMainPath, { deleteBranch: true });
});

test('ambiguous managed roots refuse reuse, creation, removal and pruning without relocating data', async () => {
  const root = legacyRoot(repo);
  const foreignRepo = join(root, 'foreign repo');
  mkdirSync(foreignRepo, { recursive: true });
  git(foreignRepo, 'init', '-q');
  const sentinel = join(foreignRepo, 'sentinel');
  writeFileSync(sentinel, 'preserve');
  try {
    await assert.rejects(listWorktrees(repo), /ambiguous ownership/);
    await assert.rejects(createWorktree(repo, { branch: 'ambiguous-create' }), /ambiguous ownership/);
    await assert.rejects(removeWorktree(repo, repo), /ambiguous ownership/);
    await assert.rejects(pruneWorktrees(repo), /ambiguous ownership/);
    assert.equal(readFileSync(sentinel, 'utf8'), 'preserve');
  } finally {
    rmSync(foreignRepo, { recursive: true, force: true });
  }
});

test('bare repository operations retain the unsupported checkout error', async () => {
  const bare = join(base, 'bare.git');
  mkdirSync(bare);
  git(bare, 'init', '--bare', '-q');
  await assert.rejects(worktreeRoot(bare), WorktreeError);
  await assert.rejects(listWorktrees(bare), WorktreeError);
  await assert.rejects(createWorktree(bare), WorktreeError);
});

test('a legacy root whose source checkout vanished remains unmanaged and untouched', async () => {
  const missingSource = join(base, 'former source checkout');
  const orphan = join(legacyRoot(missingSource), 'legacy orphan');
  git(repo, 'worktree', 'add', '-qb', 'legacy-orphan', orphan);
  assert.equal((await listWorktrees(repo)).find((tree) => tree.path === orphan)?.managed, false);
  await assert.rejects(createWorktree(repo, { branch: 'legacy-orphan' }), /already checked out/);
  await assert.rejects(removeWorktree(repo, orphan), /not created by llmb/);
  await pruneWorktrees(repo);
  assert.ok(existsSync(join(orphan, 'a.txt')));
  git(repo, 'worktree', 'remove', orphan);
});

// Force only the branch probe to fail: prior identity/list discovery still uses real Git.
test('branch absence creates a new branch, but operational probe errors propagate without worktree creation', async () => {
  const missing = await createWorktree(repo, { branch: 'branch-probe-absent' });
  assert.equal(missing.branch, 'branch-probe-absent');
  const original = childProcess.execFile;
  let additions = 0;
  const probe = mock.method(
    childProcess,
    'execFile',
    (bin: string, args: string[], options: unknown, callback: Function) => {
      if (args[0] === 'show-ref') {
        const error = Object.assign(new Error('probe denied'), { code: 128 });
        queueMicrotask(() => callback(error, '', 'probe denied'));
        return undefined;
      }
      if (args[0] === 'worktree' && args[1] === 'add') additions++;
      return Reflect.apply(original, childProcess, [bin, args, options, callback]);
    },
  );
  syncBuiltinESMExports();
  try {
    await assert.rejects(createWorktree(repo, { branch: 'branch-probe-denied' }), /show-ref.*probe denied/);
    assert.equal(additions, 0);
  } finally {
    probe.mock.restore();
    syncBuiltinESMExports();
  }
});

test('worktree path resolution propagates permission failures instead of deleting by fallback path', async () => {
  const tree = await createWorktree(repo, { branch: 'path-probe-denied' });
  const original = fsPromises.realpath;
  const probe = mock.method(fsPromises, 'realpath', (path: string, ...args: unknown[]) => {
    if (path === tree.path) return Promise.reject(Object.assign(new Error('path denied'), { code: 'EACCES' }));
    return Reflect.apply(original, fsPromises, [path, ...args]);
  });
  syncBuiltinESMExports();
  try {
    await assert.rejects(removeWorktree(repo, tree.path), /path denied/);
    assert.ok(existsSync(tree.path));
  } finally {
    probe.mock.restore();
    syncBuiltinESMExports();
    await removeWorktree(repo, tree.path);
  }
});
