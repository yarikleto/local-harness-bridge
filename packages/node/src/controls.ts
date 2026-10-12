import { homedir } from 'node:os';
import { join, resolve } from 'node:path';
import { HARNESSES, type CleanupIssue, type DockerSandbox, type Harness, type RunSpec } from './types.ts';

export interface HarnessReport {
  harness: Harness;
  bin: string;
  installed: boolean;
  version?: string;
  loggedIn?: boolean;
  authDetail?: string;
  missingFlags: string[];
  unverifiedCapabilities?: string[];
  problems: string[];
}

export type Profile = Partial<Omit<RunSpec, 'prompt' | 'signal' | 'schema'>> & {
  description?: string;
  schema?: Record<string, unknown> | string;
};
export interface BridgeConfig {
  defaults: Profile;
  profiles: Record<string, Profile>;
}
export interface LoadConfigOptions {
  required?: string[];
}
export interface WorktreeInfo {
  path: string;
  branch?: string;
  head: string;
  managed: boolean;
}
export interface CreateWorktreeOptions {
  branch?: string;
  base?: string;
  name?: string;
}
export interface RemoveWorktreeOptions {
  deleteBranch?: boolean;
  force?: boolean;
}
export interface ContainerRemovalFailure {
  status: 'failed';
  name: string;
  message: string;
}

export class ConfigError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'ConfigError';
  }
}
export class WorktreeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'WorktreeError';
  }
}
export class DockerCleanupError extends Error {
  readonly removed: string[];
  readonly alreadyAbsent: string[];
  readonly failures: ContainerRemovalFailure[];
  constructor(removed: string[], alreadyAbsent: string[], failures: ContainerRemovalFailure[], message?: string) {
    super(
      message ??
        `could not remove Docker containers: ${failures.map((failure) => `${failure.name}: ${failure.message}`).join('; ')}`,
    );
    this.name = 'DockerCleanupError';
    this.removed = removed;
    this.alreadyAbsent = alreadyAbsent;
    this.failures = failures;
  }
}

/** Synchronous path selection only; reading and validating configuration belongs to the native core. */
export function configPaths(cwd: string, env: NodeJS.ProcessEnv, explicit?: string): string[] {
  const paths = [join(env.XDG_CONFIG_HOME || join(homedir(), '.config'), 'llm-bridge', 'config.json')];
  const chosen = explicit ?? env.LLMB_CONFIG;
  if (chosen) paths.push(resolve(cwd, chosen));
  return paths;
}

export interface Controls {
  doctor(harnesses?: readonly Harness[], sandbox?: DockerSandbox | false): Promise<HarnessReport[]>;
  doctorDocker(sandbox: DockerSandbox, harnesses?: readonly Harness[]): Promise<HarnessReport[]>;
  loadConfig(paths: string[], options?: LoadConfigOptions): Promise<{ config: BridgeConfig; sources: string[] }>;
  loadSchema(source: string): Promise<Record<string, unknown>>;
  resolveSpec(
    config: BridgeConfig,
    profileName: string | undefined,
    overrides: Partial<RunSpec> & { prompt: string },
  ): Promise<RunSpec>;
  createWorktree(repo: string, options?: CreateWorktreeOptions): Promise<WorktreeInfo>;
  listWorktrees(repo: string): Promise<WorktreeInfo[]>;
  removeWorktree(repo: string, path: string, options?: RemoveWorktreeOptions): Promise<void>;
  pruneWorktrees(repo: string): Promise<string[]>;
  collectOrphanContainers(): Promise<string[]>;
}

type Requester = { request<T>(method: string, params?: Record<string, unknown>): Promise<T> };
const messageOf = (error: unknown) => (error instanceof Error ? error.message : String(error));

function typedError<T>(operation: Promise<T>, ErrorType: typeof ConfigError | typeof WorktreeError): Promise<T> {
  return operation.catch((error: unknown) => {
    throw new ErrorType(messageOf(error));
  });
}

export function createControls(client: Requester): Controls {
  return {
    doctor: (harnesses = HARNESSES, sandbox = { kind: 'docker' }) => client.request('doctor', { harnesses, sandbox }),
    doctorDocker: (sandbox, harnesses = HARNESSES) => client.request('doctor', { harnesses, sandbox }),
    loadConfig: (paths, { required = [] } = {}) =>
      typedError(client.request('config.load', { paths, required }), ConfigError),
    loadSchema: (source) => typedError(client.request('config.schema', { source }), ConfigError),
    async resolveSpec(config, profileName, overrides) {
      const { signal, ...data } = overrides;
      if (signal !== undefined && !(signal instanceof AbortSignal))
        throw new ConfigError('signal must be an AbortSignal');
      const spec = await typedError(
        client.request<RunSpec>('config.resolve', { config, profile: profileName, overrides: data }),
        ConfigError,
      );
      return { ...spec, ...(signal && { signal }) };
    },
    createWorktree: (repo, options = {}) =>
      typedError(client.request('worktree.add', { repo, options }), WorktreeError),
    listWorktrees: (repo) => typedError(client.request('worktree.list', { repo }), WorktreeError),
    async removeWorktree(repo, path, options = {}) {
      await typedError(client.request('worktree.remove', { repo, path, options }), WorktreeError);
    },
    pruneWorktrees: (repo) => typedError(client.request('worktree.prune', { repo }), WorktreeError),
    async collectOrphanContainers() {
      try {
        return await client.request<string[]>('docker.gc');
      } catch (error) {
        // The current core includes confirmed partial outcomes in this diagnostic JSON.
        const message = messageOf(error);
        let removed: string[] = [];
        let failures: ContainerRemovalFailure[] = [];
        if (message.startsWith('Docker cleanup failed: ')) {
          try {
            const detail = JSON.parse(message.slice('Docker cleanup failed: '.length)) as {
              removed: string[];
              failures: CleanupIssue[];
            };
            removed = detail.removed;
            failures = detail.failures.map((issue) => ({ status: 'failed', name: issue.name, message: issue.message }));
          } catch {
            /* Keep the native diagnostic when partial outcomes are unavailable. */
          }
        }
        throw new DockerCleanupError(removed, [], failures, message);
      }
    },
  };
}
