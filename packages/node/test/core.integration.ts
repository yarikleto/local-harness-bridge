import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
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
