export const HARNESSES = ['claude', 'codex'] as const;
export type Harness = (typeof HARNESSES)[number];

/**
 * Requested harness-neutral permission level, mapped by each adapter onto native flags.
 * - read-only: may read files, may not edit or run mutating commands
 * - edit:      may edit files inside the workspace
 * - full:      no provider approvals or provider sandbox restrictions
 * In Docker, mounts enforce the level, so `edit` and `full` are the same there. Explicit host runs use provider
 * controls, not an independent OS boundary: Claude host read-only can still execute Bash allowed by user settings.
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
  /** Workspace; defaults to `process.cwd()` at submission. In Docker it also selects the default `home`. */
  cwd?: string;
  /** Extra directories the agent may access besides `cwd`. */
  addDirs?: string[];
  /**
   * Image files attached to the prompt: at most 10 `png`/`jpg`/`jpeg`/`webp` files of at most 20 MiB each,
   * relative paths resolved against `process.cwd()` at submission. Codex attaches them natively; Claude is
   * told their paths and opens them with its Read tool. Docker mounts each read-only.
   */
  images?: string[];
  /** Defaults to `read-only`. */
  permission?: Permission;
  /** Appended to the harness's own system prompt. */
  systemPrompt?: string;
  /** Session id returned by an earlier run's `RunResult.sessionId`. In Docker, only the same `home` can resume it. */
  resume?: string;
  /** JSON Schema made of plain JSON data; snapshotted at submission. The parsed value lands in `RunResult.structured`. */
  schema?: Record<string, unknown>;
  /** Do not write the session to disk; the run cannot be resumed. */
  ephemeral?: boolean;
  /**
   * Milliseconds until the core stops the run, counted from when it starts executing. Defaults to 60 minutes, in
   * Docker and on the host. `0` means no deadline.
   */
  timeoutMs?: number;
  /**
   * Maximum unread event JSON UTF-8 bytes; defaults to 8 MiB. Positive safe integer. Ignored by result-only execution.
   * A consumer that falls behind cancels the run. If nobody iterates, only replay is lost and the run continues.
   */
  eventBufferBytes?: number;
  /** Maximum protocol record UTF-8 bytes (excluding delimiters), default 4 MiB. Oversize fails as agent error. */
  maxRecordBytes?: number;
  /** Provider environment. Host runs merge it over the caller's variables, minus credentials; containers get only this. */
  env?: Record<string, string>;
  /** Pass provider API keys through to the child. Off by default so runs bill the subscription. */
  allowApiKeys?: boolean;
  /**
   * Check the login before the run, and stop the run if the harness reveals that it is billing an API key.
   * Defaults to `!allowApiKeys`.
   */
  requireSubscription?: boolean;
  /**
   * Trusted arguments for the harness's command line. Never forward untrusted input. Claude rejects `--settings`,
   * `--setting-sources`, and `--bare` while a subscription is required.
   */
  extraArgs?: string[];
  /** Local binary path or name when sandbox is false; defaults to `$LLMB_<HARNESS>_BIN` or the harness name. */
  bin?: string;
  /** Docker by default. Supply options to customize the container, or false to explicitly run locally. */
  sandbox?: DockerSandbox | false;
  /**
   * Client or tenant this run belongs to, copied to the operator's audit log and never sent to the provider.
   * 1 to 64 letters, digits, `.`, `_`, and `-`, starting with a letter or digit.
   */
  label?: string;
  /** Retained live at submission; aborting this signal cancels the owned job. */
  signal?: AbortSignal;
}

export interface DockerSandbox {
  kind: 'docker';
  /** Local image with the provider CLIs; never pulled. Defaults to `llmb-agent`, built by `hbridge docker build`. */
  image?: string;
  /**
   * Name of the persistent volume with provider logins and session files. Runs sharing a home share logins and can
   * resume each other's sessions. Defaults to a home of the project that contains `cwd`: one per Git repository,
   * including its worktrees, or one per directory outside Git. `default` is the home that every project shared in
   * earlier versions. Set it explicitly for temporary workspaces, which would otherwise each need a login, and use one
   * per client in a service.
   */
  home?: string;
  /**
   * `docker run --network` value. Omitted, the agent reaches the public internet but not the host, private
   * networks, or cloud metadata. Any explicit value, such as `bridge`, is used without those restrictions.
   */
  network?: string;
  /**
   * IP addresses or CIDR ranges to block besides the defaults, which already include the addresses of the machine
   * running the core. List what it cannot discover, such as a public address mapped by NAT or a remote Docker host.
   * Port 53 of the configured DNS servers stays reachable. Rejected with an explicit `network`.
   */
  blockedNetworks?: string[];
  /** CPU time limit in CPUs; may be fractional or exceed the machine's CPU count. Defaults to 2. `0` means no limit. */
  cpus?: number;
  /** Memory limit as a Docker size such as `512m`, with no swap beyond it. Defaults to `4g`. `'0'` means no limit. */
  memory?: string;
  /**
   * Let the agent commit in the repositories of `cwd` and `addDirs`. It works on a private Git directory, and the core
   * checks and imports the new commits after the run: it fast-forwards the checked-out branch, creates new branches,
   * and holds everything else back. `RunResult.commits` lists the outcome. `.git` itself stays read-only either way.
   * No effect with `read-only` permission. Off by default.
   */
  allowCommits?: boolean;
  /** Extra host paths mounted read-write at the same path, whatever the `permission`. */
  mounts?: string[];
  /** Trusted arguments for `docker create`, inserted before the image name. Never forward untrusted input. */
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
  /**
   * `audit` means that the finished run could not be written to the operator's audit log. `commits` means that the
   * agent's commits were not completely imported; `name` is the directory that keeps them.
   * Handle other values too, because later cores may add some.
   */
  resource: 'container' | 'scratch' | 'audit' | 'commits';
  name: string;
  message: string;
}

/** Repositories to review: using Git in one of them, or staging it, runs commands from its configuration. */
export interface NewRepositories {
  /** Host directories that gained a `.git` entry during the run, or whose `.git` file named a Git directory that did
   * not exist before; at most 100. */
  paths: string[];
  /** False when the list was cut or not every directory could be checked. Then more repositories may be new, and those
   * that existed in an unchecked directory were not protected from the agent, so review them too. */
  complete: boolean;
}

/** A branch that now has the agent's commits. */
export interface ImportedCommits {
  /** Top directory of the checkout. */
  repository: string;
  /** Full name, such as `refs/heads/main`. The agent chooses the names of new branches. */
  ref: string;
  commit: string;
  newCommits: number;
  /** Where the branch was before. Absent when the import created it. */
  previous?: string;
}

/** A ref that was not applied. Its commits stay reachable in the repository. */
export interface HeldCommits {
  /** Top directory of the checkout. */
  repository: string;
  /** Full name that the agent used, `HEAD` for commits that are on no branch, or `stash@{<n>}` for an entry of its
   * stash. */
  ref: string;
  commit: string;
  /** Ref below `refs/hbridge/` that keeps the commits. */
  keptAs: string;
  /** Text for people. */
  reason: string;
}

/** What became of the commits of a run with `allowCommits`. Their content is unreviewed. */
export interface CommitReport {
  imported: ImportedCommits[];
  held: HeldCommits[];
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
  /** Git repositories that appeared during a Docker run in directories that the agent could write. Information only:
   * it does not affect `ok`. Absent when nothing new was found and every directory was checked. */
  newRepositories?: NewRepositories;
  /** Present when a run with `allowCommits` left something to import, also if it failed or timed out. Held commits do
   * not affect `ok`. */
  commits?: CommitReport;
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
