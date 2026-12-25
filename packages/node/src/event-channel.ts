import type { AgentEvent, RunError, RunResult } from './types.ts';

// Covers captured fixtures and substantial tool payloads; callers can choose another finite budget.
export const DEFAULT_EVENT_BUFFER_BYTES = 8 * 1024 * 1024;
// Avoid moving the unread suffix on every read while bounding consumed array slots.
const QUEUE_COMPACTION_THRESHOLD = 1024;

interface BufferedEvent {
  value: AgentEvent;
  bytes: number;
}

/** Internal single-consumer replay channel. Accounting is the UTF-8 size of each event's JSON. */
export class EventChannel implements AsyncIterable<AgentEvent> {
  #buffer: (BufferedEvent | undefined)[] = [];
  #head = 0;
  #bytes = 0;
  #waiter: ((result: IteratorResult<AgentEvent>) => void) | undefined;
  #closed = false;
  #claimed = false;
  #replayDropped = false;
  readonly budget: number;
  overflowError: RunError | undefined;

  constructor(budget = DEFAULT_EVENT_BUFFER_BYTES) {
    // Invalid input is reported by run validation, while its final error/result still needs delivery.
    this.budget = Number.isSafeInteger(budget) && budget > 0 ? budget : DEFAULT_EVENT_BUFFER_BYTES;
  }

  /**
   * False means a consumer fell behind and events were lost; the owner must request execution cancellation.
   * Without a consumer nobody is missing events, so overflow only gives up replay.
   */
  push(value: AgentEvent): boolean {
    if (this.#closed || this.#replayDropped) return true;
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
      return this.#overflow('event replay byte accounting failed: event is not JSON serializable');
    }
    if (bytes > this.budget - this.#bytes) {
      return this.#overflow(`unread events exceeded eventBufferBytes (${this.budget} UTF-8 JSON bytes)`);
    }
    this.#bytes += bytes;
    this.#buffer.push({ value, bytes });
    return true;
  }

  #overflow(message: string): boolean {
    this.overflowError = { kind: 'event_overflow', message };
    if (this.#claimed) return false;
    this.#replayDropped = true;
    this.#discardBuffer();
    return true;
  }

  #discardBuffer(): void {
    this.#buffer = [];
    this.#head = 0;
    this.#bytes = 0;
  }

  /** The overflow diagnostic and one final result are reserved outside the replay budget. */
  finish(result: RunResult): void {
    if (this.#closed) return;
    if (this.overflowError) this.#publish({ type: 'error', error: this.overflowError });
    this.#publish({ type: 'done', result });
    this.close();
  }

  #publish(value: AgentEvent): void {
    const waiter = this.#waiter;
    this.#waiter = undefined;
    if (waiter) waiter({ value, done: false });
    else {
      this.#buffer.push({ value, bytes: 0 });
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
      next: () => this.#next(),
      return: () => this.#detach(),
    };
  }

  #next(): Promise<IteratorResult<AgentEvent>> {
    if (this.#waiter) return Promise.reject(new Error('only one pending event next() is supported'));
    const event = this.#takeBuffered();
    if (event) {
      // Retain insertion-time accounting even if the caller later mutates an event.
      // Reserved completion events carry size zero.
      this.#bytes -= event.bytes;
      return Promise.resolve({ value: event.value, done: false });
    }
    if (this.#closed) return Promise.resolve({ value: undefined, done: true });
    return new Promise((resolve) => {
      this.#waiter = resolve;
    });
  }

  #takeBuffered(): BufferedEvent | undefined {
    const event = this.#buffer[this.#head];
    if (!event) return undefined;
    // Release consumed event references even before the array needs compaction.
    this.#buffer[this.#head++] = undefined;
    if (this.#head === this.#buffer.length) {
      this.#buffer = [];
      this.#head = 0;
    } else if (this.#head >= QUEUE_COMPACTION_THRESHOLD && this.#head >= this.#buffer.length / 2) {
      this.#buffer = this.#buffer.slice(this.#head);
      this.#head = 0;
    }
    return event;
  }

  #detach(): Promise<IteratorResult<AgentEvent>> {
    this.#discardBuffer();
    this.close();
    return Promise.resolve({ value: undefined, done: true });
  }
}
