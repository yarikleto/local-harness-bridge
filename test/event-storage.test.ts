import assert from 'node:assert/strict';
import { it } from 'node:test';
import { EventChannel, DEFAULT_EVENT_BUFFER_BYTES } from '../src/event-channel.ts';
import { run, runToCompletion } from '../src/runner.ts';
import type { AgentEvent, RunResult } from '../src/types.ts';
import { collect, fakeSpec } from './helpers/fake.ts';

async function drainEvents(events: AsyncIterable<AgentEvent>): Promise<AgentEvent[]> {
  const retained: AgentEvent[] = [];
  for await (const event of events) retained.push(event);
  return retained;
}

const done: RunResult = { harness: 'claude', ok: true, text: '', durationMs: 0, exitCode: 0, signal: null, stderr: '' };
const text: AgentEvent = { type: 'text', text: '🧩' };
const bytes = Buffer.byteLength(JSON.stringify(text), 'utf8');

it('counts UTF-8 JSON bytes exactly, reclaims consumed bytes, and preserves bounded late replay', async () => {
  const channel = new EventChannel(bytes);
  assert.equal(channel.push(text), true);
  const iterator = channel[Symbol.asyncIterator]();
  assert.deepEqual((await iterator.next()).value, text);
  assert.equal(channel.push(text), true);
  channel.finish(done);
  assert.deepEqual((await iterator.next()).value, text);
  assert.equal((await iterator.next()).value?.type, 'done');
  assert.equal((await iterator.next()).done, true);

  const overflow = new EventChannel(bytes - 1);
  assert.equal(overflow.push(text), false);
  overflow.finish(done);
  const events = await drainEvents(overflow);
  assert.deepEqual(
    events.map((event) => event.type),
    ['error', 'done'],
  );
  assert.equal(overflow.overflowError?.kind, 'event_overflow');
});

it('bounds queued bytes for a slow consumer and reserves final publication', async () => {
  const channel = new EventChannel(bytes * 2);
  const iterator = channel[Symbol.asyncIterator]();
  const waiting = iterator.next();
  assert.equal(channel.push(text), true);
  await waiting;
  assert.equal(channel.push(text), true);
  assert.equal(channel.push(text), true);
  assert.equal(channel.push(text), false);
  assert.equal(channel.push(text), false);
  channel.finish(done);
  const events = await drainEvents(iterator);
  assert.deepEqual(
    events.map((event) => event.type),
    ['text', 'text', 'error', 'done'],
  );
});

it('closing an iterator clears replay, completes pending reads, and prevents a second consumer', async () => {
  const channel = new EventChannel(bytes);
  const iterator = channel[Symbol.asyncIterator]();
  assert.throws(() => channel[Symbol.asyncIterator](), /single consumer/);
  const pending = iterator.next();
  await assert.rejects(iterator.next(), /one pending/);
  await iterator.return!();
  assert.equal((await pending).done, true);
  assert.equal(channel.push({ type: 'text', text: 'x'.repeat(bytes * 10) }), true);
  assert.equal(channel.overflowError, undefined);
  channel.finish(done);
  assert.equal((await iterator.next()).done, true);
});

it('the finite default retains a legitimate multibyte payload larger than 1 MiB', async () => {
  const channel = new EventChannel();
  assert.equal(channel.budget, DEFAULT_EVENT_BUFFER_BYTES);
  const large: AgentEvent = { type: 'tool_result', id: 't', output: '🧩'.repeat(300000), isError: false };
  assert.ok(Buffer.byteLength(JSON.stringify(large)) > 1024 * 1024);
  assert.equal(channel.push(large), true);
  channel.finish(done);
  assert.deepEqual(
    (await drainEvents(channel)).map((event) => event.type),
    ['tool_result', 'done'],
  );
});

