import assert from 'node:assert/strict';
import { test } from 'node:test';
import { RpcDecoder, type RpcMessage } from '../src/rpc-decoder.ts';

function capture(maxResponseBytes: number) {
  const messages: RpcMessage[] = [];
  const failures: string[] = [];
  const decoder = new RpcDecoder({
    maxResponseBytes,
    onMessage: (message) => messages.push(message),
    onFailure: (message) => failures.push(message),
  });
  return { decoder, messages, failures };
}

test('decoder bounds individual frames, accepts split UTF-8, and completes an unterminated final frame', () => {
  const message = { version: 1, id: '1', result: 'Привет 🦀' };
  const frame = Buffer.from(JSON.stringify(message));
  const { decoder, messages, failures } = capture(frame.length);
  const split = frame.indexOf(Buffer.from('П')) + 1;
  decoder.write(frame.subarray(0, split));
  decoder.write(Buffer.concat([frame.subarray(split), Buffer.from('\n\n'), frame, Buffer.from('\n'), frame]));
  assert.equal(messages.length, 2);
  decoder.end();
  assert.deepEqual(messages, [message, message, message]);
  assert.deepEqual(failures, []);
});

test('decoder fails once when an accumulated frame exceeds its byte limit', () => {
  const { decoder, messages, failures } = capture(32);
  decoder.write(Buffer.alloc(32, 120));
  decoder.write(Buffer.from('x\n'));
  decoder.write(Buffer.from('{"version":1,"id":"1"}\n'));
  decoder.end();
  assert.deepEqual(messages, []);
  assert.equal(failures.length, 1);
  assert.match(failures[0] ?? '', /maxResponseBytes \(32\)/);
});

test('decoder rejects malformed envelopes and error records before delivering callbacks', () => {
  for (const value of [
    null,
    [],
    { version: 2, id: '1' },
    { version: 1, id: 1 },
    { version: 1, id: '1', error: null },
    { version: 1, id: '1', error: { kind: 42, message: 'bad' } },
    { version: 1, id: '1', error: { kind: 'agent' } },
  ]) {
    const { decoder, messages, failures } = capture(1024);
    decoder.write(Buffer.from(`${JSON.stringify(value)}\n`));
    assert.equal(messages.length, 0);
    assert.equal(failures.length, 1);
    assert.match(failures[0] ?? '', /invalid version 1 RPC envelope/);
  }
});

test('large fragmented frames own their bytes and preserve exact limits across capacity growth', () => {
  const message = { version: 1, id: 'large', result: '🦀'.repeat(32_768) };
  const frame = Buffer.from(JSON.stringify(message));
  const { decoder, messages, failures } = capture(frame.length);
  const scratch = Buffer.alloc(17);
  for (let offset = 0; offset < frame.length; offset += scratch.length) {
    const count = frame.copy(scratch, 0, offset, offset + scratch.length);
    decoder.write(scratch.subarray(0, count));
    scratch.fill(0);
  }
  decoder.write(Buffer.from('\n'));
  decoder.end();
  assert.deepEqual(messages, [message]);
  assert.deepEqual(failures, []);

  const limited = capture(frame.length - 1);
  for (let offset = 0; offset < frame.length; offset += 17) {
    limited.decoder.write(frame.subarray(offset, offset + 17));
  }
  limited.decoder.end();
  assert.equal(limited.failures.length, 1);
  assert.deepEqual(limited.messages, []);
});
