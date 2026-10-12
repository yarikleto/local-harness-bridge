import { guardParser } from './adapters/safe-parser.ts';
import { EventChannel } from './event-channel.ts';
import { normalizeRunSpec, validateRunSpec } from './input-rules.ts';
import { snapshotRunSpec, type RunSnapshot } from './run-snapshot.ts';
import { prepareDockerLaunchInput } from './sandbox/git-protection.ts';
import { accessSync, constants, statSync } from 'node:fs';
import { stat } from 'node:fs/promises';
import { delimiter, join, resolve } from 'node:path';
import { getProvider } from './providers.ts';
import { getAdapter } from './adapters/index.ts';
import { API_KEY_VARS, buildChildEnv } from './env.ts';
import { verifySubscriptionLogin } from './preflight.ts';
import { type ChildExit } from './process.ts';
import { ExecutionResources, type StopReason } from './execution-resources.ts';
import { planDockerLaunch } from './sandbox/docker.ts';
import {
  type AgentEvent,
  type CleanupIssue,
  type Harness,
  type ParsedOutcome,
  type ResolvedSpec,
  type RunError,
  type RunResult,
  type RunSpec,
} from './types.ts';

export interface AgentRun extends AsyncIterable<AgentEvent> {
  /** Resolves after execution and bounded container cleanup; never rejects. */
  readonly result: Promise<RunResult>;
  abort(): void;
}

/**
 * Starts one agent run, synchronously copying supported mutable input data and retaining its live AbortSignal.
 * Iterate it for events (single consumer), or just await `result`.
 * Unread events replay within eventBufferBytes; overflow stops execution with an explicit error.
 * Closing the iterator releases replay storage without aborting execution.
 * Runs in Docker by default; sandbox: false explicitly selects local execution.
 */
export function run(spec: RunSpec): AgentRun {
  return runSnapshot(snapshotRunSpec(spec));
}

/** Internal entry point for an already-owned pool submission. */
export function runSnapshot(snapshot: RunSnapshot): AgentRun {
  const channel = new EventChannel(snapshot.spec?.eventBufferBytes);
  const aborter = new AbortController();
  const result = execute(snapshot.spec, channel, aborter.signal, snapshot.error, snapshot.origin).finally(() =>
    channel.close(),
  );
  return {
    result,
    abort: () => aborter.abort(),
    [Symbol.asyncIterator]: () => channel[Symbol.asyncIterator](),
  };
}

/** Parses the complete protocol without replay events. Docker by default; sandbox: false selects local execution. */
export function runToCompletion(spec: RunSpec): Promise<RunResult> {
  const snapshot = snapshotRunSpec(spec);
  return execute(snapshot.spec, undefined, new AbortController().signal, snapshot.error, snapshot.origin);
}

