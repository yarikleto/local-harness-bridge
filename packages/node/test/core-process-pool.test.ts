import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { CoreError, createClient, type ClientOptions, type RunSpec } from '../src/index.ts';

const bin = fileURLToPath(new URL('./fixtures/fake-core.mjs', import.meta.url));
const spec: RunSpec = { harness: 'claude', prompt: 'hello', sandbox: false };

async function fixture(t: TestContext, options: ClientOptions = {}) {
  const directory = await mkdtemp(join(tmpdir(), 'hbridge-core-pool-'));
  const starts = join(directory, 'starts');
  const requests = join(directory, 'requests');
  const client = createClient({
    bin,
    cancelGraceMs: 50,
    corePool: { concurrency: 1 },
    ...options,
    env: { FAKE_CORE_START_LOG: starts, FAKE_CORE_LOG: requests, ...options.env },
  });
  t.after(async () => {
    await client.close();
    await rm(directory, { recursive: true, force: true });
  });
  const processIds = async () => (await readFile(starts, 'utf8')).trim().split('\n');
  return { client, processIds, requests };
}

test('pooled runs and controls reuse a process with distinct version 1 ids', { timeout: 5000 }, async (t) => {
  const { client, processIds, requests } = await fixture(t);
  assert.equal((await client.runToCompletion(spec)).text, 'hello');
  assert.deepEqual(await client.request('protocol.info'), { method: 'protocol.info', params: {} });
  const job = client.run({ ...spec, eventBufferBytes: 1000 });
  const events = [];
  for await (const event of job) events.push(event);
  assert.equal((await job.result).ok, true);
  assert.equal(events.at(-1)?.type, 'done');
  assert.equal((await processIds()).length, 1);
  const records: unknown[] = (await readFile(requests, 'utf8'))
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line));
  const ids = records.map((record) => {
    assert.ok(typeof record === 'object' && record !== null && 'id' in record);
    return record.id;
  });
  assert.equal(new Set(ids).size, 3);
  const result = await job.result;
  assert.ok(
    typeof result.structured === 'object' && result.structured !== null && 'eventBufferBytes' in result.structured,
  );
  assert.equal(result.structured.eventBufferBytes, 1000);
});

test('admission bounds active processes and waiting requests, and queued aborts never spawn', {
  timeout: 5000,
}, async (t) => {
  const { client, processIds } = await fixture(t, { corePool: { concurrency: 1, maxQueued: 1 } });
  const running = client.run({ ...spec, prompt: 'hold' });
  const iterator = running[Symbol.asyncIterator]();
  await iterator.next();
  const queued = client.run(spec);
  await Promise.resolve();
  await assert.rejects(client.request('protocol.info'), (error: unknown) => {
    assert.ok(error instanceof CoreError);
    assert.match(error.message, /queue is full/);
    return true;
  });
  queued.abort();
  assert.equal((await queued.result).error?.kind, 'aborted');
  const next = client.request('protocol.info');
  running.abort();
  assert.equal((await running.result).error?.kind, 'aborted');
  await iterator.return?.();
  await next;
  assert.equal((await processIds()).length, 1);
});

test('queue rejection settles agent results and zero waiting capacity rejects immediately', {
  timeout: 5000,
}, async (t) => {
  const { client } = await fixture(t, { corePool: { concurrency: 1, maxQueued: 0 } });
  const running = client.run({ ...spec, prompt: 'hold' });
  const iterator = running[Symbol.asyncIterator]();
  await iterator.next();
  const rejected = await client.runToCompletion(spec);
  assert.equal(rejected.ok, false);
  assert.match(rejected.error?.message ?? '', /queue is full/);
  running.abort();
  await running.result;
  await iterator.return?.();
});

test('queued requests snapshot params and time out without occupying a worker', { timeout: 5000 }, async (t) => {
  const { client, processIds } = await fixture(t, { requestTimeoutMs: 30 });
  const running = client.run({ ...spec, prompt: 'hold' });
  const iterator = running[Symbol.asyncIterator]();
  await iterator.next();
  await assert.rejects(
    client.request('protocol.info'),
    (error: unknown) => error instanceof CoreError && error.kind === 'timeout',
  );
  const params = { repo: 'before' };
  const next = client.request('worktree.list', params);
  params.repo = 'after';
  running.abort();
  await running.result;
  await iterator.return?.();
  assert.deepEqual(await next, { method: 'worktree.list', params: { repo: 'before' } });
  assert.equal((await processIds()).length, 1);
});

