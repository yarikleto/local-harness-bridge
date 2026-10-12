import type { AgentEvent, RunError, RunResult } from './types.ts';

// Covers captured fixtures and substantial tool payloads; callers can choose another finite budget.
export const DEFAULT_EVENT_BUFFER_BYTES = 8 * 1024 * 1024;

/** Internal single-consumer replay channel. Accounting is the UTF-8 size of each event's JSON. */
export class EventChannel implements AsyncIterable<AgentEvent> {
  #buffer: AgentEvent[] = [];
  #sizes: number[] = [];
  #bytes = 0;
  #waiter: ((result: IteratorResult<AgentEvent>) => void) | undefined;
  #closed = false;
  #detached = false;
  #claimed = false;
  readonly budget: number;
  overflowError: RunError | undefined;

  constructor(budget = DEFAULT_EVENT_BUFFER_BYTES) {
    // Invalid input is reported by run validation, while its final error/result still needs delivery.
    this.budget = Number.isSafeInteger(budget) && budget > 0 ? budget : DEFAULT_EVENT_BUFFER_BYTES;
  }

  /** False means replay overflowed; the owner must request execution cancellation. */
  push(value: AgentEvent): boolean {
    if (this.#closed || this.#detached) return true;
    if (this.overflowError) return false;
    if (this.#waiter) {
      const waiter = this.#waiter;
      this.#waiter = undefined;
      waiter({ value, done: false });
      return true;
    }
    let bytes: number;
    try {
      bytes = Buffer.byteLength(JSON.stringify(value), 'utf8');
    } catch {
      this.overflowError = {
        kind: 'event_overflow',
        message: 'event replay byte accounting failed: event is not JSON serializable',
      };
      return false;
    }
    if (bytes > this.budget - this.#bytes) {
      this.overflowError = {
        kind: 'event_overflow',
        message: `unread events exceeded eventBufferBytes (${this.budget} UTF-8 JSON bytes)`,
      };
      return false;
    }
    this.#bytes += bytes;
    this.#buffer.push(value);
    this.#sizes.push(bytes);
    return true;
  }

  /** The overflow diagnostic and one final result are reserved outside the replay budget. */
  finish(result: RunResult): void {
    if (this.#closed || this.#detached) return;
    if (this.overflowError) this.#publish({ type: 'error', error: this.overflowError });
    this.#publish({ type: 'done', result });
    this.close();
  }

  #publish(value: AgentEvent): void {
    const waiter = this.#waiter;
    this.#waiter = undefined;
    if (waiter) waiter({ value, done: false });
    else {
      this.#buffer.push(value);
      this.#sizes.push(0);
    }
  }

  close(): void {
    this.#closed = true;
    this.#waiter?.({ value: undefined, done: true });
    this.#waiter = undefined;
  }

  [Symbol.asyncIterator](): AsyncIterableIterator<AgentEvent> {
    if (this.#claimed) throw new Error('AgentRun events support a single consumer');
    this.#claimed = true;
    return {
      [Symbol.asyncIterator]() {
        return this;
      },
      next: () => {
        if (this.#waiter) return Promise.reject(new Error('only one pending event next() is supported'));
        const value = this.#buffer.shift();
        if (value) {
          // Retain the insertion-time size: provider objects need not remain unchanged.
          // Reserved completion/control events carry size zero.
          this.#bytes -= this.#sizes.shift()!;
          return Promise.resolve({ value, done: false });
        }
        if (this.#closed || this.#detached) return Promise.resolve({ value: undefined, done: true });
        return new Promise((resolve) => {
          this.#waiter = resolve;
        });
      },
      return: () => {
        this.#detached = true;
        this.#buffer = [];
        this.#sizes = [];
        this.#bytes = 0;
        this.close();
        return Promise.resolve({ value: undefined, done: true });
      },
    };
  }
}