async function execute(
  spec: RunSpec,
  channel: EventChannel | undefined,
  abortSignal: AbortSignal,
  snapshotError?: RunError,
  origin = process.cwd(),
): Promise<RunResult> {
  const startedAt = performance.now();
  const cleanupIssues: CleanupIssue[] = [];
  let completion: RunResult | undefined;
  const finish = (partial: Omit<RunResult, 'harness' | 'durationMs' | 'ok'>): RunResult => {
    const result: RunResult = {
      harness: (spec as RunSpec | null)?.harness as Harness,
      ok: partial.error === undefined && channel?.overflowError === undefined,
      durationMs: Math.round(performance.now() - startedAt),
      ...partial,
      error: partial.error ?? channel?.overflowError,
    };
    completion = result;
    return result;
  };
  const fail = (error: RunError): RunResult => {
    channel?.push({ type: 'error', error });
    return finish({ text: '', error, exitCode: null, signal: null, stderr: '' });
  };

  const resources = new ExecutionResources(cleanupIssues);
  let exit: ChildExit | undefined;

  try {
    if (snapshotError) return fail(snapshotError);
    const invalid = validateRunSpec(spec);
    if (invalid) return fail(invalid);
    if (abortSignal.aborted || spec.signal?.aborted) return fail(stoppedBeforeStart('aborted', spec));
    resources.listen([abortSignal, spec.signal], spec.timeoutMs, startedAt);

    const resolved = normalizeRunSpec(spec, origin);
    const pathProblem = await checkInputPaths(resolved, resources);
    if (pathProblem) return fail(pathProblem);
    if (resources.reason) return fail(stoppedBeforeStart(resources.reason, spec));
    const adapter = getAdapter(resolved.harness);
    const refusal = adapter.checkSpec?.(resolved);
    if (refusal) return fail({ kind: 'invalid_spec', message: refusal });

    const tmpDir = await resources.scratch();
    const invocation = adapter.buildInvocation(resolved, tmpDir);
    const parser = guardParser(
      getProvider(resolved.harness).createParser({ model: resolved.model, structuredOutput: !!resolved.schema }),
      resolved.harness,
    );
    const baseEnv = buildChildEnv(process.env, { allowApiKeys: resolved.allowApiKeys === true, extra: resolved.env });
    const childEnv = { ...baseEnv, ...invocation.env };
    // Resolved once, so the login check and the run cannot end up executing different binaries.
    const hostBin = resolved.sandbox
      ? resolved.harness
      : resolveExecutable(
          resolved.bin ?? (process.env[`LLMB_${resolved.harness.toUpperCase()}_BIN`] || resolved.harness),
          childEnv.PATH,
        );
    const forwardEnv = resolved.sandbox ? namesToForward(resolved, childEnv) : [];

    resources.assertActive();
    if (resolved.requireSubscription) {
      const problem = await verifySubscriptionLogin(
        { harness: resolved.harness, bin: hostBin, env: baseEnv, sandbox: resolved.sandbox, forwardEnv },
        resources.signal,
        cleanupIssues,
      );
      if (resources.reason) return fail(stoppedBeforeStart(resources.reason, spec));
      if (problem) return fail(problem);
    }

    let launch = { bin: hostBin, args: invocation.args };
    if (resolved.sandbox) {
      const plan = planDockerLaunch(
        prepareDockerLaunchInput({
          harness: resolved.harness,
          harnessArgs: invocation.args,
          permission: resolved.permission,
          cwd: resolved.cwd,
          addDirs: resolved.addDirs ?? [],
          tmpDir,
          forwardEnv,
          stripApiKeys: resolved.requireSubscription,
          sandbox: resolved.sandbox,
        }),
      );
      try {
        await resources.createContainer(plan.containerName, plan.createArgs, childEnv);
      } catch (error) {
        if (resources.reason) return fail(stoppedBeforeStart(resources.reason, spec));
        return fail({ kind: 'spawn', message: `could not create the container: ${(error as Error).message}` });
      }
      launch = { bin: 'docker', args: plan.startArgs };
    }
    if (resources.reason) return fail(stoppedBeforeStart(resources.reason, spec));

    const child = resources.start({
      bin: launch.bin,
      args: launch.args,
      stdin: invocation.stdin,
      maxRecordBytes: resolved.maxRecordBytes,
      // Inside a sandbox `docker create -w` sets the agent's working directory; the docker CLI can run anywhere.
      cwd: resolved.sandbox ? tmpDir : resolved.cwd,
      env: childEnv,
      onLine: (line) => {
        const events = parser.parseLine(line);
        for (const event of events) {
          if (resolved.requireSubscription && event.type === 'start' && event.auth === 'api-key')
            resources.stop('billing');
          if (channel?.push(event) === false) resources.stop('event_overflow');
        }
      },
    });

    exit = await child.exited;
    const outcome = parser.finish();
    const runnerError = describeRunnerError({
      bin: launch.bin,
      exit,
      stopReason: resources.reason,
      outcome,
      resolved,
      adapter,
      overflowError: channel?.overflowError,
    });
    if (runnerError) channel?.push({ type: 'error', error: runnerError });

    return finish({
      text: outcome.text,
      sessionId: outcome.sessionId,
      structured: outcome.structured,
      usage: outcome.usage,
      error: runnerError ?? outcome.error,
      exitCode: exit.exitCode,
      signal: exit.signal,
      stderr: exit.stderr,
    });
  } catch (error) {
    // A thrown adapter or filesystem error must still end in `done`, or a caller awaiting the run waits forever.
    const message = error instanceof Error ? error.message : String(error);
    if (resources.reason) return fail(stoppedBeforeStart(resources.reason, spec));
    return fail({ kind: resources.hasChild ? 'agent' : 'spawn', message: `internal error: ${message}` });
  } finally {
    await resources.dispose();
    if (completion) {
      if (cleanupIssues.length) {
        completion.cleanupIssues = cleanupIssues;
        completion.ok = false;
      }
      completion.durationMs = Math.round(performance.now() - startedAt);
      channel?.finish(completion);
      channel?.close();
    }
  }
}

