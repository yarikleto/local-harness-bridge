import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';

export interface RpcMessage {
  version: number;
  id: string;
  event?: unknown;
  result?: unknown;
  error?: { kind: string; message: string };
}

export interface TransportOptions {
  bin: string;
  env: NodeJS.ProcessEnv;
  maxResponseBytes: number;
}

/** An independent native core process. No provider parsing or execution lives in this SDK. */
export class RpcTransport {
  readonly child: ChildProcessWithoutNullStreams;
  #pending = Buffer.alloc(0);
  #stderr = '';
  #closed = false;
  #invalid = false;
  #killTimer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    options: TransportOptions,
    cwd: string,
    onMessage: (message: RpcMessage) => void,
    onFailure: (message: string, spawnFailure: boolean) => void,
    onClose: (code: number | null, signal: NodeJS.Signals | null, stderr: string) => void,
  ) {
    this.child = spawn(options.bin, ['rpc'], {
      cwd,
      env: options.env,
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    this.child.stderr.setEncoding('utf8');
    this.child.stderr.on('data', (chunk: string) => {
      this.#stderr = (this.#stderr + chunk).slice(-32 * 1024);
    });
    const fail = (message: string) => {
      if (this.#invalid) return;
      this.#invalid = true;
      onFailure(message, false);
    };
    const parse = (line: Buffer) => {
      if (line.length === 0) return;
      try {
        const message = JSON.parse(line.toString('utf8')) as RpcMessage;
        if (
          message === null ||
          typeof message !== 'object' ||
          message.version !== 1 ||
          typeof message.id !== 'string'
        ) {
          fail('native core returned an invalid version 1 RPC envelope');
          return;
        }
        onMessage(message);
      } catch (error) {
        fail(`native core returned invalid JSON: ${error instanceof Error ? error.message : String(error)}`);
      }
    };
    this.child.stdout.on('data', (chunk: Buffer) => {
      if (this.#invalid) return;
      // Retain only one bounded frame. A chunk may contain any number of small frames.
      let offset = 0;
      while (offset < chunk.length) {
        const newline = chunk.indexOf(10, offset);
        const end = newline < 0 ? chunk.length : newline;
        const piece = chunk.subarray(offset, end);
        if (piece.length > options.maxResponseBytes - this.#pending.length) {
          fail(`native core response exceeded maxResponseBytes (${options.maxResponseBytes})`);
          return;
        }
        this.#pending = Buffer.concat([this.#pending, piece]);
        if (newline < 0) return;
        const line = this.#pending;
        this.#pending = Buffer.alloc(0);
        parse(line);
        if (this.#invalid) return;
        offset = newline + 1;
      }
    });
    this.child.stdout.on('end', () => {
      if (this.#pending.length && !this.#invalid) parse(this.#pending);
      this.#pending = Buffer.alloc(0);
    });
    this.child.on('error', (error) =>
      onFailure(`could not start native core (${options.bin}): ${error.message}`, true),
    );
    this.child.stdin.on('error', (error) => {
      if (!this.#closed) onFailure(`could not write to native core: ${error.message}`, false);
    });
    this.child.on('close', (code, signal) => {
      this.#closed = true;
      clearTimeout(this.#killTimer);
      onClose(code, signal, this.#stderr);
    });
  }

  send(id: string, method: string, params: unknown): void {
    if (!this.#closed && !this.child.stdin.destroyed) {
      this.child.stdin.write(`${JSON.stringify({ version: 1, id, method, params })}\n`);
    }
  }

  /** EOF tells the native core to cancel its owned operations and complete cleanup. */
  endInput(): void {
    this.#closed = true;
    this.child.stdin.end();
  }

  /** End the RPC session after its owned operation has completed. */
  close(): void {
    this.endInput();
    // A completed native run has already cleaned up its provider and resources.
    this.#killTimer = setTimeout(() => this.child.kill('SIGKILL'), 5_000);
    this.#killTimer.unref();
  }

  terminate(): void {
    this.#closed = true;
    this.child.stdin.destroy();
    this.child.kill('SIGTERM');
    clearTimeout(this.#killTimer);
    this.#killTimer = setTimeout(() => this.child.kill('SIGKILL'), 1_000);
    this.#killTimer.unref();
  }
}
