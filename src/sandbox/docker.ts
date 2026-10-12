import { isDockerHomeName } from '../input-rules.ts';
import { execFile, execFileSync, type ChildProcess } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { API_KEY_VARS } from '../env.ts';
import type { DockerSandbox, Harness, Permission } from '../types.ts';
import { MountSet } from './mounts.ts';
import type { GitMounts } from './git-protection.ts';

export const DEFAULT_IMAGE = 'llmb-agent';
export const DEFAULT_HOME = 'default';
/** Home directory of the image's unprivileged user; the home volume is mounted here. */
export const CONTAINER_HOME = '/home/node';
const LABEL = 'llmb';

export interface DockerLaunchInput {
  gitMounts?: GitMounts;
  harness: Harness;
  harnessArgs: string[];
  permission: Permission;
  /** Host directory the agent works in; mounted at the same path. Without one the agent works in `tmpDir`. */
  cwd?: string;
  addDirs: string[];
  /** Per-run scratch dir (e.g. codex's output-schema file); mounted read-write at the same path. */
  tmpDir: string;
  /** Names of variables to forward into the container. Values are read from the docker CLI's own env. */
  forwardEnv: string[];
  /** Unset provider API keys inside the container, whatever the image or dockerArgs put there. */
  stripApiKeys: boolean;
  sandbox: DockerSandbox;
}

/**
 * Created first and started attached second, so the container exists before anything can try to kill it: removing a
 * `docker run` that is still being created finds nothing, and the container then lingers in the `created` state.
 */
export interface DockerLaunch {
  containerName: string;
  createArgs: string[];
  startArgs: string[];
}

/**
 * Host paths are mounted at identical paths inside the container, so adapter argv, codex's schema file and the
 * cwd recorded in session files need no translation, and a session resumes in any container sharing its home.
 */
export function planDockerLaunch(input: DockerLaunchInput): DockerLaunch {
  const { sandbox } = input;
  const containerName = newContainerName(input.harness);
  // read-only is enforced by the mount, not by trusting the agent: codex's own sandbox cannot start inside Docker.
  const workspaceMode = input.permission === 'read-only' ? 'ro' : 'rw';
  const workspaces = [input.cwd, ...input.addDirs].filter((dir): dir is string => dir !== undefined);

  const mounts = new MountSet();
  mounts.add(input.tmpDir, 'rw');
  for (const dir of workspaces) mounts.add(dir, workspaceMode);
  for (const dir of sandbox.mounts ?? []) mounts.add(dir, 'rw');
  for (const path of input.gitMounts?.metadata ?? []) mounts.add(path, workspaceMode);
  for (const path of input.gitMounts?.protective ?? []) mounts.addProtective(path);
  if (
    input.gitMounts?.protective.length &&
    sandbox.dockerArgs?.some((arg) =>
      /^(--(mount|volume|volumes-from|privileged|cap-add|device|security-opt)(=|$)|-v)/.test(arg),
    )
  ) {
    throw new Error('dockerArgs mount or privilege overrides are unsupported with Git protection');
  }

  const args = [
    'create',
    '--rm',
    // -i without -t: a TTY would turn the JSONL stream into CRLF-terminated, stderr-merged text.
    '-i',
    ...containerBaseArgs(containerName, input.harness, sandbox, input.forwardEnv),
    ...mounts.toFlags(),
    '-w',
    input.cwd ?? input.tmpDir,
  ];
  if (sandbox.cpus !== undefined) args.push('--cpus', String(sandbox.cpus));
  if (sandbox.memory) args.push('--memory', sandbox.memory);
  args.push(...(sandbox.dockerArgs ?? []), sandbox.image ?? DEFAULT_IMAGE);
  args.push(...containerCommand(input.harness, input.harnessArgs, input.stripApiKeys));
  return { containerName, createArgs: args, startArgs: ['start', '-ai', containerName] };
}

/** A one-off command in a throwaway container sharing the run's home volume, e.g. a login status check. */
export function planDockerCommand(input: {
  harness: Harness;
  harnessArgs: string[];
  sandbox: DockerSandbox;
  forwardEnv: string[];
  stripApiKeys: boolean;
}): DockerLaunch {
  const containerName = newContainerName(input.harness);
  const args = [
    'create',
    '--rm',
    '-i',
    ...containerBaseArgs(containerName, input.harness, input.sandbox, input.forwardEnv),
  ];
  args.push(...(input.sandbox.dockerArgs ?? []), input.sandbox.image ?? DEFAULT_IMAGE);
  args.push(...containerCommand(input.harness, input.harnessArgs, input.stripApiKeys));
  return { containerName, createArgs: args, startArgs: ['start', '-a', containerName] };
}

function newContainerName(harness: Harness): string {
  return `llmb-${harness}-${randomBytes(4).toString('hex')}`;
}

