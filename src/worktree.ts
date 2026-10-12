import { execFile } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { lstat, mkdir, readdir, realpath, rm } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, dirname, isAbsolute, join, relative, resolve } from 'node:path';
import { buildChildEnv } from './env.ts';

export interface WorktreeInfo {
  path: string;
  branch?: string;
  head: string;
  /** Created by llmb (lives under the llmb worktree root), so `removeWorktree` may delete it. */
  managed: boolean;
}

export interface CreateWorktreeOptions {
  /** Existing or new branch to check out. Omit for a fresh `llmb/<name>/<time>-<suffix>` branch. */
  branch?: string;
  /** Start point when the branch has to be created. Defaults to HEAD. */
  base?: string;
  /** Label folded into a generated branch name. */
  name?: string;
}

export class WorktreeError extends Error {}

const GIT_TIMEOUT_MS = 30_000;

/** `$XDG_DATA_HOME/llm-bridge/worktrees/<repo>-<hash>`: outside the repo, so the main checkout never sees agent worktrees. */
export async function worktreeRoot(repo: string, env: NodeJS.ProcessEnv = process.env): Promise<string> {
  const top = await repoTopLevel(repo);
  const common = await repoCommonDir(top);
  return rootForIdentity(dirname(common), common, env);
}

/**
 * Creates a worktree for `branch`, or returns the existing llmb-managed one so a card's follow-up runs
 * land in the same checkout. Fails if the branch is checked out somewhere llmb does not manage.
 */
export async function createWorktree(repo: string, options: CreateWorktreeOptions = {}): Promise<WorktreeInfo> {
  const top = await repoTopLevel(repo);
  const root = await worktreeRoot(top);
  const branch = options.branch ?? generatedBranch(options.name);
  // The hash keeps branches that sanitize alike (feature/x, feature-x, Feature/X) in separate directories.
  const path = join(root, `${sanitize(branch)}-${createHash('sha256').update(branch).digest('hex').slice(0, 6)}`);

  const existing = (await listWorktrees(top)).find((tree) => tree.branch === branch);
  if (existing) {
    if (!existing.managed) {
      throw new WorktreeError(`branch "${branch}" is already checked out at ${existing.path}; pick another branch`);
    }
    return existing;
  }

  await mkdir(root, { recursive: true });
  // Concurrent `worktree add -b` calls otherwise race on .git/config.lock while recording upstream settings.
  const add = ['-c', 'branch.autoSetupMerge=false', '-c', 'push.autoSetupRemote=false', 'worktree', 'add'];
  if (await branchExists(top, branch)) {
    await git(top, [...add, path, branch]);
  } else {
    await git(top, [...add, '-b', branch, path, options.base ?? 'HEAD']);
  }
  const created = (await listWorktrees(top)).find((tree) => tree.branch === branch);
  if (!created) throw new WorktreeError(`git reported success but no worktree for "${branch}" is listed`);
  return created;
}

export async function listWorktrees(repo: string): Promise<WorktreeInfo[]> {
  const top = await repoTopLevel(repo);
  const trees = parseWorktrees(await git(top, ['worktree', 'list', '--porcelain', '-z']));
  const roots = await managedRoots(top, trees);
  for (const tree of trees) {
    const path = await realpathOrSelf(tree.path);
    tree.managed = roots.some((root) => isWithin(root, path));
  }
  return trees;
}

/**
 * Removes an llmb-managed worktree and optionally its branch. Without `force` it refuses to throw away uncommitted
 * changes or a branch whose commits are not merged anywhere.
 */
