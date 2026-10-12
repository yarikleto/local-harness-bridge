import { resolve } from 'node:path';
import { createControls, type Controls } from './controls.ts';
import { EventChannel } from './event-channel.ts';
import { createPoolWithStarter, type Pool, type PoolOptions } from './pool.ts';
import { snapshotRunSpec, type RunSnapshot } from './run-snapshot.ts';
import { RpcTransport, type TransportOptions } from './transport.ts';
import type { AgentEvent, RunError, RunResult, RunSpec } from './types.ts';

export interface AgentRun extends AsyncIterable<AgentEvent> {
  readonly result: Promise<RunResult>;
  abort(): void;
}

export interface ClientOptions {
  /** Native core executable; defaults to HBRIDGE_BIN, then hbridge on PATH. */
  bin?: string;
  /** Environment overrides for the native core process. RunSpec.env controls the provider. */
  env?: NodeJS.ProcessEnv;
  /** Maximum size of a JSONL response envelope; defaults to 16 MiB. */
  maxResponseBytes?: number;
  /** Time allowed for native cancellation/cleanup before forced termination; defaults to 120 seconds. */
  cancelGraceMs?: number;
  /** Timeout for control requests; defaults to 120 seconds. RunSpec.timeoutMs governs provider runs. */
  requestTimeoutMs?: number;
}

export interface Client extends Controls {
  run(spec: RunSpec): AgentRun;
  runToCompletion(spec: RunSpec): Promise<RunResult>;
  createPool(options: PoolOptions): Pool;
  /** Version 1 control RPC, e.g. doctor, worktree.add/list/remove/prune, config.*, docker.gc. */
  request<T = unknown>(method: string, params?: Record<string, unknown>): Promise<T>;
}

export class CoreError extends Error {
  readonly kind: string;
  constructor(kind: string, message: string) {
    super(message);
    this.name = 'CoreError';
    this.kind = kind;
  }
}

