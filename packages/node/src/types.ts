export const HARNESSES = ['claude', 'codex'] as const;
export type Harness = (typeof HARNESSES)[number];

/**
 * Requested harness-neutral permission level, mapped by each adapter onto native flags.
 * - read-only: may read files, may not edit or run mutating commands
 * - edit:      may edit files inside the workspace
 * - full:      no provider approvals or provider sandbox restrictions
 * Docker still contains full-permission runs. Explicit host runs use provider controls, not an independent OS boundary. Claude host read-only
 * can still execute Bash allowed by user settings; Docker mounts enforce filesystem access.
 */
export const PERMISSIONS = ['read-only', 'edit', 'full'] as const;
export type Permission = (typeof PERMISSIONS)[number];

export const EFFORTS = ['minimal', 'low', 'medium', 'high', 'xhigh', 'max'] as const;
export type Effort = (typeof EFFORTS)[number];

export interface RunSpec {
  harness: Harness;
  prompt: string;
  model?: string;
  effort?: Effort;
  cwd?: string;
  /** Extra directories the agent may access besides `cwd`. */
  addDirs?: string[];
  /**
   * Image files attached to the prompt: at most 10 `png`/`jpg`/`jpeg`/`webp` files of at most 20 MiB each,
   * relative paths resolved against the core's working directory. Codex attaches them natively; Claude is
   * told their paths and opens them with its Read tool. Docker mounts each read-only.
   */
  images?: string[];
  /** Defaults to `read-only`. */
  permission?: Permission;
  /** Appended to the harness's own system prompt. */
  systemPrompt?: string;
  /** Session id returned by an earlier run's `RunResult.sessionId`. */
  resume?: string;
  /** JSON Schema made of plain JSON data; snapshotted at submission. The parsed value lands in `RunResult.structured`. */
  schema?: Record<string, unknown>;
  /** Do not write the session to disk; the run cannot be resumed. */
  ephemeral?: boolean;
  timeoutMs?: number;
  /** Maximum unread event JSON UTF-8 bytes; defaults to 8 MiB. Positive safe integer. Ignored by result-only execution. */
  eventBufferBytes?: number;
  /** Maximum protocol record UTF-8 bytes (excluding delimiters), default 4 MiB. Oversize fails as agent error. */
  maxRecordBytes?: number;
  /** Merged over the sanitized parent environment. */
  env?: Record<string, string>;
  /** Pass provider API keys through to the child. Off by default so runs bill the subscription. */
  allowApiKeys?: boolean;
  /**
   * Abort the run as soon as the harness reveals it is billing an API key instead of a subscription.
   * Defaults to `!allowApiKeys`.
   */
  requireSubscription?: boolean;
  /** Appended verbatim to the harness argv. */
  extraArgs?: string[];
  /** Local binary path or name when sandbox is false; defaults to `$LLMB_<HARNESS>_BIN` or the harness name. */
  bin?: string;
  /** Docker by default. Supply options to customize the container, or false to explicitly run locally. */
  sandbox?: DockerSandbox | false;
  /** Retained live at submission; aborting this signal cancels the owned job. */
  signal?: AbortSignal;
}

export interface DockerSandbox {
  kind: 'docker';
  /** Defaults to `llmb-agent`, built from docker/Dockerfile by `hbridge docker build`. */
  image?: string;
  /**
   * Name of the persistent volume holding the container user's home: logins, settings, session files.
   * Runs sharing a home share logins and can resume each other's sessions. Defaults to `default`.
   */
  home?: string;
  /** `docker run --network` value; the agent needs some network to reach its model API. */
  network?: string;
  cpus?: number;
  /** e.g. `4g`. */
  memory?: string;
  /** Extra host directories mounted read-write at the same path. */
  mounts?: string[];
  /** Extra `docker run` arguments, inserted before the image name. */
  dockerArgs?: string[];
}

/** How the harness is paying for this run, when it says so. */
export type AuthSource = 'subscription' | 'api-key';

/** Provider accounting as reported, not normalized per execution. Codex resumed totals
 * include earlier turns; Claude totals describe the run. Missing accounting is permitted. */
export interface Usage {
  inputTokens?: number;
  outputTokens?: number;
  cachedInputTokens?: number;
  reasoningTokens?: number;
  /** The harness's API-price estimate for the run. A subscription run is not billed this amount. */
  costUsd?: number;
}

/** Subscription quota state, when the harness reports it. */
export interface RateLimitInfo {
  status: string;
  /** Unix seconds. */
  resetsAt?: number;
  /** Window name → fraction used, e.g. `{ five_hour: 0.04 }`. */
  utilization?: Record<string, number>;
}

export const ERROR_KINDS = [
  'auth',
  /** The harness was about to bill an API key while a subscription was required. */
  'billing',
  'rate_limit',
  'timeout',
  'aborted',
  'spawn',
  'invalid_spec',
  'schema',
  /** Unread events exceeded the configured replay budget. */
  'event_overflow',
  'agent',
] as const;
export type ErrorKind = (typeof ERROR_KINDS)[number];

export interface RunError {
  kind: ErrorKind;
  message: string;
}

/**
 * Events parsed from harness output carry its original JSON line in `raw`, so format drift never loses data.
 * Provider error events can be recoverable; only `done.result` decides the final outcome.
 * Errors the bridge raises itself and `done` have no raw provider record.
 */
export type AgentEvent =
  | { type: 'start'; harness: Harness; sessionId?: string; model?: string; auth?: AuthSource; raw?: unknown }
  | { type: 'text'; text: string; raw?: unknown }
  | { type: 'reasoning'; text: string; raw?: unknown }
  | { type: 'tool_call'; id: string; name: string; input: unknown; raw?: unknown }
  | { type: 'tool_result'; id: string; output: string; isError: boolean; raw?: unknown }
  | { type: 'usage'; usage: Usage; raw?: unknown }
  | { type: 'rate_limit'; info: RateLimitInfo; raw?: unknown }
  | { type: 'error'; error: RunError; raw?: unknown }
  | { type: 'unknown'; raw: unknown }
  | { type: 'done'; result: RunResult };

/** A required resource cleanup failed; execution errors remain in RunResult.error. */
export interface CleanupIssue {
  resource: 'container' | 'scratch';
  name: string;
  message: string;
}

export interface RunResult {
  harness: Harness;
  ok: boolean;
  /** Final assistant message. */
  text: string;
  sessionId?: string;
  structured?: unknown;
  usage?: Usage;
  error?: RunError;
  /** Present only when required cleanup failed. Such a result has ok: false; error can
   * remain absent when execution succeeded. Publication follows bounded cleanup attempts. */
  cleanupIssues?: CleanupIssue[];
  exitCode: number | null;
  signal: string | null;
  durationMs: number;
  /** Tail of the child's stderr. */
  stderr: string;
}

/** Additive narrowing view; the existing assignable RunResult interface stays compatible. */
export type SuccessfulRunResult = RunResult & { ok: true; error?: never; cleanupIssues?: never };
/** Failure may be execution, cleanup, or both; inspect error and cleanupIssues independently. */
export type FailedRunResult = RunResult & { ok: false };

/** Narrows a successful bridge result without requiring consumers to change RunResult literals. */
export function isSuccessfulResult(result: RunResult): result is SuccessfulRunResult {
  return result.ok && result.error === undefined && result.cleanupIssues === undefined;
}