export async function removeWorktree(
  repo: string,
  path: string,
  { deleteBranch = false, force = false }: { deleteBranch?: boolean; force?: boolean } = {},
): Promise<void> {
  const top = await repoTopLevel(repo);
  const target = await realpathOrSelf(path);
  const trees = await listWorktrees(top);
  const tree = await findAsync(trees, async (candidate) => (await realpathOrSelf(candidate.path)) === target);
  if (!tree) throw new WorktreeError(`${path} is not a worktree of ${top}`);
  if (!tree.managed) throw new WorktreeError(`${path} was not created by llmb; refusing to remove it`);
  if (!force && (await git(tree.path, ['status', '--porcelain'])).trim() !== '') {
    throw new WorktreeError(`${tree.path} has uncommitted changes; pass force to discard them`);
  }
  // Checked before anything is removed, so a refusal leaves the worktree in place.
  if (
    !force &&
    deleteBranch &&
    tree.branch &&
    (await git(top, ['branch', '--merged', 'HEAD', '--list', tree.branch])).trim() === ''
  ) {
    throw new WorktreeError(`branch "${tree.branch}" has commits not merged into HEAD; pass force to delete it anyway`);
  }
  // The caller may be the checkout being removed; retain a surviving Git directory for branch deletion.
  const common = await repoCommonDir(top);
  await git(top, ['worktree', 'remove', ...(force ? ['--force'] : []), tree.path]);
  if (deleteBranch && tree.branch) await git(common, ['branch', '-D', tree.branch]);
}

/**
 * Drops Git's vanished-worktree records and removes unregistered direct entries of the managed root.
 * Symlinks are unlinked, never traversed. This is not safe against concurrent hostile path replacement.
 */
export async function pruneWorktrees(repo: string): Promise<string[]> {
  const top = await repoTopLevel(repo);
  await git(top, ['worktree', 'prune']);
  const trees = await listWorktrees(top);
  const roots = await managedRoots(top, trees);
  const removed: string[] = [];
  for (const expectedRoot of roots) {
    let root: string;
    let entries: string[];
    try {
      const stat = await lstat(expectedRoot);
      if (stat.isSymbolicLink()) throw new WorktreeError(`${expectedRoot} is a symlink; refusing to prune it`);
      // Resolve the root once, so deletion stays anchored there rather than resolving each entry's target.
      root = await realpath(expectedRoot);
      entries = await readdir(root);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') continue;
      throw error;
    }
    const registeredPaths = new Set(trees.map((tree) => resolve(tree.path)));
    const known = new Set(await Promise.all(trees.map((tree) => realpathOrSelf(tree.path))));
    for (const entry of entries) {
      const path = join(root, entry);
      let stat;
      try {
        stat = await lstat(path);
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === 'ENOENT') continue;
        throw error;
      }
      if (registeredPaths.has(path)) continue;
      if (!stat.isSymbolicLink() && known.has(await realpath(path))) continue;
      await rm(path, { recursive: !stat.isSymbolicLink(), force: true });
      removed.push(path);
    }
  }
  return removed;
}

async function repoTopLevel(repo: string): Promise<string> {
  return realpath(gitPath(await git(repo, ['rev-parse', '--show-toplevel'])));
}

// Git terminates each path with one newline; trimming would corrupt valid trailing whitespace.
function gitPath(output: string): string {
  return output.endsWith('\n') ? output.slice(0, -1) : output;
}

async function repoCommonDir(repo: string): Promise<string> {
  return realpath(gitPath(await git(repo, ['rev-parse', '--path-format=absolute', '--git-common-dir'])));
}

function rootForIdentity(label: string, identity: string, env: NodeJS.ProcessEnv = process.env): string {
  const dataHome = env.XDG_DATA_HOME || join(homedir(), '.local', 'share');
  const id = createHash('sha256').update(identity).digest('hex').slice(0, 8);
  return resolve(dataHome, 'llm-bridge', 'worktrees', `${sanitize(basename(label))}-${id}`);
}

function isWithin(root: string, path: string): boolean {
  const child = relative(root, path);
  return child !== '' && child !== '..' && !child.startsWith('../') && !isAbsolute(child);
}

