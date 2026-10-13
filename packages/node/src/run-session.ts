import type { AgentRun } from './client.ts';
import { EventChannel } from './event-channel.ts';
import type { RunSnapshot } from './run-snapshot.ts';
import type { RpcConnection, RpcConnector, RpcMessage } from './transport.ts';
import { ERROR_KINDS, type AgentEvent, type RunError, type RunResult } from './types.ts';

interface RunOptions {
  transport: RpcConnector;
  cancelGraceMs: number;
  delivery: 'events' | 'result';
}

/** Owns event delivery, cancellation, and settlement for one submitted run. */
export function startRun(snapshot: RunSnapshot, options: RunOptions): AgentRun {
  const { transport: transportOptions, cancelGraceMs, delivery } = options;
  const stream = delivery === 'events';
  const spec = snapshot.spec;
  const channel = new EventChannel(spec?.eventBufferBytes);
  const started = Date.now();
  let settle!: (result: RunResult) => void;
  const result = new Promise<RunResult>((resolveResult) => {
    settle = resolveResult;
  });
  let finished = false;
  let connection: RpcConnection | undefined;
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
    if (!connection || !connection.started) {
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

  const receiveEvent = (message: RpcMessage) => {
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
  };

  const handleTransportFailure = (message: string, spawnFailure: boolean) => {
    if (spawnFailure) failure({ kind: 'spawn', message });
    else {
      cancel({ kind: 'agent', message });
      // A broken response stream cannot reliably deliver done. EOF still lets the core cancel and clean up.
      connection?.endInput();
    }
  };

  const handleCoreExit = (code: number | null, processSignal: NodeJS.Signals | null, stderr: string) => {
    if (!finished)
      failure(
        forcedError ?? { kind: 'agent', message: 'native core exited before returning done' },
        code,
        processSignal,
        stderr,
      );
  };

  // Publication is asynchronous even for an invalid/already-aborted submission.
  const begin = () => {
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
      connection = transportOptions.open(snapshot.origin, {
        onMessage: receiveEvent,
        onFailure: handleTransportFailure,
        onClose: handleCoreExit,
      });
      const { signal: _signal, ...wireSpec } = spec;
      connection.send('1', 'run', { spec: wireSpec, stream });
    } catch (error) {
      connection?.terminate();
      failure({ kind: 'spawn', message: error instanceof Error ? error.message : String(error) });
    }
  };
  queueMicrotask(begin);

  return { result, abort, [Symbol.asyncIterator]: () => channel[Symbol.asyncIterator]() };
}

function normalizeError(error: { kind: string; message: string }): RunError {
  const kind = ERROR_KINDS.find((kind) => kind === error.kind) ?? 'agent';
  return { kind, message: error.message };
}

function isEvent(value: unknown): value is AgentEvent {
  return (
    typeof value === 'object' &&
    value !== null &&
    'type' in value &&
    typeof value.type === 'string' &&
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
    ].includes(value.type)
  );
}

function isResult(value: unknown): value is RunResult {
  return (
    typeof value === 'object' &&
    value !== null &&
    'ok' in value &&
    typeof value.ok === 'boolean' &&
    'text' in value &&
    typeof value.text === 'string' &&
    'durationMs' in value &&
    typeof value.durationMs === 'number' &&
    'stderr' in value &&
    typeof value.stderr === 'string'
  );
}
