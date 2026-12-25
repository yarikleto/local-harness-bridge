import { createClient } from './client.ts';
import type { PoolOptions } from './pool.ts';
import type { RunSpec } from './types.ts';

export {
  createClient,
  CoreError,
  type Client,
  type ClientOptions,
  type AgentRun,
  type CorePoolOptions,
} from './client.ts';
export type { Pool, PoolOptions } from './pool.ts';
export { buildChildEnv, type ChildEnvOptions } from './env.ts';
export {
  ConfigError,
  WorktreeError,
  DockerCleanupError,
  configPaths,
  type ContainerRemovalFailure,
  type HarnessReport,
  type BridgeConfig,
  type Profile,
  type LoadConfigOptions,
  type WorktreeInfo,
  type CreateWorktreeOptions,
  type RemoveWorktreeOptions,
} from './controls.ts';
export {
  HARNESSES,
  PERMISSIONS,
  EFFORTS,
  ERROR_KINDS,
  isSuccessfulResult,
  type Harness,
  type Permission,
  type Effort,
  type RunSpec,
  type DockerSandbox,
  type AuthSource,
  type Usage,
  type RateLimitInfo,
  type ErrorKind,
  type RunError,
  type AgentEvent,
  type CleanupIssue,
  type NewRepositories,
  type CommitReport,
  type ImportedCommits,
  type HeldCommits,
  type RunResult,
  type SuccessfulRunResult,
  type FailedRunResult,
} from './types.ts';

// Resolve the executable when first used, allowing applications to set HBRIDGE_BIN after import.
let defaultClient: ReturnType<typeof createClient> | undefined;
const client = () => (defaultClient ??= createClient());
export const run = (spec: RunSpec) => client().run(spec);
export const runToCompletion = (spec: RunSpec) => client().runToCompletion(spec);
export const createPool = (options: PoolOptions) => client().createPool(options);
export const doctor = (...args: Parameters<ReturnType<typeof createClient>['doctor']>) => client().doctor(...args);
export const doctorDocker = (...args: Parameters<ReturnType<typeof createClient>['doctorDocker']>) =>
  client().doctorDocker(...args);
export const loadConfig = (...args: Parameters<ReturnType<typeof createClient>['loadConfig']>) =>
  client().loadConfig(...args);
export const loadSchema = (...args: Parameters<ReturnType<typeof createClient>['loadSchema']>) =>
  client().loadSchema(...args);
export const resolveSpec = (...args: Parameters<ReturnType<typeof createClient>['resolveSpec']>) =>
  client().resolveSpec(...args);
export const createWorktree = (...args: Parameters<ReturnType<typeof createClient>['createWorktree']>) =>
  client().createWorktree(...args);
export const listWorktrees = (...args: Parameters<ReturnType<typeof createClient>['listWorktrees']>) =>
  client().listWorktrees(...args);
export const removeWorktree = (...args: Parameters<ReturnType<typeof createClient>['removeWorktree']>) =>
  client().removeWorktree(...args);
export const pruneWorktrees = (...args: Parameters<ReturnType<typeof createClient>['pruneWorktrees']>) =>
  client().pruneWorktrees(...args);
export const collectOrphanContainers = () => client().collectOrphanContainers();
