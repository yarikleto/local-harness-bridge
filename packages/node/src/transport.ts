import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';

import { RpcDecoder, type RpcMessage } from './rpc-decoder.ts';

export type { RpcMessage } from './rpc-decoder.ts';

// Retain diagnostic characters, independent of the response frame byte budget.
const STDERR_TAIL_CHARACTERS = 32 * 1024;
// Completed sessions have already cleaned up; these delays bound process shutdown in milliseconds.
const COMPLETION_EXIT_GRACE_MS = 5_000;
const TERMINATION_KILL_GRACE_MS = 1_000;

export interface TransportOptions {
  bin: string;
  env: NodeJS.ProcessEnv;
  maxResponseBytes: number;
}

export interface RpcConnection {
  readonly started: boolean;
  send(id: string, method: string, params: unknown): void;
  endInput(): void;
  close(): void;
  terminate(): void;
}

export interface RpcCallbacks {
  onMessage(message: RpcMessage): void;
  onFailure(message: string, spawnFailure: boolean): void;
  onClose(code: number | null, signal: NodeJS.Signals | null, stderr: string): void;
}

export interface RpcConnector {
  open(cwd: string, callbacks: RpcCallbacks): RpcConnection;
  close(): Promise<void>;
}

/** An independent native core process. No provider parsing or execution lives in this SDK. */
export class RpcTransport implements RpcConnection {
  readonly started = true;
  readonly child: ChildProcessWithoutNullStreams;
  #stderr = '';
  #closed = false;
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
      this.#stderr = (this.#stderr + chunk).slice(-STDERR_TAIL_CHARACTERS);
    });
    const decoder = new RpcDecoder({
      maxResponseBytes: options.maxResponseBytes,
      onMessage,
      onFailure: (message) => onFailure(message, false),
    });
    this.child.stdout.on('data', (chunk: Buffer) => decoder.write(chunk));
    this.child.stdout.on('end', () => decoder.end());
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
    this.writeFrame(`${JSON.stringify({ version: 1, id, method, params })}\n`);
  }

  writeFrame(frame: string): void {
    if (!this.#closed && !this.child.stdin.destroyed) {
      this.child.stdin.write(frame);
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
    this.#killAfter(COMPLETION_EXIT_GRACE_MS);
  }

  terminate(): void {
    this.#closed = true;
    this.child.stdin.destroy();
    this.child.kill('SIGTERM');
    this.#killAfter(TERMINATION_KILL_GRACE_MS);
  }

  #killAfter(delayMs: number): void {
    clearTimeout(this.#killTimer);
    this.#killTimer = setTimeout(() => this.child.kill('SIGKILL'), delayMs);
    this.#killTimer.unref();
  }
}
