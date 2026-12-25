import assert from 'node:assert/strict';
import { test } from 'node:test';
import { EventChannel } from '../src/event-channel.ts';
import type { RunResult } from '../src/types.ts';

const result: RunResult = {
  harness: 'claude',
  ok: true,
  text: '',
  exitCode: 0,
  signal: null,
  durationMs: 1,
  stderr: '',
};

test('replay retains insertion-time byte accounting when the caller mutates an event', async () => {
  const event = { type: 'text' as const, text: 'hello' };
  const channel = new EventChannel(Buffer.byteLength(JSON.stringify(event)));
  assert.equal(channel.push(event), true);
  event.text = 'x'.repeat(1000);
  const iterator = channel[Symbol.asyncIterator]();
  assert.deepEqual((await iterator.next()).value, event);
  assert.equal(channel.push({ type: 'text', text: 'hello' }), true);
  await iterator.return?.();
});

test('overflow reserves its diagnostic and exactly one final result beyond the replay budget', async () => {
  const channel = new EventChannel(1);
  const iterator = channel[Symbol.asyncIterator]();
  assert.equal(channel.push({ type: 'text', text: 'too large' }), false);
  channel.finish(result);
  channel.finish(result);
  const events = [];
  for await (const event of iterator) events.push(event);
  assert.deepEqual(
    events.map((event) => event.type),
    ['error', 'done'],
  );
  assert.equal(channel.overflowError?.kind, 'event_overflow');
});

test('detaching settles a pending read and discards future events', async () => {
  const channel = new EventChannel(1);
  const iterator = channel[Symbol.asyncIterator]();
  const pending = iterator.next();
  await assert.rejects(iterator.next(), /one pending/);
  await iterator.return?.();
  assert.equal((await pending).done, true);
  assert.equal(channel.push({ type: 'text', text: 'ignored' }), true);
  channel.finish(result);
  assert.equal((await iterator.next()).done, true);
  assert.throws(() => channel[Symbol.asyncIterator](), /single consumer/);
});

test('large replay preserves FIFO order and restores its byte budget during interleaved reads and writes', async () => {
  const event = (index: number) => ({ type: 'text' as const, text: String(index).padStart(5, '0') });
  const channel = new EventChannel(5000 * Buffer.byteLength(JSON.stringify(event(0))));
  for (let index = 0; index < 5000; index++) assert.equal(channel.push(event(index)), true);
  const iterator = channel[Symbol.asyncIterator]();
  for (let index = 0; index < 3000; index++) assert.deepEqual((await iterator.next()).value, event(index));
  for (let index = 5000; index < 8000; index++) assert.equal(channel.push(event(index)), true);
  channel.finish(result);
  for (let index = 3000; index < 8000; index++) assert.deepEqual((await iterator.next()).value, event(index));
  assert.deepEqual((await iterator.next()).value, { type: 'done', result });
  assert.equal((await iterator.next()).done, true);
});
