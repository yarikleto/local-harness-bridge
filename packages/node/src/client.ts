import { resolve } from 'node:path';
import { createControls, type Controls } from './controls.ts';
import { requestControl } from './control-request.ts';
import { CoreProcessPool, type CorePoolOptions } from './core-process-pool.ts';
import { startRun } from './run-session.ts';
import { createPoolWithStarter, type Pool, type PoolOptions } from './pool.ts';
import { snapshotRunSpec, type RunSnapshot } from './run-snapshot.ts';
import type { TransportOptions } from './transport.ts';
import type { AgentEvent, RunResult, RunSpec } from './types.ts';

export interface AgentRun extends AsyncIterable<AgentEvent> {
  readonly result: Promise<RunResult>;
  abort(): void;
}

export interface ClientOptions {
  /** Native core executable; defaults to HBRIDGE_BIN, then hbridge on PATH. */
  bin?: string;
  /** Environment overrides for the native core process. RunSpec.env controls the provider. */
  env?: NodeJS.ProcessEnv;
  /** Maximum size of a JSONL response envelope; defaults to 16 MiB. */
  maxResponseBytes?: number;
  /** Time allowed for native cancellation/cleanup before forced termination; defaults to 120 seconds. */
  cancelGraceMs?: number;
  /** Timeout for control requests; defaults to 120 seconds. RunSpec.timeoutMs governs provider runs. */
  requestTimeoutMs?: number;
  /** Opt into bounded, reusable native processes for server workloads. Call client.close() at shutdown. */
  corePool?: CorePoolOptions;
}

export interface Client extends Controls {
  run(spec: RunSpec): AgentRun;
  runToCompletion(spec: RunSpec): Promise<RunResult>;
  createPool(options: PoolOptions): Pool;
  /** Version 1 control RPC, e.g. doctor, worktree.add/list/remove/prune, config.*, docker.gc. */
  request<T = unknown>(method: string, params?: Record<string, unknown>): Promise<T>;
  /** Stop admission, cancel owned operations, and await native process cleanup and exit. Idempotent. */
  close(): Promise<void>;
}

export type { CorePoolOptions } from './core-process-pool.ts';

export { CoreError } from './control-request.ts';

export function createClient(options: ClientOptions = {}): Client {
  const configuredBin = options.bin ?? process.env.HBRIDGE_BIN ?? 'hbridge';
  if (typeof configuredBin !== 'string' || configuredBin.length === 0)
    throw new TypeError('bin must be a non-empty string');
  const transportOptions: TransportOptions = {
    bin: configuredBin.includes('/') || configuredBin.includes('\\') ? resolve(configuredBin) : configuredBin,
    env: { ...process.env, ...options.env },
    maxResponseBytes: positiveInteger(options.maxResponseBytes ?? 16 * 1024 * 1024, 'maxResponseBytes'),
  };
  const cancelGraceMs = positiveInteger(options.cancelGraceMs ?? 120_000, 'cancelGraceMs');
  const requestTimeoutMs = positiveInteger(options.requestTimeoutMs ?? 120_000, 'requestTimeoutMs');
  const transport = new CoreProcessPool(transportOptions, cancelGraceMs, options.corePool);

  const start = (snapshot: RunSnapshot) => startRun(snapshot, { transport, cancelGraceMs, delivery: 'events' });
  const startResult = (snapshot: RunSnapshot) => startRun(snapshot, { transport, cancelGraceMs, delivery: 'result' });

  const api: Omit<Client, keyof Controls> = {
    run: (spec) => start(snapshotRunSpec(spec)),
    runToCompletion: (spec) => startResult(snapshotRunSpec(spec)).result,
    createPool: (poolOptions) => createPoolWithStarter(poolOptions, { events: start, result: startResult }),
    request<T>(method: string, params: Record<string, unknown> = {}): Promise<T> {
      return requestControl<T>(method, params, { transport, timeoutMs: requestTimeoutMs });
    },
    close: () => transport.close(),
  };
  return Object.assign(api, createControls(api));
}

function positiveInteger(value: number, name: string): number {
  if (!Number.isSafeInteger(value) || value <= 0 || value > 2 ** 31 - 1)
    throw new RangeError(`${name} must be a positive integer at most 2147483647`);
  return value;
}
