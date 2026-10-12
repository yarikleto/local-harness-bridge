export { run, runToCompletion, type AgentRun } from './runner.ts';
export { createPool, type Pool, type PoolOptions } from './pool.ts';
export {
  ConfigError,
  configPaths,
  loadConfig,
  loadSchema,
  resolveSpec,
  type BridgeConfig,
  type LoadConfigOptions,
  type Profile,
} from './config.ts';
export { doctor, doctorDocker, type HarnessReport } from './doctor.ts';
export { collectOrphanContainers, DockerCleanupError } from './sandbox/docker.ts';
export {
  createWorktree,
  listWorktrees,
  pruneWorktrees,
  removeWorktree,
  WorktreeError,
  type CreateWorktreeOptions,
  type WorktreeInfo,
} from './worktree.ts';
export { buildChildEnv } from './env.ts';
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
  type RunResult,
  type SuccessfulRunResult,
  type FailedRunResult,
  // Retained implementation contracts for compatibility, not adapter registration hooks.
  type ParsedOutcome,
  type StreamParser,
  type Invocation,
  type ResolvedSpec,
  type Adapter,
} from './types.ts';
