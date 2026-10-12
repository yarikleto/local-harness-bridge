import { snapshotRunSpec, type RunSnapshot } from './run-snapshot.ts';
import { runSnapshot, type AgentRun } from './runner.ts';
import type { AgentEvent, Harness, RunResult, RunSpec } from './types.ts';

export interface PoolOptions {
  /** Max runs alive at once across all harnesses. */
  concurrency: number;
  /** Optional tighter cap per harness, e.g. to stay inside one subscription's rate window. */
  perHarness?: Partial<Record<Harness, number>>;
}

export interface Pool {
  /** Queues the run; its events start flowing once a slot frees. Aborting a queued run drops it without spawning. */
  run(spec: RunSpec): AgentRun;
  readonly active: number;
  readonly queued: number;
}

interface Waiter {
  harness: Harness;
  start: () => void;
}

export function createPool(options: PoolOptions): Pool {
  return createPoolWithStarter(options, runSnapshot);
}

/** Internal scheduling seam; the public pool always uses the ordinary runner. */
export function createPoolWithStarter(options: PoolOptions, startRun: (snapshot: RunSnapshot) => AgentRun): Pool {
  const concurrency = options.concurrency;
  const perHarness = { ...options.perHarness };
  if (!isPositiveInteger(concurrency)) throw new RangeError('concurrency must be a positive integer');
  for (const [harness, cap] of Object.entries(perHarness)) {
    if (cap !== undefined && !isPositiveInteger(cap)) {
      throw new RangeError(`perHarness.${harness} must be a positive integer; a run it caps would wait forever`);
    }
  }
  let active = 0;
  const activeBy = new Map<Harness, number>();
  const queue: Waiter[] = [];

  const hasRoom = (harness: Harness) =>
    active < concurrency && (activeBy.get(harness) ?? 0) < (perHarness[harness] ?? Infinity);

  const pump = () => {
    for (let i = 0; i < queue.length; ) {
      const waiter = queue[i]!;
      if (!hasRoom(waiter.harness)) {
        i++;
        continue;
      }
      queue.splice(i, 1);
      waiter.start();
    }
  };

  const acquire = (harness: Harness) => {
    active++;
    activeBy.set(harness, (activeBy.get(harness) ?? 0) + 1);
  };
  const release = (harness: Harness) => {
    active--;
    activeBy.set(harness, (activeBy.get(harness) ?? 1) - 1);
    pump();
  };

  return {
    get active() {
      return active;
    },
    get queued() {
      return queue.length;
    },
    run(input) {
      const snapshot = snapshotRunSpec(input);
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
      const waiter: Waiter = {
        harness,
        start: () => {
          detach();
          acquire(harness);
          // Preserve invalid caller signals for validation; combine valid signals with pool cancellation.
          let executionSignal = spec.signal;
          if (spec.signal === undefined || signal) executionSignal = anySignal(signal, jobCancellation.signal);
          const execution = startRun({ ...snapshot, spec: { ...spec, signal: executionSignal } });
          // The slot is freed before the caller sees the result, so `active` is already accurate when `await result` returns.
          execution.result.then(
            (value) => {
              release(harness);
              resolveResult(value);
            },
            (reason: unknown) => {
              release(harness);
              rejectResult(reason);
            },
          );
          resolveExecution(execution);
        },
      };
      function dropIfQueued() {
        const index = queue.indexOf(waiter);
        if (index === -1) return;
        queue.splice(index, 1);
        skip();
      }

      if (signal?.aborted) {
        skip();
      } else {
        jobCancellation.signal.addEventListener('abort', dropIfQueued, { once: true });
        signal?.addEventListener('abort', dropIfQueued, { once: true });
        queue.push(waiter);
        pump();
      }

      return {
        result,
        abort: () => jobCancellation.abort(),
        async *[Symbol.asyncIterator](): AsyncIterator<AgentEvent> {
          yield* await executionReady;
        },
      };
    },
  };
}

function isPositiveInteger(value: unknown): value is number {
  return Number.isInteger(value) && (value as number) > 0;
}

function anySignal(...signals: (AbortSignal | undefined)[]): AbortSignal {
  return AbortSignal.any(signals.filter((signal): signal is AbortSignal => signal !== undefined));
}