/**
 * Variables a container receives by name. Its environment is otherwise the image's own, so host settings
 * (PATH, HOME, config dirs) never leak in and values never appear in the docker argv.
 */
function namesToForward(spec: ResolvedSpec, childEnv: Record<string, string>): string[] {
  const names = new Set(Object.keys(spec.env ?? {}).filter((name) => name in childEnv));
  if (spec.harness === 'claude' && childEnv.CLAUDE_CODE_OAUTH_TOKEN !== undefined) names.add('CLAUDE_CODE_OAUTH_TOKEN');
  if (spec.allowApiKeys === true) for (const name of API_KEY_VARS) if (name in childEnv) names.add(name);
  return [...names];
}

function stoppedBeforeStart(reason: StopReason, spec: RunSpec): RunError {
  if (reason === 'event_overflow') return { kind: 'event_overflow', message: 'event replay budget exceeded' };
  if (reason === 'timeout')
    return { kind: 'timeout', message: `timed out after ${spec.timeoutMs} ms, before the agent started` };
  return { kind: 'aborted', message: 'run was aborted before it started' };
}

/** What spawn would run, as an absolute path: relative to our cwd when it contains a slash, else found on PATH. */
function resolveExecutable(bin: string, pathVar: string | undefined): string {
  if (bin.includes('/')) return resolve(bin);
  for (const dir of (pathVar ?? '').split(delimiter)) {
    if (!dir) continue;
    const candidate = join(dir, bin);
    try {
      accessSync(candidate, constants.X_OK);
      if (statSync(candidate).isFile()) return candidate;
    } catch {
      // Not here; keep looking.
    }
  }
  return bin;
}

/** Errors only the runner can see. In-stream errors were already emitted by the parser and are returned as-is. */
function describeRunnerError(ctx: {
  bin: string;
  exit: ChildExit;
  stopReason: StopReason | undefined;
  outcome: ParsedOutcome;
  resolved: ResolvedSpec;
  adapter: ReturnType<typeof getAdapter>;
  overflowError?: RunError;
}): RunError | undefined {
  const { bin, exit, stopReason, outcome, resolved, adapter } = ctx;
  if (exit.spawnError) {
    return { kind: 'spawn', message: `could not start ${bin}: ${exit.spawnError.message}` };
  }
  if (stopReason === 'timeout') return { kind: 'timeout', message: `timed out after ${resolved.timeoutMs} ms` };
  if (stopReason === 'aborted') return { kind: 'aborted', message: 'run was aborted' };
  if (stopReason === 'billing') {
    return {
      kind: 'billing',
      message: `${resolved.harness} would bill an API key, not the subscription; set allowApiKeys to permit it`,
    };
  }
  if (exit.outputError) return { kind: 'agent', message: exit.outputError.message };
  if (outcome.error) return undefined;
  if (ctx.overflowError) return ctx.overflowError;
  if (exit.exitCode !== 0) {
    return (
      adapter.classifyFailure(exit) ?? {
        kind: 'agent',
        message: `${resolved.harness} exited with ${exit.signal ?? `code ${exit.exitCode}`}: ${lastLine(exit.stderr)}`,
      }
    );
  }
  if (!outcome.sawTerminalEvent) {
    return {
      kind: 'agent',
      message: `${resolved.harness} exited without reporting a result: ${lastLine(exit.stderr)}`,
    };
  }
  if (resolved.schema && outcome.structured === undefined) {
    return { kind: 'schema', message: 'a schema was requested but the final answer was not valid JSON' };
  }
  return undefined;
}

function lastLine(text: string): string {
  const lines = text.trim().split('\n');
  return lines[lines.length - 1]?.trim() || '(no stderr)';
}

async function checkInputPaths(spec: ResolvedSpec, resources: ExecutionResources): Promise<RunError | undefined> {
  const fail = (message: string): RunError => ({ kind: 'invalid_spec', message });
  const sandbox = spec.sandbox;
  for (const dir of [spec.cwd, ...(spec.addDirs ?? [])]) {
    if (dir === undefined) continue;
    const info = await resources.prepare(() => stat(dir).catch(() => undefined));
    if (!info?.isDirectory()) return fail(`not a directory: ${dir}`);
  }
  for (const path of sandbox?.mounts ?? []) {
    if (!(await resources.prepare(() => stat(path).catch(() => undefined))))
      return fail(`sandbox mount does not exist: ${path}`);
  }
  return undefined;
}