export function createClient(options: ClientOptions = {}): Client {
  const configuredBin = options.bin ?? process.env.HBRIDGE_BIN ?? 'hbridge';
  if (typeof configuredBin !== 'string' || configuredBin.length === 0)
    throw new TypeError('bin must be a non-empty string');
  const transportOptions: TransportOptions = {
    bin: configuredBin.includes('/') || configuredBin.includes('\\') ? resolve(configuredBin) : configuredBin,
    env: { ...process.env, ...options.env },
    maxResponseBytes: positiveInteger(options.maxResponseBytes ?? 16 * 1024 * 1024, 'maxResponseBytes'),
  };
  const cancelGraceMs = positiveInteger(options.cancelGraceMs ?? 120_000, 'cancelGraceMs');
  const requestTimeoutMs = positiveInteger(options.requestTimeoutMs ?? 120_000, 'requestTimeoutMs');

  const start = (snapshot: RunSnapshot, stream = true): AgentRun => {
    const spec = snapshot.spec;
    const channel = new EventChannel(spec?.eventBufferBytes);
    const started = Date.now();
    let settle!: (result: RunResult) => void;
    const result = new Promise<RunResult>((resolveResult) => {
      settle = resolveResult;
    });
    let finished = false;
    let connection: RpcTransport | undefined;
    let forcedError: RunError | undefined;
    let cancelTimer: ReturnType<typeof setTimeout> | undefined;
    const signal = spec?.signal instanceof AbortSignal ? spec.signal : undefined;

    const finish = (value: RunResult) => {
      if (finished) return;
      finished = true;
      clearTimeout(cancelTimer);
      signal?.removeEventListener('abort', abort);
      connection?.close();
      if (forcedError) value = { ...value, ok: false, error: forcedError };
      if (stream) channel.finish(value);
      else channel.close();
      settle(value);
    };
    const failure = (
      error: RunError,
      exitCode: number | null = null,
      processSignal: string | null = null,
      stderr = '',
    ) => {
      finish({
        harness: spec?.harness ?? 'claude',
        ok: false,
        text: '',
        error,
        exitCode,
        signal: processSignal,
        durationMs: Date.now() - started,
        stderr,
      });
    };
    const cancel = (error?: RunError) => {
      if (finished) return;
      if (error) forcedError ??= error;
      if (!connection) {
        failure(forcedError ?? { kind: 'aborted', message: 'run aborted before native core started' });
        return;
      }
      connection.send('2', 'cancel', { runId: '1' });
      if (!cancelTimer) {
        cancelTimer = setTimeout(() => {
          connection?.terminate();
          failure(forcedError ?? { kind: 'aborted', message: 'native core did not complete cancellation in time' });
        }, cancelGraceMs);
        cancelTimer.unref();
      }
    };
    const abort = () => cancel();

    // Publication is asynchronous even for an invalid/already-aborted submission.
    queueMicrotask(() => {
      if (finished) return;
      if (snapshot.error) {
        failure(snapshot.error);
        return;
      }
      if (signal?.aborted) {
        failure({ kind: 'aborted', message: 'run aborted before native core started' });
        return;
      }
      signal?.addEventListener('abort', abort, { once: true });
      try {
        connection = new RpcTransport(
          transportOptions,
          snapshot.origin,
          (message) => {
            if (finished || message.id !== '1') return;
            if (message.error) {
              const error = normalizeError(message.error);
              failure(error);
              return;
            }
            const event = message.event;
            if (!isEvent(event)) {
              cancel({ kind: 'agent', message: 'native core returned an invalid agent event' });
              return;
            }
            if (event.type === 'done') {
              if (!isResult(event.result)) {
                cancel({ kind: 'agent', message: 'native core returned an invalid run result' });
                return;
              }
              finish(event.result);
            } else if (stream && !channel.push(event)) cancel(channel.overflowError);
          },
          (message, spawnFailure) => {
            if (spawnFailure) failure({ kind: 'spawn', message });
            else {
              cancel({ kind: 'agent', message });
              // A broken response stream cannot reliably deliver done. EOF still lets the core cancel and clean up.
              connection?.endInput();
            }
          },
          (code, processSignal, stderr) => {
            if (!finished)
              failure(
                forcedError ?? { kind: 'agent', message: 'native core exited before returning done' },
                code,
                processSignal,
                stderr,
              );
          },
        );
        const { signal: _signal, eventBufferBytes: _budget, ...wireSpec } = spec;
        connection.send('1', 'run', { spec: wireSpec, stream });
      } catch (error) {
        connection?.terminate();
        failure({ kind: 'spawn', message: error instanceof Error ? error.message : String(error) });
      }
    });

    return { result, abort, [Symbol.asyncIterator]: () => channel[Symbol.asyncIterator]() };
  };

  const api: Omit<Client, keyof Controls> = {
    run: (spec) => start(snapshotRunSpec(spec)),
    runToCompletion: (spec) => start(snapshotRunSpec(spec), false).result,
    createPool: (poolOptions) => createPoolWithStarter(poolOptions, start),
    request<T>(method: string, params: Record<string, unknown> = {}): Promise<T> {
      if (typeof method !== 'string' || method.length === 0 || method === 'run' || method === 'cancel') {
        return Promise.reject(new TypeError('request requires a control method; use run() for agent execution'));
      }
      return new Promise<T>((resolveResult, reject) => {
        let finished = false;
        let connection: RpcTransport | undefined;
        const timer = setTimeout(() => {
          connection?.terminate();
          settle(new CoreError('timeout', `native core request timed out after ${requestTimeoutMs} ms`));
        }, requestTimeoutMs);
        timer.unref();
        const settle = (error?: Error, value?: unknown) => {
          if (finished) return;
          finished = true;
          clearTimeout(timer);
          connection?.close();
          if (error) reject(error);
          else resolveResult(value as T);
        };
        try {
          connection = new RpcTransport(
            transportOptions,
            process.cwd(),
            (message) => {
              if (message.id !== '1') return;
              if (message.error) settle(new CoreError(message.error.kind, message.error.message));
              else if ('result' in message) settle(undefined, message.result);
              else settle(new CoreError('agent', 'native core returned an invalid control response'));
            },
            (message, spawnFailure) => settle(new CoreError(spawnFailure ? 'spawn' : 'agent', message)),
            (_code, _signal, stderr) => {
              if (!finished)
                settle(new CoreError('agent', `native core exited without a response${stderr ? `: ${stderr}` : ''}`));
            },
          );
          connection.send('1', method, params);
        } catch (error) {
          connection?.terminate();
          settle(error instanceof Error ? error : new Error(String(error)));
        }
      });
    },
  };
  return Object.assign(api, createControls(api));
}

function positiveInteger(value: number, name: string): number {
  if (!Number.isSafeInteger(value) || value <= 0 || value > 2 ** 31 - 1)
    throw new RangeError(`${name} must be a positive integer at most 2147483647`);
  return value;
}

function normalizeError(error: { kind: string; message: string }): RunError {
  const kinds = [
    'auth',
    'billing',
    'rate_limit',
    'timeout',
    'aborted',
    'spawn',
    'invalid_spec',
    'schema',
    'event_overflow',
    'agent',
  ];
  return { kind: (kinds.includes(error.kind) ? error.kind : 'agent') as RunError['kind'], message: error.message };
}

function isEvent(value: unknown): value is AgentEvent {
  return (
    typeof value === 'object' &&
    value !== null &&
    typeof (value as AgentEvent).type === 'string' &&
    [
      'start',
      'text',
      'reasoning',
      'tool_call',
      'tool_result',
      'usage',
      'rate_limit',
      'error',
      'unknown',
      'done',
    ].includes((value as AgentEvent).type)
  );
}

function isResult(value: unknown): value is RunResult {
  if (typeof value !== 'object' || value === null) return false;
  const result = value as RunResult;
  return (
    typeof result.ok === 'boolean' &&
    typeof result.text === 'string' &&
    typeof result.durationMs === 'number' &&
    typeof result.stderr === 'string'
  );
}
