import type { RpcConnection, RpcConnector } from './transport.ts';

export class CoreError extends Error {
  readonly kind: string;
  constructor(kind: string, message: string) {
    super(message);
    this.name = 'CoreError';
    this.kind = kind;
  }
}

interface RequestOptions {
  transport: RpcConnector;
  timeoutMs: number;
}

/** Owns the timeout, transport, and settlement for one control request. */
export function requestControl<T>(
  method: string,
  params: Record<string, unknown>,
  options: RequestOptions,
): Promise<T> {
  const { transport: transportOptions, timeoutMs: requestTimeoutMs } = options;
  if (typeof method !== 'string' || method.length === 0 || method === 'run' || method === 'cancel') {
    return Promise.reject(new TypeError('request requires a control method; use run() for agent execution'));
  }
  return new Promise<T>((resolveResult, reject) => {
    let finished = false;
    let connection: RpcConnection | undefined;
    const timer = setTimeout(() => {
      connection?.terminate();
      settle(new CoreError('timeout', `native core request timed out after ${requestTimeoutMs} ms`));
    }, requestTimeoutMs);
    timer.unref();
    const settle = (error?: Error, value?: unknown) => {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      connection?.close();
      if (error) reject(error);
      else resolveResult(value as T);
    };
    try {
      connection = transportOptions.open(process.cwd(), {
        onMessage: (message) => {
          if (message.id !== '1') return;
          if (message.error) settle(new CoreError(message.error.kind, message.error.message));
          else if ('result' in message) settle(undefined, message.result);
          else settle(new CoreError('agent', 'native core returned an invalid control response'));
        },
        onFailure: (message, spawnFailure) => settle(new CoreError(spawnFailure ? 'spawn' : 'agent', message)),
        onClose: (_code, _signal, stderr) => {
          if (!finished)
            settle(new CoreError('agent', `native core exited without a response${stderr ? `: ${stderr}` : ''}`));
        },
      });
      connection.send('1', method, params);
    } catch (error) {
      connection?.terminate();
      settle(error instanceof Error ? error : new Error(String(error)));
    }
  });
}
