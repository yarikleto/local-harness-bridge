import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { getEventListeners } from 'node:events';
import {
  CoreError,
  ConfigError,
  WorktreeError,
  DockerCleanupError,
  configPaths,
  createClient,
  isSuccessfulResult,
  type AgentEvent,
  type RunSpec,
} from '../src/index.ts';

const bin = fileURLToPath(new URL('./fixtures/fake-core.mjs', import.meta.url));
const spec: RunSpec = { harness: 'claude', prompt: 'hello', sandbox: false };
const client = (mode = 'normal') => createClient({ bin, env: { FAKE_CORE_MODE: mode }, cancelGraceMs: 50 });
async function collect(events: AsyncIterable<AgentEvent>): Promise<AgentEvent[]> {
  const all: AgentEvent[] = [];
  for await (const event of events) all.push(event);
  return all;
}

test('native transport preserves streaming, split UTF-8 records, and final result', async () => {
  const job = client().run(spec);
  const events = await collect(job);
  assert.deepEqual(
    events.map((event) => event.type),
    ['start', 'text', 'done'],
  );
  assert.equal((events[1] as { text: string }).text, 'Привет 🦀');
  const result = await job.result;
  assert.equal(result.text, 'hello');
  assert.ok(isSuccessfulResult(result));
  assert.equal((result.structured as RunSpec).cwd, process.cwd());
});

test('result-only execution disables native streaming and avoids replay storage', async () => {
  const result = await client('flood').runToCompletion({ ...spec, eventBufferBytes: 1 });
  assert.equal(result.ok, true);
});

test('abort sends run-id cancellation over the still-open native RPC session', async () => {
  const job = client('wait').run(spec);
  const iterator = job[Symbol.asyncIterator]();
  assert.equal((await iterator.next()).value?.type, 'start');
  job.abort();
  const result = await job.result;
  assert.equal(result.error?.kind, 'aborted');
  await iterator.return?.();
});

test('AbortSignal cancellation reaches the native core', async () => {
  const controller = new AbortController();
  const job = client('wait').run({ ...spec, signal: controller.signal });
  const iterator = job[Symbol.asyncIterator]();
  await iterator.next();
  controller.abort();
  assert.equal((await job.result).error?.kind, 'aborted');
  await iterator.return?.();
});

test('pre-aborted and invalid specs do not require a native executable', async () => {
  const noCore = createClient({ bin: '/missing/native/hbridge' });
  assert.equal((await noCore.runToCompletion({ ...spec, signal: AbortSignal.abort() })).error?.kind, 'aborted');
  assert.equal((await noCore.runToCompletion({ ...spec, schema: { broken: undefined } })).error?.kind, 'invalid_spec');
  assert.equal((await noCore.runToCompletion({ ...spec, signal: {} as AbortSignal })).error?.kind, 'invalid_spec');
  assert.equal((await noCore.runToCompletion(spec)).error?.kind, 'spawn');
});

test('native error envelopes become ordinary failed RunResults', async () => {
  const result = await client('rpc-error').runToCompletion(spec);
  assert.equal(result.ok, false);
  assert.equal(result.error?.kind, 'invalid_spec');
});

test('core crash preserves process facts and stderr', async () => {
  const result = await client('exit').runToCompletion(spec);
  assert.equal(result.error?.kind, 'agent');
  assert.equal(result.exitCode, 23);
  assert.equal(result.stderr, 'core crashed');
});

test('invalid protocol and oversized native envelopes fail with bounded cancellation', async () => {
  for (const mode of ['malformed', 'oversize']) {
    const native = createClient({ bin, env: { FAKE_CORE_MODE: mode }, maxResponseBytes: 1024, cancelGraceMs: 50 });
    const result = await native.runToCompletion(spec);
    assert.equal(result.error?.kind, 'agent');
    assert.match(result.error!.message, mode === 'malformed' ? /invalid JSON/ : /maxResponseBytes/);
  }
});

test('a consumer that falls behind cancels execution and still receives the final error event', async () => {
  const job = client('flood').run({ ...spec, eventBufferBytes: 150 });
  const iterator = job[Symbol.asyncIterator]();
  assert.equal((await job.result).error?.kind, 'event_overflow');
  const events = [];
  for (let next = await iterator.next(); !next.done; next = await iterator.next()) events.push(next.value);
  assert.equal(events.at(-2)?.type, 'error');
  assert.equal(events.at(-1)?.type, 'done');
});

test('awaiting only the result succeeds however many events went unread', async () => {
  const job = client('flood-finish').run({ ...spec, eventBufferBytes: 150 });
  assert.equal((await job.result).ok, true);
  const events = await collect(job);
  assert.deepEqual(
    events.map((event) => event.type),
    ['error', 'done'],
  );
});

test('control requests return typed values and native errors', async () => {
  const native = client();
  assert.deepEqual(await native.request('worktree.list', { repo: '/tmp/repo' }), {
    method: 'worktree.list',
    params: { repo: '/tmp/repo' },
  });
  await assert.rejects(
    native.request('fail'),
    (error: unknown) => error instanceof CoreError && error.kind === 'invalid_spec',
  );
  await assert.rejects(native.request('run'), /control method/);
});

