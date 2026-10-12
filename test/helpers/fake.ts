import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { AgentEvent, RunSpec } from '../../src/types.ts';

export const FAKE_BIN = fileURLToPath(new URL('./fake-harness.mjs', import.meta.url));
export const REPO_ROOT = fileURLToPath(new URL('../../', import.meta.url));
export const CLI_PATH = join(REPO_ROOT, 'src', 'cli.ts');

export function fakeSpec(fake: Record<string, string> = {}, overrides: Partial<RunSpec> = {}): RunSpec {
  return {
    harness: 'claude',
    prompt: 'hi',
    sandbox: false,
    bin: FAKE_BIN,
    env: { FAKE_MODE: 'ok', ...fake },
    ...overrides,
  };
}

export async function collect(agentRun: AsyncIterable<AgentEvent>): Promise<AgentEvent[]> {
  const events: AgentEvent[] = [];
  for await (const event of agentRun) events.push(event);
  return events;
}

/** Resolves with the first event matching `predicate`, leaving the rest of the stream to the caller. */
export async function firstEvent(
  agentRun: AsyncIterable<AgentEvent>,
  predicate: (event: AgentEvent) => boolean,
): Promise<AgentEvent> {
  const iterator = agentRun[Symbol.asyncIterator]();
  for (;;) {
    const next = await iterator.next();
    if (next.done) throw new Error('stream ended before the expected event');
    if (predicate(next.value)) return next.value;
  }
}

export function fakePids(event: AgentEvent): { leader: number; grandchild: number } {
  const raw = (event as { raw?: unknown }).raw as { type?: string; leader?: number; grandchild?: number } | undefined;
  if (raw?.type !== 'fake_pids' || raw.leader === undefined || raw.grandchild === undefined) {
    throw new Error(`not a fake_pids event: ${JSON.stringify(event)}`);
  }
  return { leader: raw.leader, grandchild: raw.grandchild };
}

export const isFakePids = (event: AgentEvent) =>
  event.type === 'unknown' && (event.raw as { type?: string })?.type === 'fake_pids';

export function isAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

// A killed process stays visible to kill(pid, 0) until it is reaped, so death is polled for rather than checked once.
export async function waitForDeath(pid: number, timeoutMs = 3000): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!isAlive(pid)) return true;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  return !isAlive(pid);
}

/** Kills a pid a failed test may have leaked, so one regression does not leave sleepers behind. */
export function reap(pid: number | undefined): void {
  if (pid === undefined) return;
  try {
    process.kill(pid, 'SIGKILL');
  } catch {
    // already gone
  }
}

export async function withTempDir<T>(body: (dir: string) => Promise<T>): Promise<T> {
  const dir = await mkdtemp(join(tmpdir(), 'llmb-test-'));
  try {
    return await body(dir);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
