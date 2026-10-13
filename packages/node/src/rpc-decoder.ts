export interface RpcMessage {
  version: number;
  id: string;
  event?: unknown;
  result?: unknown;
  error?: { kind: string; message: string };
}

// Small fragmented records start here; capacity grows geometrically up to the frame limit.
const INITIAL_FRAME_CAPACITY_BYTES = 4 * 1024;

/** Decodes bounded JSONL frames independently of subprocess lifetime. */
export class RpcDecoder {
  #pending = Buffer.alloc(0);
  #pendingBytes = 0;
  #invalid = false;
  readonly #maxResponseBytes: number;
  readonly #onMessage: (message: RpcMessage) => void;
  readonly #onFailure: (message: string) => void;

  constructor(options: {
    maxResponseBytes: number;
    onMessage: (message: RpcMessage) => void;
    onFailure: (message: string) => void;
  }) {
    this.#maxResponseBytes = options.maxResponseBytes;
    this.#onMessage = options.onMessage;
    this.#onFailure = options.onFailure;
  }

  write(chunk: Buffer): void {
    if (this.#invalid) return;
    // Retain only one bounded frame. A chunk may contain any number of small frames.
    let offset = 0;
    while (offset < chunk.length) {
      const newline = chunk.indexOf(10, offset);
      const end = newline < 0 ? chunk.length : newline;
      const piece = chunk.subarray(offset, end);
      if (piece.length > this.#maxResponseBytes - this.#pendingBytes) {
        this.#fail(`native core response exceeded maxResponseBytes (${this.#maxResponseBytes})`);
        return;
      }
      if (newline >= 0 && this.#pendingBytes === 0) {
        // Complete frames can be decoded directly without allocating another byte buffer.
        this.#parse(piece);
      } else {
        this.#append(piece);
        if (newline < 0) return;
        this.#parse(this.#takePending());
      }
      if (this.#invalid) return;
      offset = newline + 1;
    }
  }

  end(): void {
    const line = this.#takePending();
    if (line.length && !this.#invalid) this.#parse(line);
  }

  #append(piece: Buffer): void {
    const required = this.#pendingBytes + piece.length;
    if (required > this.#pending.length) {
      const capacity = Math.min(
        this.#maxResponseBytes,
        Math.max(required, this.#pending.length * 2, INITIAL_FRAME_CAPACITY_BYTES),
      );
      const buffer = Buffer.allocUnsafe(capacity);
      this.#pending.copy(buffer, 0, 0, this.#pendingBytes);
      this.#pending = buffer;
    }
    // Own incomplete bytes: callers may reuse their input buffer after write() returns.
    piece.copy(this.#pending, this.#pendingBytes);
    this.#pendingBytes = required;
  }

  #takePending(): Buffer {
    const line = this.#pending.subarray(0, this.#pendingBytes);
    this.#pending = Buffer.alloc(0);
    this.#pendingBytes = 0;
    return line;
  }

  #parse(line: Buffer): void {
    if (line.length === 0) return;
    let message: unknown;
    try {
      message = JSON.parse(line.toString('utf8'));
    } catch (error) {
      this.#fail(`native core returned invalid JSON: ${error instanceof Error ? error.message : String(error)}`);
      return;
    }
    if (!isRpcMessage(message)) {
      this.#fail('native core returned an invalid version 1 RPC envelope');
      return;
    }
    this.#onMessage(message);
  }

  #fail(message: string): void {
    if (this.#invalid) return;
    this.#invalid = true;
    this.#takePending();
    this.#onFailure(message);
  }
}

function isRpcMessage(value: unknown): value is RpcMessage {
  if (typeof value !== 'object' || value === null) return false;
  if (!('version' in value) || value.version !== 1 || !('id' in value) || typeof value.id !== 'string') return false;
  if (!('error' in value) || value.error === undefined) return true;
  const error = value.error;
  return (
    typeof error === 'object' &&
    error !== null &&
    'kind' in error &&
    typeof error.kind === 'string' &&
    'message' in error &&
    typeof error.message === 'string'
  );
}
