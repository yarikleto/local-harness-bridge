import {
  run,
  runToCompletion,
  createPool,
  ConfigError,
  configPaths,
  loadConfig,
  loadSchema,
  resolveSpec,
  doctor,
  doctorDocker,
  collectOrphanContainers,
  createWorktree,
  listWorktrees,
  pruneWorktrees,
  removeWorktree,
  WorktreeError,
  buildChildEnv,
  HARNESSES,
  PERMISSIONS,
  EFFORTS,
  ERROR_KINDS,
  type AgentRun,
  type Pool,
  type PoolOptions,
  type BridgeConfig,
  type LoadConfigOptions,
  type Profile,
  type HarnessReport,
  type CreateWorktreeOptions,
  type WorktreeInfo,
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
  type RunResult,
  type ParsedOutcome,
  type StreamParser,
  type Invocation,
  type ResolvedSpec,
  type Adapter,
  isSuccessfulResult,
  type SuccessfulRunResult,
  type FailedRunResult,
  type CleanupIssue,
} from 'harness-bridge';

const spec: RunSpec = { harness: 'claude', prompt: 'hello', permission: 'read-only' };
const agent: AgentRun = run(spec);
const result: Promise<RunResult> = agent.result;
const completion: Promise<RunResult> = runToCompletion(spec);
const options: PoolOptions = { concurrency: 1, perHarness: { claude: 1 } };
const pool: Pool = createPool(options);
const config: BridgeConfig = { defaults: {}, profiles: {} };
const profile: Profile = { harness: 'codex', sandbox: false };
const localSpec: RunSpec = { ...spec, sandbox: false };
const dockerSpec: RunSpec = { ...spec, sandbox: { kind: 'docker', home: 'reviewer' } };
void [localSpec, dockerSpec];
const resolved: Promise<RunSpec> = resolveSpec(config, undefined, spec);

// Compile-only coverage of every existing root declaration, including implementation contracts.
type ExistingDeclarations = [
  LoadConfigOptions,
  HarnessReport,
  CreateWorktreeOptions,
  WorktreeInfo,
  Harness,
  Permission,
  Effort,
  DockerSandbox,
  AuthSource,
  Usage,
  RateLimitInfo,
  ErrorKind,
  RunError,
  ParsedOutcome,
  StreamParser,
  Invocation,
  ResolvedSpec,
  Adapter,
  SuccessfulRunResult,
  FailedRunResult,
  CleanupIssue,
];
function consume(event: AgentEvent): string {
  switch (event.type) {
    case 'start':
      return event.harness;
    case 'text':
    case 'reasoning':
      return event.text;
    case 'tool_call':
      return event.name;
    case 'tool_result':
      return event.output;
    case 'usage':
      return String(event.usage.inputTokens);
    case 'rate_limit':
      return event.info.status;
    case 'error':
      return event.error.kind;
    case 'unknown':
      return JSON.stringify(event.raw);
    case 'done':
      return event.result.ok ? event.result.text : (event.result.error?.kind ?? 'failure');
  }
}
void [
  result,
  completion,
  pool,
  profile,
  resolved,
  consume,
  ConfigError,
  configPaths,
  loadConfig,
  loadSchema,
  doctor,
  doctorDocker,
  collectOrphanContainers,
  createWorktree,
  listWorktrees,
  pruneWorktrees,
  removeWorktree,
  WorktreeError,
  buildChildEnv,
  HARNESSES,
  PERMISSIONS,
  EFFORTS,
  ERROR_KINDS,
];
export type { ExistingDeclarations };

// Existing boolean-backed object literals remain assignable.
function narrow(result: RunResult): string {
  if (isSuccessfulResult(result)) {
    const success: SuccessfulRunResult = result;
    const absentError: undefined = success.error;
    return success.text + String(absentError);
  }
  return result.error?.message ?? result.cleanupIssues?.[0]?.message ?? 'failure';
}
void narrow;

function discriminate(result: SuccessfulRunResult | FailedRunResult): string {
  if (result.ok) {
    const absentError: undefined = result.error;
    return result.text + String(absentError);
  }
  return result.error?.message ?? result.cleanupIssues?.[0]?.message ?? 'failure';
}
void discriminate;
