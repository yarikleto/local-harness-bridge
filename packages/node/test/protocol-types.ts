/**
 * The SDK's types agree with docs/protocol/v1.schema.json, from which `generated/protocol.ts` is written.
 * Nothing here runs: `yarn typecheck` fails on a line whose types differ.
 */
import type * as sdk from '../src/index.ts';
import type { Controls } from '../src/controls.ts';
import type * as wire from './generated/protocol.ts';

/** True only for identical types. Assignability in both directions would miss a missing optional member. */
type Same<A, B> = (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;
type Flat<T> = { [K in keyof T]: T[K] };
type Replace<T, Members> = Flat<Omit<T, keyof Members> & Members>;
type ParamsOf<Method extends keyof wire.Methods> = Required<wire.Methods>[Method]['params'];
type ResultOf<Method extends Exclude<keyof wire.Methods, 'run'>> = Required<wire.Methods>[Method]['result'];
type Returned<Control extends keyof Controls> = Awaited<ReturnType<Controls[Control]>>;

// Where the SDK deliberately differs from the wire.

/** The signal stays in the SDK, which sends a `cancel` request instead. */
type SentRunSpec = Omit<sdk.RunSpec, 'signal'>;
/** Only a request with an unknown provider gets another value back, and `RunSpec` does not allow one. */
type ReceivedResult = Replace<wire.RunResult, { harness: sdk.Harness }>;
/** Reading an absent `input` gives `undefined`, which `unknown` includes. */
type ReceivedToolCall = Replace<wire.ToolCallEvent, { input: unknown }>;
type ReceivedEvent =
  | Exclude<wire.Event, wire.ToolCallEvent | wire.DoneEvent>
  | ReceivedToolCall
  | Replace<wire.DoneEvent, { result: sdk.RunResult }>;

interface Agreement {
  Harness: Same<sdk.Harness, wire.Harness>;
  Permission: Same<sdk.Permission, wire.Permission>;
  Effort: Same<sdk.Effort, wire.Effort>;
  RunSpec: Same<Flat<SentRunSpec>, Flat<wire.RunSpec>>;
  DockerSandbox: Same<sdk.DockerSandbox, wire.DockerSandbox>;
  ErrorKind: Same<sdk.ErrorKind, wire.ErrorKind>;
  RunError: Same<sdk.RunError, wire.RunError>;
  AuthSource: Same<sdk.AuthSource, NonNullable<wire.StartEvent['auth']>>;
  Usage: Same<sdk.Usage, wire.Usage>;
  RateLimitInfo: Same<sdk.RateLimitInfo, wire.RateLimitInfo>;
  CleanupIssue: Same<sdk.CleanupIssue, wire.CleanupIssue>;
  NewRepositories: Same<sdk.NewRepositories, wire.NewRepositories>;
  RunResult: Same<Flat<sdk.RunResult>, ReceivedResult>;
  AgentEvent: Same<sdk.AgentEvent, ReceivedEvent>;
  HarnessReport: Same<sdk.HarnessReport, wire.HarnessReport>;
  WorktreeInfo: Same<sdk.WorktreeInfo, wire.WorktreeInfo>;
  Profile: Same<Flat<sdk.Profile>, Flat<wire.Profile>>;
  BridgeConfig: Same<keyof sdk.BridgeConfig, keyof wire.Config>;
  CreateWorktreeOptions: Same<sdk.CreateWorktreeOptions, NonNullable<ParamsOf<'worktree.add'>['options']>>;
  RemoveWorktreeOptions: Same<sdk.RemoveWorktreeOptions, NonNullable<ParamsOf<'worktree.remove'>['options']>>;
  doctor: Same<Returned<'doctor'>, ResultOf<'doctor'>>;
  createWorktree: Same<Returned<'createWorktree'>, ResultOf<'worktree.add'>>;
  listWorktrees: Same<Returned<'listWorktrees'>, ResultOf<'worktree.list'>>;
  pruneWorktrees: Same<Returned<'pruneWorktrees'>, ResultOf<'worktree.prune'>>;
  collectOrphanContainers: Same<Returned<'collectOrphanContainers'>, ResultOf<'docker.gc'>>;
  loadConfig: Same<keyof Returned<'loadConfig'>, keyof ResultOf<'config.load'>>;
  loadSchema: Same<Returned<'loadSchema'>, ResultOf<'config.schema'>>;
}

type Differing<Checks> = { [Name in keyof Checks]: Checks[Name] extends true ? never : Name }[keyof Checks];
/** An error here lists the entries of `Agreement` whose types differ. */
export const differences: Record<Differing<Agreement>, 'differs from the schema'> = {};
