import {
  RpcTransport,
  type RpcCallbacks,
  type RpcConnection,
  type RpcConnector,
  type RpcMessage,
  type TransportOptions,
} from './transport.ts';

// Queue capacity counts waiting operations, independently of active native processes.
const DEFAULT_MAX_QUEUED = 32;
// Count UTF-8 request frames; this complements the operation count for large prompts or schemas.
const DEFAULT_MAX_QUEUED_BYTES = 8 * 1024 * 1024;
const DEFAULT_IDLE_TIMEOUT_MS = 30_000;
// Version 1 reserves completed run ids; retire before another operation could exceed its limit.
const MAX_OPERATIONS_PER_PROCESS = 128;

export interface CorePoolOptions {
  /** Maximum native core processes, including processes still shutting down. */
  concurrency: number;
  /** Maximum waiting operations; defaults to 32. Zero rejects whenever all workers are occupied. */
  maxQueued?: number;
  /** Maximum combined UTF-8 bytes of waiting request frames; defaults to 8 MiB. */
  maxQueuedBytes?: number;
  /** Retire an unused process after this many milliseconds; defaults to 30 seconds. */
  idleTimeoutMs?: number;
}

type WorkerState =
  | { kind: 'busy'; lease: CoreLease }
  | { kind: 'idle' }
  | { kind: 'draining'; lease: CoreLease }
  | { kind: 'retiring'; lease?: CoreLease };

interface Worker {
  cwd: string;
  transport: RpcTransport;
  state: WorkerState;
  operations: number;
  timer?: ReturnType<typeof setTimeout>;
  exited: Promise<void>;
  resolveExit(): void;
}

/** Owns native processes, admission, reuse, and bounded shutdown for a configured client. */
export class CoreProcessPool implements RpcConnector {
  #workers = new Set<Worker>();
  #queue: CoreLease[] = [];
  #nextId = 0n;
  #state: { kind: 'open' } | { kind: 'closing'; completion: Promise<void> } = { kind: 'open' };
  readonly #transportOptions: TransportOptions;
  readonly #cancelGraceMs: number;
  readonly #pool: Required<CorePoolOptions> | undefined;

  constructor(transport: TransportOptions, cancelGraceMs: number, pool?: CorePoolOptions) {
    this.#transportOptions = transport;
    this.#cancelGraceMs = cancelGraceMs;
    if (pool) {
      this.#pool = {
        concurrency: pool.concurrency,
        maxQueued: pool.maxQueued ?? DEFAULT_MAX_QUEUED,
        maxQueuedBytes: pool.maxQueuedBytes ?? DEFAULT_MAX_QUEUED_BYTES,
        idleTimeoutMs: pool.idleTimeoutMs ?? DEFAULT_IDLE_TIMEOUT_MS,
      };
      for (const [name, value] of Object.entries(this.#pool)) {
        const minimum = name === 'maxQueued' ? 0 : 1;
        if (!Number.isSafeInteger(value) || value < minimum || value > 2_147_483_647) {
          throw new RangeError(`corePool.${name} must be an integer between ${minimum} and 2147483647`);
        }
      }
    }
  }

