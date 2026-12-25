import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createClient as createPublishedClient } from 'local-harness-bridge';
import { createClient, type AgentEvent, type Harness, type RunSpec } from '../src/index.ts';

const coreBin =
  process.env.HBRIDGE_BIN ?? fileURLToPath(new URL('../../../core/target/debug/hbridge', import.meta.url));
const providerBin = fileURLToPath(new URL('./fixtures/fake-provider.sh', import.meta.url));
const bridge = createClient({ bin: coreBin });
function provider(harness: Harness, overrides: Partial<RunSpec> = {}): RunSpec {
  return {
    harness,
    prompt: 'Verify the Node SDK against the native core.',
    bin: providerBin,
    sandbox: false,
    env: { FAKE_FORMAT: harness },
    ...overrides,
  };
}

test('SDK requests native protocol information', async () => {
  const info = await bridge.request<{ version: number }>('protocol.info');
  assert.equal(info.version, 1);
});

test('typed configuration helpers run in the native core and retain live JS cancellation', async () => {
  assert.deepEqual(await bridge.loadSchema('{"type":"object"}'), { type: 'object' });
  const controller = new AbortController();
  const resolved = await bridge.resolveSpec(
    {
      defaults: { harness: 'claude', env: { ONE: '1' } },
      profiles: { review: { permission: 'read-only', env: { TWO: '2' } } },
    },
    'review',
    { prompt: 'Review the repo.', env: { THREE: '3' }, signal: controller.signal },
  );
  assert.deepEqual(resolved.env, { ONE: '1', TWO: '2', THREE: '3' });
  assert.equal(resolved.signal, controller.signal);
  assert.equal(resolved.harness, 'claude');
});

test('SDK uses actual native core for both providers in result-only mode', async () => {
  for (const harness of ['claude', 'codex'] as const) {
    const result = await bridge.runToCompletion(provider(harness));
    assert.equal(result.ok, true, JSON.stringify(result));
    assert.equal(result.text, 'native SDK verified');
    assert.equal(result.harness, harness);
    assert.equal(result.exitCode, 0);
  }
});

test('native streamed events conclude with the same owned final result', async () => {
  const job = bridge.run(provider('claude'));
  const events: AgentEvent[] = [];
  for await (const event of job) events.push(event);
  const result = await job.result;
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.equal(events[0]?.type, 'start');
  assert.ok(events.some((event) => event.type === 'text' && event.text === 'native SDK verified'));
  assert.deepEqual(events.at(-1), { type: 'done', result });
});

test('native core cancels its provider through the SDK RPC session', async () => {
  const job = bridge.run(provider('claude', { env: { FAKE_MODE: 'hang' } }));
  const iterator = job[Symbol.asyncIterator]();
  assert.equal((await iterator.next()).value?.type, 'start');
  job.abort();
  const result = await job.result;
  assert.equal(result.error?.kind, 'aborted');
  await iterator.return?.();
});

test('SDK runs reach the audit log with their label', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'hbridge-native-audit-'));
  const log = join(directory, 'audit.jsonl');
  const client = createPublishedClient({ bin: coreBin, env: { HBRIDGE_AUDIT_LOG: log } });
  try {
    const result = await client.runToCompletion(provider('claude', { label: 'client-a' }));
    assert.equal(result.ok, true, JSON.stringify(result));
    const rejected = await client.runToCompletion(provider('claude', { label: 'not a label' }));
    assert.equal(rejected.error?.kind, 'invalid_spec');
    const records = (await readFile(log, 'utf8'))
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line) as Record<string, unknown>);
    assert.deepEqual(
      records.map(({ label, outcome, cwd }) => ({ label, outcome, cwd })),
      [
        { label: 'client-a', outcome: 'ok', cwd: process.cwd() },
        { label: undefined, outcome: 'invalid_spec', cwd: process.cwd() },
      ],
    );
  } finally {
    await client.close();
    await rm(directory, { recursive: true, force: true });
  }
});

test('published SDK reuses and rotates the built native core for mixed operations', { timeout: 15_000 }, async () => {
  const directory = await mkdtemp(join(tmpdir(), 'hbridge-native-reuse-'));
  const wrapper = join(directory, 'core.sh');
  const starts = join(directory, 'starts');
  await writeFile(
    wrapper,
    '#!/bin/sh\nprintf "%s\\n" "$$" >> "$HBRIDGE_CORE_STARTS"\nexec "$HBRIDGE_NATIVE_CORE" "$@"\n',
    { mode: 0o755 },
  );
  const client = createPublishedClient({
    bin: wrapper,
    env: { HBRIDGE_NATIVE_CORE: coreBin, HBRIDGE_CORE_STARTS: starts },
    corePool: { concurrency: 1 },
  });
  try {
    for (const harness of ['claude', 'codex'] as const) {
      const result = await client.runToCompletion(provider(harness));
      assert.equal(result.ok, true, JSON.stringify(result));
      assert.equal(result.text, 'native SDK verified');
    }
    const streamed = client.run(provider('claude'));
    const events = [];
    for await (const event of streamed) events.push(event);
    assert.equal((await streamed.result).ok, true);
    assert.equal(events.at(-1)?.type, 'done');
    assert.equal((await readFile(starts, 'utf8')).trim().split('\n').length, 1);
    for (let index = 0; index < 129; index++) {
      assert.equal((await client.request<{ version: number }>('protocol.info')).version, 1);
    }
    assert.equal((await readFile(starts, 'utf8')).trim().split('\n').length, 2);
  } finally {
    await client.close();
    await rm(directory, { recursive: true, force: true });
  }
});

test('published SDK shuts down a reusable core after native cancellation and cleanup', {
  timeout: 15_000,
}, async () => {
  const client = createPublishedClient({ bin: coreBin, corePool: { concurrency: 1 }, cancelGraceMs: 10_000 });
  try {
    const job = client.run(provider('claude', { env: { FAKE_MODE: 'hang' } }));
    const iterator = job[Symbol.asyncIterator]();
    await iterator.next();
    const closing = client.close();
    assert.equal((await job.result).error?.kind, 'aborted');
    await closing;
    await iterator.return?.();
  } finally {
    await client.close();
  }
});

test('pooled native control requests keep their submission directory after cwd changes', {
  timeout: 15_000,
}, async () => {
  const origin = process.cwd();
  const directory = await mkdtemp(join(tmpdir(), 'hbridge-native-cwd-'));
  const client = createPublishedClient({ bin: coreBin, corePool: { concurrency: 1 } });
  try {
    await client.request('protocol.info');
    await writeFile(join(directory, 'schema.json'), '{"type":"string"}');
    process.chdir(directory);
    assert.deepEqual(await client.loadSchema('./schema.json'), { type: 'string' });
    process.chdir(origin);
    assert.equal((await client.request<{ version: number }>('protocol.info')).version, 1);
  } finally {
    process.chdir(origin);
    await client.close();
    await rm(directory, { recursive: true, force: true });
  }
});
