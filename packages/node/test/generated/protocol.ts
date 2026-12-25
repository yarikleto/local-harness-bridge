// biome-ignore-all format: generated
// Written by scripts/generate-protocol.mjs from docs/protocol/v1.schema.json. Do not edit.

export type Harness = "claude" | "codex";

export type Permission = "read-only" | "edit" | "full";

export type Effort = "minimal" | "low" | "medium" | "high" | "xhigh" | "max";

export type Argument = string;

export interface RunSpec {
  harness: Harness;
  prompt: string;
  model?: Argument;
  effort?: Effort;
  cwd?: Argument;
  addDirs?: Argument[];
  images?: string[];
  permission?: Permission;
  systemPrompt?: Argument;
  resume?: string;
  schema?: Record<string, unknown>;
  ephemeral?: boolean;
  timeoutMs?: number;
  eventBufferBytes?: number;
  maxRecordBytes?: number;
  env?: Record<string, Argument>;
  allowApiKeys?: boolean;
  requireSubscription?: boolean;
  extraArgs?: Argument[];
  bin?: Argument;
  sandbox?: Sandbox;
  label?: string;
}

export type Sandbox = false | DockerSandbox;

export interface DockerSandbox {
  kind: "docker";
  image?: Argument;
  home?: string;
  network?: Argument;
  blockedNetworks?: string[];
  cpus?: number;
  memory?: Argument;
  allowCommits?: boolean;
  mounts?: Argument[];
  dockerArgs?: Argument[];
}

export type ErrorKind = "auth" | "billing" | "rate_limit" | "timeout" | "aborted" | "spawn" | "invalid_spec" | "schema" | "event_overflow" | "agent";

export interface RunError {
  kind: ErrorKind;
  message: string;
}

export interface Usage {
  inputTokens?: number;
  outputTokens?: number;
  cachedInputTokens?: number;
  reasoningTokens?: number;
  costUsd?: number;
}

export interface RateLimitInfo {
  status: string;
  resetsAt?: number;
  utilization?: Record<string, number>;
}

export interface CleanupIssue {
  resource: "container" | "scratch" | "audit" | "commits";
  name: string;
  message: string;
}

export interface NewRepositories {
  paths: string[];
  complete: boolean;
}

export interface ImportedCommits {
  repository: string;
  ref: string;
  commit: string;
  newCommits: number;
  previous?: string;
}

export interface HeldCommits {
  repository: string;
  ref: string;
  commit: string;
  keptAs: string;
  reason: string;
}

export interface CommitReport {
  imported: ImportedCommits[];
  held: HeldCommits[];
}

export interface RunResult {
  harness: unknown;
  ok: boolean;
  text: string;
  sessionId?: string;
  structured?: unknown;
  usage?: Usage;
  error?: RunError;
  cleanupIssues?: CleanupIssue[];
  newRepositories?: NewRepositories;
  commits?: CommitReport;
  exitCode: number | null;
  signal: string | null;
  durationMs: number;
  stderr: string;
}

export type Event = StartEvent | TextEvent | ReasoningEvent | ToolCallEvent | ToolResultEvent | UsageEvent | RateLimitEvent | ErrorEvent | UnknownEvent | DoneEvent;

export interface StartEvent {
  type: "start";
  harness: Harness;
  sessionId?: string;
  model?: string;
  auth?: "subscription" | "api-key";
  raw?: unknown;
}

export interface TextEvent {
  type: "text";
  text: string;
  raw?: unknown;
}

export interface ReasoningEvent {
  type: "reasoning";
  text: string;
  raw?: unknown;
}

export interface ToolCallEvent {
  type: "tool_call";
  id: string;
  name: string;
  input?: unknown;
  raw?: unknown;
}

export interface ToolResultEvent {
  type: "tool_result";
  id: string;
  output: string;
  isError: boolean;
  raw?: unknown;
}

export interface UsageEvent {
  type: "usage";
  usage: Usage;
  raw?: unknown;
}

export interface RateLimitEvent {
  type: "rate_limit";
  info: RateLimitInfo;
  raw?: unknown;
}

export interface ErrorEvent {
  type: "error";
  error: RunError;
  raw?: unknown;
}

export interface UnknownEvent {
  type: "unknown";
  raw: unknown;
}

export interface DoneEvent {
  type: "done";
  result: RunResult;
}

export type Id = string | number;

export interface Request {
  version: 1;
  id: Id;
  method: string;
  params?: Record<string, unknown>;
}

export type Response = EventResponse | ResultResponse | ErrorResponse;

export interface EventResponse {
  version: 1;
  id: Id;
  event: Event;
}

export interface ResultResponse {
  version: 1;
  id: Id;
  result: unknown;
}

export interface ErrorResponse {
  version: 1;
  id: unknown;
  error: RequestError;
}

export interface RequestError {
  kind: "protocol" | "invalid_spec" | "agent";
  message: string;
}

export interface Methods {
  run?: { params: { spec: RunSpec; stream?: boolean } };
  cancel?: { params: { runId: Id }; result: { cancelled: boolean } };
  doctor?: { params: { harnesses?: Harness[]; sandbox?: Sandbox; cwd?: Argument }; result: HarnessReport[] };
  "worktree.add"?: { params: { repo: string; options?: { branch?: string; base?: string; name?: string } }; result: WorktreeInfo };
  "worktree.list"?: { params: { repo: string }; result: WorktreeInfo[] };
  "worktree.remove"?: { params: { repo: string; path: string; options?: { deleteBranch?: boolean; force?: boolean } }; result: null };
  "worktree.prune"?: { params: { repo: string }; result: string[] };
  "docker.gc"?: { params: Record<string, unknown>; result: string[] };
  "config.load"?: { params: { paths?: string[]; required?: string[]; explicit?: string }; result: { config: Config; sources: string[] } };
  "config.resolve"?: { params: { config: Config; profile?: string; overrides: Record<string, unknown> }; result: RunSpec };
  "config.schema"?: { params: { source: string }; result: Record<string, unknown> };
  "protocol.info"?: { params: Record<string, unknown>; result: { version: 1; coreVersion: string; methods: string[] } };
}

export interface HarnessReport {
  harness: Harness;
  bin: string;
  home?: string;
  installed: boolean;
  version?: string;
  loggedIn?: boolean;
  authDetail?: string;
  missingFlags: string[];
  unverifiedCapabilities?: string[];
  problems: string[];
}

export interface WorktreeInfo {
  path: string;
  branch?: string;
  head?: string;
  managed: boolean;
}

export interface Config {
  defaults: Profile;
  profiles: Record<string, Profile>;
}

export interface Profile {
  description?: string;
  harness?: "claude" | "codex";
  model?: string;
  effort?: "minimal" | "low" | "medium" | "high" | "xhigh" | "max";
  cwd?: string;
  addDirs?: Argument[];
  images?: string[];
  permission?: "read-only" | "edit" | "full";
  systemPrompt?: string;
  resume?: string;
  schema?: Record<string, unknown> | string;
  ephemeral?: boolean;
  timeoutMs?: number;
  eventBufferBytes?: number;
  maxRecordBytes?: number;
  env?: Record<string, Argument>;
  allowApiKeys?: boolean;
  requireSubscription?: boolean;
  extraArgs?: Argument[];
  bin?: string;
  sandbox?: false | DockerSandbox;
  label?: string;
}
