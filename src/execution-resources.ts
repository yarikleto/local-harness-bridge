import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { startChild, type ChildHandle, type ChildOptions } from './process.ts';
import { dockerOutput, removeContainer, trackContainer } from './sandbox/docker.ts';
import type { CleanupIssue } from './types.ts';

export type StopReason = 'timeout' | 'aborted' | 'billing' | 'event_overflow';
export const PREPARATION_LIMIT_MS = 30_000;
export const SCRATCH_CLEANUP_LIMIT_MS = 5_000;
export const CONTAINER_CREATE_LIMIT_MS = 60_000;

/** Internal failure-injection boundary; process-wide Docker/process exit tracking remains in those modules. */
interface Effects {
  scratch(): Promise<string>;
  removeScratch(path: string): Promise<void>;
  create(args: string[], env: Record<string, string>): Promise<string>;
  track(name: string): void;
  remove: typeof removeContainer;
  start: typeof startChild;
  preparationMs: number;
  scratchCleanupMs: number;
}
const effects: Effects = {
  scratch: () => mkdtemp(join(tmpdir(), 'llmb-')),
  removeScratch: (path) => rm(path, { recursive: true, force: true }),
  create: (args, env) => dockerOutput(args, { env, timeoutMs: CONTAINER_CREATE_LIMIT_MS }),
  track: trackContainer,
  remove: removeContainer,
  start: startChild,
  preparationMs: PREPARATION_LIMIT_MS,
  scratchCleanupMs: SCRATCH_CLEANUP_LIMIT_MS,
};

/**
 * One execution scope owns acquisitions until dispose. The runner owns event delivery and outcome precedence.
 * Creation must settle before removal: aborting a create CLI can race a later daemon-side allocation.
 * Preflight uses a nested scope; its cleanup finishes before ownership returns to the runner.
 */
export class ExecutionResources {
  readonly controller = new AbortController();
  readonly #effects: Effects;
  readonly #issues: CleanupIssue[];
  readonly #listeners: (() => void)[] = [];
  #timer: NodeJS.Timeout | undefined;
  #deadline: number | undefined;
  #scratch: string | undefined;
  #container: string | undefined;
  #creation: Promise<unknown> | undefined;
  #child: ChildHandle | undefined;
  #leaderExited = false;
  #disposal: Promise<void> | undefined;
  #reason: StopReason | undefined;
  #killRequested = false;

  constructor(issues: CleanupIssue[], overrides: Partial<Effects> = {}) {
    this.#issues = issues;
    this.#effects = { ...effects, ...overrides };
  }
  get signal(): AbortSignal {
    return this.controller.signal;
  }
  get reason(): StopReason | undefined {
    return this.#reason;
  }
  get hasChild(): boolean {
    return this.#child !== undefined;
  }

  listen(signals: (AbortSignal | undefined)[], timeoutMs?: number, startedAt = performance.now()): void {
    for (const signal of signals) {
      if (!signal) continue;
      const listener = () => this.stop('aborted');
      signal.addEventListener('abort', listener, { once: true });
      this.#listeners.push(() => signal.removeEventListener('abort', listener));
      if (signal.aborted) listener();
    }
    if (timeoutMs) {
      this.#deadline = startedAt + timeoutMs;
      this.#timer = setTimeout(() => this.stop('timeout'), Math.max(1, this.#deadline - performance.now()));
    }
  }
  stop(reason: StopReason): void {
    if (this.#leaderExited || this.#disposal || this.#reason) return;
    this.#reason = reason;
    this.controller.abort();
    this.#kill();
    // Removal is done once by dispose, after creation and process settlement.
  }
  #kill(): void {
    if (!this.#child || this.#leaderExited || this.#killRequested) return;
    this.#killRequested = true;
    this.#child.kill();
  }
  assertActive(): void {
    // Synchronous adapter/Git preparation can delay timer delivery; still refuse launch past the deadline.
    if (this.#deadline !== undefined && performance.now() >= this.#deadline) this.stop('timeout');
    if (this.signal.aborted || this.#disposal) throw new Error('execution stopped');
  }
  /** Bound host filesystem preparation, checking cancellation between individual effects. */
  async prepare<T>(operation: () => Promise<T>): Promise<T> {
    this.assertActive();
    const result = await bounded(operation(), this.#effects.preparationMs, 'preparation');
    this.assertActive();
    return result;
  }
  async scratch(): Promise<string> {
    this.assertActive();
    let acquisitionSettled = false;
    const acquisition = this.#effects.scratch().then(
      async (path) => {
        acquisitionSettled = true;
        if (this.#disposal !== undefined) {
          // A filesystem operation cannot be cancelled; release a late acquisition rather than losing it.
          try {
            await this.#effects.removeScratch(path);
          } catch {
            /* The acquisition timeout is already reported as the primary failure. */
          }
        } else this.#scratch = path;
        return path;
      },
      (error) => {
        acquisitionSettled = true;
        throw error;
      },
    );
    this.#creation = bounded(acquisition, this.#effects.preparationMs, 'scratch acquisition').catch((error) => {
      if (!acquisitionSettled)
        this.#issues.push({ resource: 'scratch', name: '(pending allocation)', message: String(error) });
      throw error;
    });
    const path = (await this.#creation) as string;
    this.assertActive();
    return path;
  }
  async createContainer(name: string, args: string[], env: Record<string, string>): Promise<void> {
    this.assertActive();
    this.#container = name;
    this.#effects.track(name);
    this.#creation = this.#effects.create(args, env);
    await this.#creation;
    this.assertActive();
  }
  start(options: ChildOptions): ChildHandle {
    this.assertActive();
    this.#child = this.#effects.start({
      ...options,
      onExit: () => {
        this.#leaderExited = true;
        clearTimeout(this.#timer);
        options.onExit?.();
      },
    });
    return this.#child;
  }
  dispose(): Promise<void> {
    if (this.#disposal !== undefined) return this.#disposal;
    clearTimeout(this.#timer);
    for (const release of this.#listeners.splice(0)) release();
    this.#disposal = this.#dispose();
    return this.#disposal;
  }
  async #dispose(): Promise<void> {
    // Every acquisition has a finite phase limit. A failed create can still have allocated its name.
    await this.#creation?.catch(() => {});
    if (this.#child) {
      this.#kill();
      await this.#child.exited;
    }
    if (this.#container) {
      try {
        const removal = await this.#effects.remove(this.#container);
        if (removal.status === 'failed')
          this.#issues.push({ resource: 'container', name: removal.name, message: removal.message });
      } catch (error) {
        this.#issues.push({ resource: 'container', name: this.#container, message: String(error) });
      }
    }
    if (this.#scratch) {
      try {
        await bounded(this.#effects.removeScratch(this.#scratch), this.#effects.scratchCleanupMs, 'scratch cleanup');
      } catch (error) {
        this.#issues.push({ resource: 'scratch', name: this.#scratch, message: String(error) });
      }
    }
  }
}

function bounded<T>(operation: Promise<T>, milliseconds: number, phase: string): Promise<T> {
  let timer: NodeJS.Timeout;
  return Promise.race([
    operation,
    new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error(`${phase} exceeded ${milliseconds} ms`)), milliseconds);
    }),
  ]).finally(() => clearTimeout(timer));
}
