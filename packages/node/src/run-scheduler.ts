import type { PoolOptions } from './pool.ts';
import type { Harness } from './types.ts';

export interface ScheduledRun {
  harness: Harness;
  start(release: () => void): void;
}

/** Owns admission and slot accounting; submissions own their cancellation and results. */
export class RunScheduler {
  #active = 0;
  #activeByHarness = new Map<Harness, number>();
  #queue: ScheduledRun[] = [];
  readonly #concurrency: number;
  readonly #perHarness: Partial<Record<Harness, number>>;

  constructor(options: PoolOptions) {
    this.#concurrency = options.concurrency;
    this.#perHarness = { ...options.perHarness };
    if (!isPositiveInteger(this.#concurrency)) throw new RangeError('concurrency must be a positive integer');
    for (const [harness, cap] of Object.entries(this.#perHarness)) {
      if (cap !== undefined && !isPositiveInteger(cap)) {
        throw new RangeError(`perHarness.${harness} must be a positive integer; a run it caps would wait forever`);
      }
    }
  }

  get active(): number {
    return this.#active;
  }

  get queued(): number {
    return this.#queue.length;
  }

  submit(run: ScheduledRun): void {
    this.#queue.push(run);
    this.#startAvailableRuns();
  }

  cancel(run: ScheduledRun): boolean {
    const index = this.#queue.indexOf(run);
    if (index === -1) return false;
    this.#queue.splice(index, 1);
    return true;
  }

  #hasRoom(harness: Harness): boolean {
    return (
      this.#active < this.#concurrency &&
      (this.#activeByHarness.get(harness) ?? 0) < (this.#perHarness[harness] ?? Infinity)
    );
  }

  #startAvailableRuns(): void {
    for (const run of [...this.#queue]) {
      if (!this.#hasRoom(run.harness)) continue;
      this.#queue.splice(this.#queue.indexOf(run), 1);
      this.#active++;
      this.#activeByHarness.set(run.harness, (this.#activeByHarness.get(run.harness) ?? 0) + 1);
      run.start(() => this.#release(run.harness));
    }
  }

  #release(harness: Harness): void {
    this.#active--;
    this.#activeByHarness.set(harness, (this.#activeByHarness.get(harness) ?? 1) - 1);
    this.#startAvailableRuns();
  }
}

function isPositiveInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value > 0;
}