test('forced cancellation of one worker preserves another worker and its successful result', {
  timeout: 5000,
}, async (t) => {
  const { client } = await fixture(t, { corePool: { concurrency: 2 } });
  const hanging = client.run({ ...spec, prompt: 'ignore-cancel' });
  const iterator = hanging[Symbol.asyncIterator]();
  await iterator.next();
  const other = client.runToCompletion({ ...spec, prompt: 'delay' });
  hanging.abort();
  assert.equal((await hanging.result).error?.kind, 'aborted');
  assert.equal((await other).ok, true);
  await iterator.return?.();
  await client.request('protocol.info');
});

test('a worker crash fails its operation and a later request starts a replacement', { timeout: 5000 }, async (t) => {
  const { client, processIds } = await fixture(t);
  const failed = await client.runToCompletion({ ...spec, prompt: 'exit-worker' });
  assert.equal(failed.exitCode, 23);
  assert.equal(failed.stderr, 'core crashed');
  await client.request('protocol.info');
  assert.equal((await processIds()).length, 2);
});

test('idle retirement and protocol capacity recycle processes', { timeout: 5000 }, async (t) => {
  const idle = await fixture(t, { corePool: { concurrency: 1, idleTimeoutMs: 20 } });
  await idle.client.request('protocol.info');
  await delay(100);
  await idle.client.request('protocol.info');
  assert.equal((await idle.processIds()).length, 2);

  const rotating = await fixture(t);
  for (let index = 0; index < 129; index++) await rotating.client.request('protocol.info');
  assert.equal((await rotating.processIds()).length, 2);
});

test('client shutdown cancels active work, rejects queued work, and is idempotent', { timeout: 5000 }, async (t) => {
  const { client } = await fixture(t);
  const running = client.run({ ...spec, prompt: 'hold' });
  const iterator = running[Symbol.asyncIterator]();
  await iterator.next();
  const queued = client.runToCompletion(spec);
  await Promise.resolve();
  const closing = client.close();
  assert.equal(client.close(), closing);
  assert.equal((await queued).ok, false);
  assert.equal((await running.result).error?.kind, 'aborted');
  await closing;
  await iterator.return?.();
  await assert.rejects(client.request('protocol.info'), /client is closed/);
  assert.equal((await client.runToCompletion(spec)).ok, false);
});

test('invalid core pool limits fail before any process starts', () => {
  for (const corePool of [
    { concurrency: 0 },
    { concurrency: 1, maxQueued: -1 },
    { concurrency: 1, idleTimeoutMs: 0 },
    { concurrency: 1, maxQueued: Infinity },
    { concurrency: 1, maxQueuedBytes: 0 },
  ]) {
    assert.throws(() => createClient({ bin, corePool }), RangeError);
  }
});

test('shutdown allows active controls to complete and bounds a stalled worker exit', { timeout: 5000 }, async (t) => {
  // Long enough for the fixture process to start on a busy machine; the stalled half checks the bound.
  const graceful = await fixture(t, { cancelGraceMs: 4_000 });
  const request = graceful.client.request('protocol.info');
  const closing = graceful.client.close();
  assert.deepEqual(await request, { method: 'protocol.info', params: {} });
  await closing;

  const stalled = await fixture(t, { env: { FAKE_CORE_MODE: 'ignore-cancel' } });
  const job = stalled.client.run(spec);
  const iterator = job[Symbol.asyncIterator]();
  await iterator.next();
  await stalled.client.close();
  assert.equal((await job.result).ok, false);
  await iterator.return?.();
});

test('the waiting byte limit accounts for UTF-8 frames and rejection frees admission', { timeout: 5000 }, async (t) => {
  const { client } = await fixture(t, { corePool: { concurrency: 1, maxQueued: 1, maxQueuedBytes: 256 } });
  const running = client.run({ ...spec, prompt: 'hold' });
  const iterator = running[Symbol.asyncIterator]();
  await iterator.next();
  await assert.rejects(client.request('large', { value: '🦀'.repeat(100) }), /maxQueuedBytes/);
  const next = client.request('protocol.info');
  running.abort();
  await running.result;
  await iterator.return?.();
  await next;
});

test('result-only scheduled runs retain concurrency and cancellation without replay', { timeout: 5000 }, async (t) => {
  const { client } = await fixture(t, { env: { FAKE_CORE_MODE: 'flood' } });
  const pool = client.createPool({ concurrency: 1 });
  const first = pool.runToCompletion({ ...spec, eventBufferBytes: 1 });
  const controller = new AbortController();
  const queued = pool.runToCompletion({ ...spec, signal: controller.signal });
  assert.equal(pool.queued, 1);
  controller.abort();
  assert.equal((await queued).error?.kind, 'aborted');
  assert.equal((await first).ok, true);
  assert.equal(pool.active, 0);
});