  open(cwd: string, callbacks: RpcCallbacks): RpcConnection {
    const lease = new CoreLease(this, cwd, `${++this.#nextId}:`, callbacks);
    if (this.#state.kind === 'closing') {
      this.#reject(lease, 'native core client is closed');
      return lease;
    }
    if (!this.#pool) {
      this.#start(lease);
      return lease;
    }
    if (this.#queue.length === 0 && this.#admit(lease)) return lease;
    if (this.#queue.length >= this.#pool.maxQueued) {
      this.#reject(lease, `native core queue is full (corePool.maxQueued: ${this.#pool.maxQueued})`);
      return lease;
    }
    this.#queue.push(lease);
    this.#drain();
    return lease;
  }

  close(): Promise<void> {
    if (this.#state.kind === 'closing') return this.#state.completion;
    const workers = [...this.#workers];
    const completion = Promise.all(workers.map((worker) => worker.exited)).then(() => {});
    this.#state = { kind: 'closing', completion };
    for (const lease of this.#queue.splice(0)) this.#reject(lease, 'native core client is closed');
    for (const worker of workers) this.#shutdown(worker);
    return completion;
  }

  release(lease: CoreLease, worker?: Worker): void {
    const queuedIndex = this.#queue.indexOf(lease);
    if (queuedIndex >= 0) this.#queue.splice(queuedIndex, 1);
    if (worker?.state.kind === 'busy' && worker.state.lease === lease) {
      if (this.#pool && this.#state.kind === 'open' && worker.operations < MAX_OPERATIONS_PER_PROCESS) {
        worker.state = { kind: 'idle' };
        worker.timer = setTimeout(() => this.#retire(worker), this.#pool.idleTimeoutMs);
        worker.timer.unref();
      } else {
        // Completion already includes native cleanup, so the short transport exit allowance is safe.
        worker.state = { kind: 'idle' };
        this.#retire(worker);
      }
    } else if (worker?.state.kind === 'draining' && worker.state.lease === lease) {
      clearTimeout(worker.timer);
      worker.state = { kind: 'idle' };
      this.#retire(worker);
    } else if (worker?.state.kind === 'retiring' && worker.state.lease === lease) {
      worker.state = { kind: 'retiring' };
    }
    this.#drain();
  }

  reservePending(lease: CoreLease, bytes: number): boolean {
    if (!this.#pool) return true;
    const queuedBytes = this.#queue.reduce((total, queued) => total + queued.pendingBytes, 0);
    if (bytes <= this.#pool.maxQueuedBytes - queuedBytes) return true;
    const index = this.#queue.indexOf(lease);
    if (index >= 0) this.#queue.splice(index, 1);
    this.#reject(
      lease,
      `native core queue exceeded corePool.maxQueuedBytes (${this.#pool.maxQueuedBytes} UTF-8 bytes)`,
    );
    this.#drain();
    return false;
  }

  endInput(worker: Worker): void {
    this.#retire(worker);
  }

  terminate(worker: Worker): void {
    this.#retire(worker);
    worker.transport.terminate();
  }

  #admit(lease: CoreLease): boolean {
    for (const worker of this.#workers) {
      // Process cwd is part of request semantics, including relative paths in control requests.
      if (worker.state.kind === 'idle' && worker.cwd === lease.cwd) {
        clearTimeout(worker.timer);
        worker.timer = undefined;
        worker.state = { kind: 'busy', lease };
        worker.operations++;
        lease.attach(worker);
        return true;
      }
    }
    if (this.#workers.size < (this.#pool?.concurrency ?? Infinity)) {
      this.#start(lease);
      return true;
    }
    // A different cwd needs a fresh process. Keep retiring processes inside the concurrency cap.
    const idle = [...this.#workers].find((worker) => worker.state.kind === 'idle');
    if (idle) this.#retire(idle);
    return false;
  }

  #drain(): void {
    if (this.#state.kind === 'closing') return;
    while (this.#queue.length) {
      const lease = this.#queue[0];
      if (!lease || !this.#admit(lease)) return;
      this.#queue.shift();
    }
  }

  #start(lease: CoreLease): void {
    let worker: Worker | undefined;
    try {
      const transport = new RpcTransport(
        this.#transportOptions,
        lease.cwd,
        (message) => {
          if (worker && worker.state.kind !== 'idle') worker.state.lease?.receive(message);
        },
        (message, spawnFailure) => {
          if (!worker) return;
          const owner = worker.state.kind === 'idle' ? undefined : worker.state.lease;
          this.#retire(worker);
          owner?.fail(message, spawnFailure);
        },
        (code, signal, stderr) => {
          if (!worker) return;
          clearTimeout(worker.timer);
          this.#workers.delete(worker);
          const owner = worker.state.kind === 'idle' ? undefined : worker.state.lease;
          worker.state = { kind: 'retiring', ...(owner && { lease: owner }) };
          owner?.exited(code, signal, stderr);
          worker.resolveExit();
          this.#drain();
        },
      );
      // Promise executors run synchronously, before any asynchronous child-process event.
      let resolveExit!: () => void;
      const exited = new Promise<void>((resolve) => (resolveExit = resolve));
      worker = { cwd: lease.cwd, transport, state: { kind: 'busy', lease }, operations: 1, exited, resolveExit };
      this.#workers.add(worker);
      lease.attach(worker);
    } catch (error) {
      if (worker) this.terminate(worker);
      // Publish asynchronously so callers can install their connection before settlement.
      this.#reject(lease, error instanceof Error ? error.message : String(error), true);
    }
  }

  #shutdown(worker: Worker): void {
    if (worker.state.kind !== 'busy') {
      this.#retire(worker);
      return;
    }
    const lease = worker.state.lease;
    worker.state = { kind: 'draining', lease };
    // Explicit cancellation preserves the native final result. EOF suppresses replies in version 1.
    lease.cancelForShutdown();
    worker.timer = setTimeout(() => this.terminate(worker), this.#cancelGraceMs);
    worker.timer.unref();
  }

  #retire(worker: Worker): void {
    if (worker.state.kind === 'retiring') return;
    clearTimeout(worker.timer);
    const owner = worker.state.kind === 'idle' ? undefined : worker.state.lease;
    worker.state = { kind: 'retiring', ...(owner && { lease: owner }) };
    if (owner) {
      // EOF cancels native execution; keep stdout open to drain any remaining frames.
      worker.transport.endInput();
      worker.timer = setTimeout(() => worker.transport.terminate(), this.#cancelGraceMs);
      worker.timer.unref();
    } else {
      worker.timer = undefined;
      worker.transport.close();
    }
  }

  #reject(lease: CoreLease, message: string, spawnFailure = false): void {
    lease.reject(message, spawnFailure);
  }
}

/** One operation leases a worker; its logical ids are namespaced for a reused version 1 connection. */
class CoreLease implements RpcConnection {
  readonly cwd: string;
  readonly #pool: CoreProcessPool;
  readonly #prefix: string;
  readonly #callbacks: RpcCallbacks;
  #worker: Worker | undefined;
  #pendingFrame: string | undefined;
  #pendingBytes = 0;
  #method: string | undefined;
  #state: 'open' | 'rejected' | 'closed' = 'open';

  constructor(pool: CoreProcessPool, cwd: string, prefix: string, callbacks: RpcCallbacks) {
    this.#pool = pool;
    this.cwd = cwd;
    this.#prefix = prefix;
    this.#callbacks = callbacks;
  }

  get started(): boolean {
    return this.#worker !== undefined;
  }

  get pendingBytes(): number {
    return this.#pendingBytes;
  }

  attach(worker: Worker): void {
    this.#worker = worker;
    if (this.#pendingFrame !== undefined) {
      worker.transport.writeFrame(this.#pendingFrame);
      this.#pendingFrame = undefined;
      this.#pendingBytes = 0;
    }
  }

  send(id: string, method: string, params: unknown): void {
    if (this.#state !== 'open') return;
    this.#method ??= method;
    let wireParams = params;
    if (method === 'cancel' && typeof params === 'object' && params !== null && 'runId' in params) {
      wireParams = { ...params, runId: `${this.#prefix}${String(params.runId)}` };
    }
    const frame = `${JSON.stringify({ version: 1, id: `${this.#prefix}${id}`, method, params: wireParams })}\n`;
    if (this.#worker) this.#worker.transport.writeFrame(frame);
    else {
      if (this.#pendingFrame !== undefined) throw new Error('queued native operation already has a request');
      const bytes = Buffer.byteLength(frame, 'utf8');
      if (!this.#pool.reservePending(this, bytes)) return;
      this.#pendingFrame = frame;
      this.#pendingBytes = bytes;
    }
  }

  cancelForShutdown(): void {
    if (this.#method === 'run') this.send('shutdown', 'cancel', { runId: '1' });
  }

  receive(message: RpcMessage): void {
    if (this.#state === 'open' && message.id.startsWith(this.#prefix)) {
      this.#callbacks.onMessage({ ...message, id: message.id.slice(this.#prefix.length) });
    }
  }

  fail(message: string, spawnFailure: boolean): void {
    if (this.#state !== 'closed') this.#callbacks.onFailure(message, spawnFailure);
  }

  reject(message: string, spawnFailure: boolean): void {
    if (this.#state === 'closed') return;
    this.#state = 'rejected';
    this.#pendingFrame = undefined;
    this.#pendingBytes = 0;
    queueMicrotask(() => this.fail(message, spawnFailure));
  }

  exited(code: number | null, signal: NodeJS.Signals | null, stderr: string): void {
    if (this.#state !== 'closed') this.#callbacks.onClose(code, signal, stderr);
  }

  endInput(): void {
    if (this.#worker) this.#pool.endInput(this.#worker);
    else this.close();
  }

  close(): void {
    if (this.#state === 'closed') return;
    this.#state = 'closed';
    this.#pendingFrame = undefined;
    this.#pendingBytes = 0;
    const worker = this.#worker;
    this.#worker = undefined;
    this.#pool.release(this, worker);
  }

  terminate(): void {
    if (this.#worker) this.#pool.terminate(this.#worker);
    else this.close();
  }
}