function containerBaseArgs(name: string, harness: Harness, sandbox: DockerSandbox, forwardEnv: string[]): string[] {
  const args = [
    // Without an init process the harness runs as PID 1 and ignores SIGTERM, so a stop waits for docker's timeout.
    '--init',
    // `hbridge docker build` makes the image locally; a missing one must fail, not be fetched from a registry.
    '--pull=never',
    '--name',
    name,
    '--label',
    `${LABEL}=1`,
    '--label',
    `${LABEL}.pid=${process.pid}`,
    '--label',
    `${LABEL}.harness=${harness}`,
    '--mount',
    `type=volume,source=${volumeName(sandbox.home ?? DEFAULT_HOME)},target=${CONTAINER_HOME}`,
  ];
  for (const name of forwardEnv) args.push('-e', name);
  if (sandbox.network) args.push('--network', sandbox.network);
  return args;
}

/** Provider keys can come from the image or from dockerArgs, out of reach of the host env sanitizing. */
function containerCommand(harness: Harness, harnessArgs: string[], stripApiKeys: boolean): string[] {
  const unset = stripApiKeys ? ['env', ...API_KEY_VARS.flatMap((name) => ['-u', name])] : [];
  return [...unset, harness, ...harnessArgs];
}

export { describeSandboxProblem } from '../input-rules.ts';

export function volumeName(home: string): string {
  if (!isDockerHomeName(home)) throw new Error(`invalid docker home name "${home}"`);
  return `llmb-home-${home}`;
}

const liveContainers = new Set<string>();
const failedContainers = new Set<string>();
const removals = new Map<string, Promise<ContainerRemoval>>();
let exitHookInstalled = false;
const CLEANUP_BUDGET_MS = 20_000;
const CLEANUP_ATTEMPTS = 3;

export type ContainerRemoval =
  | { name: string; status: 'removed' | 'already_absent' }
  | { name: string; status: 'failed'; message: string };

/** Registers a container to be force-removed if this process exits while it is still running. */
export function trackContainer(name: string): void {
  if (!exitHookInstalled) {
    exitHookInstalled = true;
    process.once('exit', () => removeContainersSync(liveContainers));
  }
  liveContainers.add(name);
}

/** A failed removal stays eligible for exit cleanup, even when an older consumer releases its tracking. */
export function untrackContainer(name: string): void {
  if (!failedContainers.has(name)) liveContainers.delete(name);
}

function rememberRemoval(outcome: ContainerRemoval): ContainerRemoval {
  if (outcome.status === 'failed') {
    trackContainer(outcome.name);
    failedContainers.add(outcome.name);
  } else {
    failedContainers.delete(outcome.name);
    liveContainers.delete(outcome.name);
  }
  return outcome;
}

/** A CLI can leave pipes inherited by a helper after its own exit. Bound callback settlement too. */
function boundCommandDrain(child: ChildProcess): void {
  let timer: NodeJS.Timeout | undefined;
  child.once('exit', () => {
    timer = setTimeout(() => {
      child.stdout?.destroy();
      child.stderr?.destroy();
    }, 1000);
    timer.unref();
  });
  child.once('close', () => clearTimeout(timer));
}

function cleanupCommand(args: string[], timeout: number): Promise<{ ok: boolean; stdout: string; message: string }> {
  return new Promise((resolve) => {
    try {
      const child = execFile(
        'docker',
        args,
        { timeout, killSignal: 'SIGKILL', maxBuffer: 1024 * 1024 },
        (error, stdout, stderr) => {
          resolve({ ok: !error, stdout, message: stderr.trim() || error?.message || '' });
        },
      );
      boundCommandDrain(child);
    } catch (error) {
      resolve({ ok: false, stdout: '', message: (error as Error).message });
    }
  });
}

/** Killing the docker CLI does not stop its container; only the daemon can.
 * Retries and absence probes share a total 20-second budget. Concurrent requests share one operation.
 */
export function removeContainer(name: string): Promise<ContainerRemoval> {
  const pending = removals.get(name);
  if (pending !== undefined) return pending;
  const operation = attemptRemoval(name)
    .then(rememberRemoval)
    .finally(() => removals.delete(name));
  removals.set(name, operation);
  return operation;
}

async function attemptRemoval(name: string): Promise<ContainerRemoval> {
  const deadline = performance.now() + CLEANUP_BUDGET_MS;
  let message = 'cleanup budget exhausted';
  for (let attempt = 0; attempt < CLEANUP_ATTEMPTS; attempt++) {
    let remaining = Math.floor(deadline - performance.now());
    if (remaining <= 0) break;
    const removed = await cleanupCommand(['rm', '-f', name], remaining);
    if (
      removed.ok &&
      removed.stdout
        .split('\n')
        .map((line) => line.trim())
        .includes(name)
    ) {
      return { name, status: 'removed' };
    }
    message = removed.message || 'Docker did not confirm removal';
    remaining = Math.floor(deadline - performance.now());
    if (remaining <= 0) break;
    // A successful daemon listing is authoritative; error text alone is not evidence of absence.
    const listing = await cleanupCommand(['ps', '-a', '--format', '{{.Names}}'], remaining);
    if (
      listing.ok &&
      !listing.stdout
        .split('\n')
        .map((line) => line.trim())
        .includes(name)
    ) {
      return { name, status: 'already_absent' };
    }
    if (!listing.ok) message += `; could not verify absence: ${listing.message}`;
  }
  return { name, status: 'failed', message };
}