function parseWorktrees(output: string): WorktreeInfo[] {
  const trees: WorktreeInfo[] = [];
  let fields = new Map<string, string>();
  for (const record of output.split('\0')) {
    if (record === '') {
      const path = fields.get('worktree');
      if (path)
        trees.push({
          path,
          branch: fields.get('branch')?.replace(/^refs\/heads\//, ''),
          head: fields.get('HEAD') ?? '',
          managed: false,
        });
      fields = new Map();
    } else {
      const space = record.indexOf(' ');
      fields.set(space === -1 ? record : record.slice(0, space), space === -1 ? '' : record.slice(space + 1));
    }
  }
  return trees;
}

// Keep the former checkout-path hashes addressable, without moving any registered worktree.
// Only roots reproducible from currently registered checkout paths have provable legacy ownership.
async function managedRoots(repo: string, trees: WorktreeInfo[]): Promise<string[]> {
  const common = await repoCommonDir(repo);
  const candidates = new Set([rootForIdentity(dirname(common), common)]);
  for (const tree of trees) {
    for (const path of new Set([tree.path, await realpathOrSelf(tree.path)])) {
      candidates.add(rootForIdentity(path, path));
      // The old implementation trimmed Git output before hashing it.
      candidates.add(rootForIdentity(path.trim(), path.trim()));
    }
  }
  const roots: string[] = [];
  for (const candidate of candidates) {
    let entries: string[];
    try {
      const stat = await lstat(candidate);
      if (stat.isSymbolicLink()) throw new WorktreeError(`${candidate} is a symlink; refusing to prune or manage it`);
      entries = await readdir(candidate);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
        roots.push(candidate);
        continue;
      }
      throw error;
    }
    for (const entry of entries) {
      const path = join(candidate, entry);
      if (!(await lstat(path)).isDirectory()) continue;
      // A .git marker makes an entry a checkout candidate. Stale ordinary directories are still prunable.
      try {
        await lstat(join(path, '.git'));
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === 'ENOENT') continue;
        throw error;
      }
      let owner: string;
      try {
        owner = await repoCommonDir(path);
      } catch {
        throw new WorktreeError(`${candidate} has ambiguous ownership at ${path}; refusing managed operations`);
      }
      if (owner !== common)
        throw new WorktreeError(`${candidate} has ambiguous ownership at ${path}; refusing managed operations`);
    }
    roots.push(await realpath(candidate));
  }
  return roots;
}

async function branchExists(repo: string, branch: string): Promise<boolean> {
  try {
    await git(repo, ['show-ref', '--verify', '--quiet', `refs/heads/${branch}`]);
    return true;
  } catch (error) {
    // show-ref --quiet uses 1 for a missing ref; spawn/repository failures are operational errors.
    if (error instanceof WorktreeError && (error.cause as { code?: unknown } | undefined)?.code === 1) return false;
    throw error;
  }
}

function generatedBranch(name?: string): string {
  const stamp = new Date().toISOString().replace(/[-:]/g, '').replace('T', '-').slice(0, 15);
  const suffix = randomBytes(3).toString('hex');
  return name ? `llmb/${sanitize(name)}/${stamp}-${suffix}` : `llmb/${stamp}-${suffix}`;
}

function sanitize(text: string): string {
  return (
    text
      .toLowerCase()
      .replace(/[^a-z0-9._-]+/g, '-')
      .replace(/^-+|-+$/g, '') || 'x'
  );
}

async function realpathOrSelf(path: string): Promise<string> {
  try {
    return await realpath(path);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return path;
    throw error;
  }
}

async function findAsync<T>(items: T[], predicate: (item: T) => Promise<boolean>): Promise<T | undefined> {
  for (const item of items) if (await predicate(item)) return item;
  return undefined;
}

function git(cwd: string, args: string[]): Promise<string> {
  // buildChildEnv drops GIT_DIR & co, which would otherwise redirect these commands to whatever repo a hook runs in;
  // LC_ALL=C keeps git's messages stable for callers that match on them.
  const env = { ...buildChildEnv(process.env, { allowApiKeys: true }), LC_ALL: 'C' };
  return new Promise((resolve, reject) => {
    execFile(
      'git',
      args,
      { cwd, env, timeout: GIT_TIMEOUT_MS, maxBuffer: 16 * 1024 * 1024 },
      (error, stdout, stderr) => {
        if (error)
          reject(
            new WorktreeError(`git ${args.join(' ')} failed: ${stderr.trim() || error.message}`, { cause: error }),
          );
        else resolve(stdout);
      },
    );
  });
}
