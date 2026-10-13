import type { AgentRun } from './client.ts';
import type { RunSnapshot } from './run-snapshot.ts';
import type { RunScheduler, ScheduledRun } from './run-scheduler.ts';
import type { AgentEvent, RunResult } from './types.ts';

/** A submission owns its listeners until admission, then hands cancellation to its execution. */
export function submitRun(
  snapshot: RunSnapshot,
  scheduler: RunScheduler,
  startRun: (snapshot: RunSnapshot) => AgentRun,
): AgentRun {
  const spec = snapshot.spec;
  const harness = spec?.harness;
  const signal = spec?.signal instanceof AbortSignal ? spec.signal : undefined;
  const jobCancellation = new AbortController();
  let resolveResult!: (result: RunResult) => void;
  let rejectResult!: (reason: unknown) => void;
  const result = new Promise<RunResult>((resolve, reject) => {
    resolveResult = resolve;
    rejectResult = reject;
  });
  let resolveExecution!: (run: AgentRun) => void;
  const executionReady = new Promise<AgentRun>((resolve) => (resolveExecution = resolve));

  // A board-wide shutdown signal is shared by every run; leaving these attached would grow its listener list forever.
  const detach = () => {
    jobCancellation.signal.removeEventListener('abort', dropIfQueued);
    signal?.removeEventListener('abort', dropIfQueued);
  };
  const skip = () => {
    detach();
    // run() with an already-aborted signal reports `aborted` without spawning anything.
    const skipped = startRun({ ...snapshot, spec: { ...spec, signal: AbortSignal.abort() } });
    skipped.result.then(resolveResult, rejectResult);
    resolveExecution(skipped);
  };
  const waiter: ScheduledRun = {
    harness,
    start: (release) => {
      detach();
      // Preserve invalid caller signals for validation; combine valid signals with pool cancellation.
      let executionSignal = spec.signal;
      if (spec.signal === undefined || signal) executionSignal = anySignal(signal, jobCancellation.signal);
      const execution = startRun({ ...snapshot, spec: { ...spec, signal: executionSignal } });
      // The slot is freed before the caller sees the result, so `active` is already accurate when `await result` returns.
      execution.result.then(
        (value) => {
          release();
          resolveResult(value);
        },
        (reason: unknown) => {
          release();
          rejectResult(reason);
        },
      );
      resolveExecution(execution);
    },
  };
  function dropIfQueued() {
    if (scheduler.cancel(waiter)) skip();
  }

  if (signal?.aborted) {
    skip();
  } else {
    jobCancellation.signal.addEventListener('abort', dropIfQueued, { once: true });
    signal?.addEventListener('abort', dropIfQueued, { once: true });
    scheduler.submit(waiter);
  }

  return {
    result,
    abort: () => jobCancellation.abort(),
    async *[Symbol.asyncIterator](): AsyncIterator<AgentEvent> {
      yield* await executionReady;
    },
  };
}

function anySignal(...signals: (AbortSignal | undefined)[]): AbortSignal {
  return AbortSignal.any(signals.filter((signal): signal is AbortSignal => signal !== undefined));
}