/** For process exit, where only synchronous work runs. The whole batch shares a 20-second budget. */
export function removeContainersSync(names: Iterable<string>): void {
  let pending = [...names];
  const deadline = performance.now() + CLEANUP_BUDGET_MS;
  for (let attempt = 0; pending.length && attempt < CLEANUP_ATTEMPTS; attempt++) {
    const remaining = Math.floor(deadline - performance.now());
    if (remaining <= 0) return;
    try {
      const output = execFileSync('docker', ['rm', '-f', ...pending], {
        encoding: 'utf8',
        stdio: 'pipe',
        timeout: remaining,
        killSignal: 'SIGKILL',
      });
      const confirmed = output.trim().split('\n');
      pending = pending.filter((name) => {
        if (!confirmed.includes(name)) return true;
        rememberRemoval({ name, status: 'removed' });
        return false;
      });
    } catch {
      // A batch may partially succeed; its remaining names need an authoritative absence probe.
    }
    if (!pending.length) return;
    const probeBudget = Math.floor(deadline - performance.now());
    if (probeBudget <= 0) return;
    try {
      const listed = execFileSync('docker', ['ps', '-a', '--format', '{{.Names}}'], {
        encoding: 'utf8',
        timeout: probeBudget,
        killSignal: 'SIGKILL',
      })
        .trim()
        .split('\n');
      pending = pending.filter((name) => {
        if (listed.includes(name)) return true;
        rememberRemoval({ name, status: 'already_absent' });
        return false;
      });
    } catch {
      // Daemon errors do not establish absence. Keep every pending name for the next attempt.
    }
  }
}

/** Partial GC results: removed names are confirmed rm successes; alreadyAbsent names vanished before removal. */
export class DockerCleanupError extends Error {
  readonly removed: string[];
  readonly alreadyAbsent: string[];
  readonly failures: Extract<ContainerRemoval, { status: 'failed' }>[];

  constructor(removed: string[], alreadyAbsent: string[], failures: Extract<ContainerRemoval, { status: 'failed' }>[]) {
    super(
      `could not remove Docker containers: ${failures.map((failure) => `${failure.name}: ${failure.message}`).join('; ')}`,
    );
    this.name = 'DockerCleanupError';
    this.removed = removed;
    this.alreadyAbsent = alreadyAbsent;
    this.failures = failures;
  }
}

/** Removes orphan containers; rejects with DockerCleanupError containing confirmed partial results on failure. */
export async function collectOrphanContainers(): Promise<string[]> {
  const listing = await dockerOutput([
    'ps',
    '-a',
    '--filter',
    `label=${LABEL}=1`,
    '--format',
    `{{.Names}}\t{{.Label "${LABEL}.pid"}}`,
  ]);
  const orphans = listing
    .split('\n')
    .filter(Boolean)
    .map((line) => line.split('\t') as [string, string])
    .filter(([, pid]) => !isAlive(Number(pid)))
    .map(([name]) => name);
  const outcomes = await Promise.all(orphans.map(removeContainer));
  const removed = outcomes.filter((outcome) => outcome.status === 'removed').map((outcome) => outcome.name);
  const alreadyAbsent = outcomes
    .filter((outcome) => outcome.status === 'already_absent')
    .map((outcome) => outcome.name);
  const failures = outcomes.filter(
    (outcome): outcome is Extract<ContainerRemoval, { status: 'failed' }> => outcome.status === 'failed',
  );
  if (failures.length) throw new DockerCleanupError(removed, alreadyAbsent, failures);
  return removed;
}

function isAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === 'EPERM';
  }
}

export function dockerOutput(
  args: string[],
  { env, signal, timeoutMs = 60_000 }: { env?: Record<string, string>; signal?: AbortSignal; timeoutMs?: number } = {},
): Promise<string> {
  return new Promise((done, fail) => {
    const child = execFile(
      'docker',
      args,
      { env, signal, timeout: timeoutMs, killSignal: 'SIGKILL', maxBuffer: 16 * 1024 * 1024 },
      (error, stdout, stderr) => {
        if (error) fail(new Error(`docker ${args[0]} failed: ${stderr.trim() || error.message}`));
        else done(stdout);
      },
    );
    boundCommandDrain(child);
  });
}
