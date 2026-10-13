import type { AgentRun } from './client.ts';
import { submitRun } from './queued-run.ts';
import { snapshotRunSpec, type RunSnapshot } from './run-snapshot.ts';
import { RunScheduler } from './run-scheduler.ts';
import type { Harness, RunResult, RunSpec } from './types.ts';

export interface PoolOptions {
  /** Max runs alive at once across all harnesses. */
  concurrency: number;
  /** Optional tighter cap per harness, e.g. to stay inside one subscription's rate window. */
  perHarness?: Partial<Record<Harness, number>>;
}

export interface Pool {
  /** Queues the run; its events start flowing once a slot frees. Aborting a queued run drops it without spawning. */
  run(spec: RunSpec): AgentRun;
  /** Same admission and cancellation as run(), without retaining or transporting intermediate events. */
  runToCompletion(spec: RunSpec): Promise<RunResult>;
  readonly active: number;
  readonly queued: number;
}

/** SDK scheduling; execution always belongs to the configured native core. */
export function createPoolWithStarter(
  options: PoolOptions,
  starters: { events(snapshot: RunSnapshot): AgentRun; result(snapshot: RunSnapshot): AgentRun },
): Pool {
  const scheduler = new RunScheduler(options);
  return {
    get active() {
      return scheduler.active;
    },
    get queued() {
      return scheduler.queued;
    },
    run: (spec) => submitRun(snapshotRunSpec(spec), scheduler, starters.events),
    runToCompletion: (spec) => submitRun(snapshotRunSpec(spec), scheduler, starters.result).result,
  };
}