test('pool limits concurrency, snapshots queued specs, and skips queued cancellation', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'hbridge-sdk-'));
  try {
    const log = join(directory, 'rpc.jsonl');
    const native = createClient({ bin, env: { FAKE_CORE_LOG: log }, cancelGraceMs: 1000 });
    const pool = native.createPool({ concurrency: 1 });
    const first = pool.run({ ...spec, prompt: 'hold' });
    const queuedSpec = {
      ...spec,
      prompt: 'queued',
      env: { OWNED: 'before' },
      schema: { type: 'object', properties: { x: { type: 'string' } } },
    };
    const second = pool.run(queuedSpec);
    const third = pool.run(spec);
    assert.equal(pool.active, 1);
    assert.equal(pool.queued, 2);
    queuedSpec.env.OWNED = 'after';
    queuedSpec.schema.properties.x.type = 'number';
    third.abort();
    assert.equal((await third.result).error?.kind, 'aborted');
    const iterator = first[Symbol.asyncIterator]();
    await iterator.next();
    first.abort();
    await first.result;
    await iterator.return?.();
    const result = await second.result;
    assert.equal(pool.active, 0);
    const owned = result.structured as RunSpec;
    assert.equal(owned.env?.OWNED, 'before');
    assert.deepEqual(owned.schema, { type: 'object', properties: { x: { type: 'string' } } });
    const requests = (await readFile(log, 'utf8'))
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line) as { method: string });
    assert.equal(requests.filter((request) => request.method === 'run').length, 2);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test('invalid pool limits and transport options fail immediately', () => {
  assert.throws(() => client().createPool({ concurrency: 0 }), RangeError);
  assert.throws(() => client().createPool({ concurrency: 1, perHarness: { claude: -1 } }), RangeError);
  assert.throws(() => createClient({ maxResponseBytes: Infinity }), RangeError);
});

test('typed control helpers send native methods and preserve public error classes', async () => {
  const native = client();
  const reports = (await native.doctor(['codex'], false)) as unknown as {
    method: string;
    params: Record<string, unknown>;
  };
  // Runs without a `cwd` use the current directory, so the diagnostics must look at the same project.
  assert.deepEqual(reports, {
    method: 'doctor',
    params: { harnesses: ['codex'], sandbox: false, cwd: process.cwd() },
  });
  const project = (await native.doctorDocker({ kind: 'docker' }, ['claude'], '/tmp/project')) as unknown;
  assert.deepEqual(project, {
    method: 'doctor',
    params: { harnesses: ['claude'], sandbox: { kind: 'docker' }, cwd: '/tmp/project' },
  });
  const added = (await native.createWorktree('/tmp/repo', { branch: 'feature' })) as unknown as {
    method: string;
    params: Record<string, unknown>;
  };
  assert.deepEqual(added, { method: 'worktree.add', params: { repo: '/tmp/repo', options: { branch: 'feature' } } });
  await assert.rejects(native.listWorktrees('fail'), WorktreeError);
  await assert.rejects(native.loadSchema('fail'), ConfigError);
  assert.deepEqual(configPaths('/tmp/project', { XDG_CONFIG_HOME: '/tmp/config', LLMB_CONFIG: 'local.json' }), [
    '/tmp/config/llm-bridge/config.json',
    '/tmp/project/local.json',
  ]);
});

test('Docker cleanup helper preserves confirmed partial native outcomes', async () => {
  await assert.rejects(client('docker-partial').collectOrphanContainers(), (error: unknown) => {
    if (!(error instanceof DockerCleanupError)) return false;
    assert.deepEqual(error.removed, ['removed']);
    assert.deepEqual(error.failures, [{ status: 'failed', name: 'stuck', message: 'daemon timeout' }]);
    return true;
  });
});

test('pool admits another harness past a capped queue and frees slots before resolving results', async () => {
  const pool = client('wait').createPool({ concurrency: 3, perHarness: { claude: 1, codex: 1 } });
  const first = pool.run(spec);
  const blocked = pool.run(spec);
  const other = pool.run({ ...spec, harness: 'codex' });
  assert.equal(pool.active, 2);
  assert.equal(pool.queued, 1);
  const events = first[Symbol.asyncIterator]();
  try {
    await events.next();
    first.abort();
    await first.result;
    assert.equal(pool.active, 2);
    assert.equal(pool.queued, 0);
  } finally {
    first.abort();
    blocked.abort();
    other.abort();
    await Promise.all([first.result, blocked.result, other.result]);
    await events.return?.();
  }
  assert.equal(pool.active, 0);
});

test('pool detaches queued cancellation listeners on cancellation and admission', async () => {
  const pool = client('wait').createPool({ concurrency: 1 });
  const shutdown = new AbortController();
  const first = pool.run(spec);
  const cancelled = pool.run({ ...spec, signal: shutdown.signal });
  const admitted = pool.run({ ...spec, signal: shutdown.signal });
  try {
    assert.equal(getEventListeners(shutdown.signal, 'abort').length, 2);
    cancelled.abort();
    await cancelled.result;
    assert.equal(getEventListeners(shutdown.signal, 'abort').length, 1);
    first.abort();
    await first.result;
    assert.equal(getEventListeners(shutdown.signal, 'abort').length, 0);
    shutdown.abort();
    assert.equal((await admitted.result).error?.kind, 'aborted');
  } finally {
    first.abort();
    cancelled.abort();
    admitted.abort();
    await Promise.all([first.result, cancelled.result, admitted.result]);
  }
  assert.equal(pool.active, 0);
  assert.equal(pool.queued, 0);
});
