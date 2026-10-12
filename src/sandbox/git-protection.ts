import { execFileSync } from 'node:child_process';
import { existsSync, lstatSync, mkdirSync, realpathSync, readdirSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve, sep } from 'node:path';
import type { DockerLaunchInput } from './docker.ts';

/** Discovered and prepared host paths; consumed without filesystem effects by the planner. */
export interface GitMounts {
  metadata: string[];
  protective: string[];
}
const within = (path: string, parent: string) =>
  path === parent || path.startsWith(parent.endsWith(sep) ? parent : parent + sep);

function git(cwd: string, args: string[]): string {
  return execFileSync('git', ['-C', cwd, ...args], {
    encoding: 'utf8',
    timeout: 10_000,
    stdio: ['ignore', 'pipe', 'pipe'],
  }).replace(/\n$/, '');
}
function rejectSymlink(path: string): void {
  let existing = path;
  while (!existsSync(existing)) {
    if (lstatExists(existing)) throw new Error(`unsupported Git protection symlink: ${existing}`);
    existing = dirname(existing);
  }
  if (realpathSync(existing) !== existing) throw new Error(`unsupported Git protection symlink: ${path}`);
}
function lstatExists(path: string): boolean {
  try {
    lstatSync(path);
    return true;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return false;
    throw error;
  }
}

/** Effects happen here, before Docker argv planning. Only top-level supplied repositories are discovered. */
export function prepareDockerLaunchInput(input: DockerLaunchInput): DockerLaunchInput {
  const metadata: string[] = [];
  const protective: string[] = [];
  const workspaces = [input.cwd, ...input.addDirs]
    .filter((path): path is string => path !== undefined)
    .map((path) => resolve(path));
  const writable = [
    input.tmpDir,
    ...(input.permission === 'read-only' ? [] : workspaces),
    ...(input.sandbox.mounts ?? []),
  ].map((path) => resolve(path));
  for (const workspace of workspaces) {
    // An ordinary directory is allowed; a broken repository marker is an actionable failure.
    let root: string;
    try {
      root = git(workspace, ['rev-parse', '--show-toplevel']);
    } catch (error) {
      const stderr = (error as { stderr?: string }).stderr ?? '';
      if (!existsSync(workspace) || (!existsSync(join(workspace, '.git')) && /not a git repository/.test(stderr)))
        continue;
      throw new Error(`cannot discover Git protection for ${workspace}: ${(error as Error).message}`);
    }
    root = resolve(root);
    const common = resolve(workspace, git(workspace, ['rev-parse', '--git-common-dir']));
    const privateDir = resolve(workspace, git(workspace, ['rev-parse', '--absolute-git-dir']));
    for (const path of [workspace, root, common, privateDir, join(root, '.git')]) rejectSymlink(path);
    // Linked worktrees require the shared metadata to run Git; no configured hooks/includes grant extra exposure.
    if (!within(common, workspace)) metadata.push(common);
    if (input.permission !== 'read-only') writable.push(common);
    const exposed = (path: string) => writable.some((parent) => within(path, parent));
    const effectiveConfig = git(workspace, ['config', '--list']);
    if (/^include(?:if\..*)?\.path=/m.test(effectiveConfig))
      throw new Error(`unsupported Git config includes in ${root}`);
    const configPaths = [join(common, 'config'), join(common, 'config.worktree'), join(privateDir, 'config.worktree')];
    const redirects: string[] = [];
    const worktreeMetadata = join(common, 'worktrees');
    if (existsSync(worktreeMetadata)) {
      rejectSymlink(worktreeMetadata);
      for (const entry of readdirSync(worktreeMetadata, { withFileTypes: true })) {
        const path = join(worktreeMetadata, entry.name);
        rejectSymlink(path);
        if (!entry.isDirectory()) throw new Error(`unsupported worktree metadata: ${path}`);
        configPaths.push(join(path, 'config.worktree'));
        redirects.push(join(path, 'commondir'), join(path, 'gitdir'));
      }
    }
    for (const line of git(workspace, ['config', '--show-origin', '--list']).split('\n')) {
      const origin = /^file:(.*?)\t/.exec(line)?.[1];
      if (origin && exposed(resolve(workspace, origin)) && !configPaths.includes(resolve(workspace, origin))) {
        throw new Error(`unsupported exposed Git configuration: ${origin}`);
      }
    }
    const hooks = resolve(workspace, git(workspace, ['rev-parse', '--git-path', 'hooks']));
    // core.hooksPath is relative to the repository root at hook execution, even for a subdirectory cwd.
    const configured = git(workspace, ['config', '-z', '--list'])
      .split('\0')
      .filter((line) => line.startsWith('core.hookspath\n'))
      .at(-1)
      ?.slice('core.hookspath\n'.length);
    const effectiveHooks = configured === undefined ? hooks : resolve(root, configured);
    const marker = join(root, '.git');
    const targets = [
      ...new Set(configPaths),
      ...redirects,
      effectiveHooks,
      ...(lstatSync(marker).isFile() ? [marker] : []),
    ];
    for (const path of targets) {
      if (!exposed(path)) continue;
      rejectSymlink(path);
      if (path === effectiveHooks) {
        mkdirSync(path, { recursive: true });
        for (const entry of readdirSync(path, { recursive: true, withFileTypes: true })) {
          if (entry.isSymbolicLink())
            throw new Error(`unsupported Git hooks symlink: ${join(entry.parentPath, entry.name)}`);
        }
      } else if (!existsSync(path)) writeFileSync(path, '', { flag: 'wx' });
      protective.push(path);
    }
  }
  if (protective.length) for (const path of input.sandbox.mounts ?? []) rejectSymlink(resolve(path));
  return { ...input, gitMounts: { metadata: [...new Set(metadata)], protective: [...new Set(protective)] } };
}