it('unconsumed volume exceeds the finite default with exactly one diagnostic and final result', async () => {
  const agentRun = run(fakeSpec({ FAKE_MODE: 'volume', FAKE_RECORDS: '12000' }, { requireSubscription: false }));
  const result = await agentRun.result;
  assert.equal(result.ok, false);
  assert.equal(result.error?.kind, 'event_overflow');
  const events = await collect(agentRun);
  const replayBytes = events
    .filter((event) => event.type !== 'done' && event.type !== 'error')
    .reduce((sum, event) => sum + Buffer.byteLength(JSON.stringify(event)), 0);
  assert.ok(replayBytes <= DEFAULT_EVENT_BUFFER_BYTES);
  assert.equal(events.filter((event) => event.type === 'error').length, 1);
  assert.equal(events.filter((event) => event.type === 'done').length, 1);
  assert.equal((events.at(-1) as Extract<AgentEvent, { type: 'done' }>).result, result);
});

it('closing after partial consumption continues execution, parsing and final result tracking', async () => {
  const agentRun = run(
    fakeSpec(
      { FAKE_MODE: 'volume', FAKE_RECORDS: '1000', FAKE_VOLUME_DELAY_MS: '100' },
      { requireSubscription: false, eventBufferBytes: 4096 },
    ),
  );
  const iterator = agentRun[Symbol.asyncIterator]();
  assert.equal((await iterator.next()).value?.type, 'start');
  await iterator.return!();
  const result = await agentRun.result;
  assert.equal(result.ok, true, result.error?.message ?? '');
  assert.equal(result.text, 'volume complete');
  assert.equal(result.usage?.outputTokens, 1);
  assert.equal((await iterator.next()).done, true);
  assert.throws(() => agentRun[Symbol.asyncIterator](), /single consumer/);
});

it('custom finite replay budget preserves all events on a completed run', async () => {
  const agentRun = run(
    fakeSpec(
      { FAKE_MODE: 'volume', FAKE_RECORDS: '100' },
      { requireSubscription: false, eventBufferBytes: 256 * 1024 },
    ),
  );
  assert.equal((await agentRun.result).ok, true);
  const events = await collect(agentRun);
  assert.equal(events.filter((event) => event.type === 'unknown').length, 100);
  assert.equal(events.at(-1)?.type, 'done');
});

it('rejects invalid byte budgets through the never-reject result contract', async () => {
  for (const eventBufferBytes of [0, -1, 1.2, Infinity, NaN, Number.MAX_SAFE_INTEGER + 1]) {
    const result = await runToCompletion(fakeSpec({}, { eventBufferBytes }));
    assert.equal(result.error?.kind, 'invalid_spec');
    assert.match(result.error!.message, /eventBufferBytes/);
  }
});

it('unserializable extension events fail replay accounting without throwing or losing completion', async () => {
  const channel = new EventChannel();
  assert.equal(channel.push({ type: 'unknown', raw: { extension: 1n } }), false);
  assert.equal(channel.overflowError?.kind, 'event_overflow');
  channel.finish(done);
  assert.deepEqual(
    (await drainEvents(channel)).map((event) => event.type),
    ['error', 'done'],
  );
});

it('iterator closure leaves billing enforcement active', async () => {
  const agentRun = run(fakeSpec({ FAKE_MODE: 'api-key' }, { eventBufferBytes: 1, timeoutMs: 2000 }));
  await agentRun[Symbol.asyncIterator]().return!();
  const result = await agentRun.result;
  assert.equal(result.error?.kind, 'billing');
});

it('overflow while reporting a primary spawn failure preserves that failure', async () => {
  const agentRun = run(
    fakeSpec({}, { bin: '/nonexistent/llmb-storage-test', requireSubscription: false, eventBufferBytes: 1 }),
  );
  const result = await agentRun.result;
  assert.equal(result.error?.kind, 'spawn');
  const events = await collect(agentRun);
  assert.deepEqual(
    events.map((event) => event.type),
    ['error', 'done'],
  );
  assert.equal((events[0] as Extract<AgentEvent, { type: 'error' }>).error.kind, 'event_overflow');
  assert.equal((events[1] as Extract<AgentEvent, { type: 'done' }>).result, result);
});
