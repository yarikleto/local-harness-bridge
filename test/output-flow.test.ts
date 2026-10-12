import assert from 'node:assert/strict';
import { Writable } from 'node:stream';
import { it } from 'node:test';
import { readFile } from 'node:fs/promises';
import { globSync } from 'node:fs';
import { writeOutput } from '../src/output.ts';
import { RecordFramer, DEFAULT_MAX_RECORD_BYTES } from '../src/record-framer.ts';
import { run, runToCompletion } from '../src/runner.ts';
import { collect, fakeSpec } from './helpers/fake.ts';

it('frames split UTF-8, CRLF across chunks, bare CR, blanks and the final tail', () => {
  const lines: string[] = [];
  const framer = new RecordFramer(
    8,
    (line) => lines.push(line),
    (error) => {
      throw error;
    },
  );
  const bytes = Buffer.from('🧩\r\n\rnext\ntail');
  for (const byte of bytes) framer.write(Buffer.from([byte]));
  framer.end();
  assert.deepEqual(lines, ['🧩', 'next', 'tail']);
});

it('refuses the first excess byte before accepting an unlimited unterminated record', () => {
  for (const suffix of ['', '\n']) {
    const lines: string[] = [];
    const errors: Error[] = [];
    const framer = new RecordFramer(
      8,
      (line) => lines.push(line),
      (error) => errors.push(error),
    );
    framer.write(Buffer.from('🧩🧩'));
    assert.equal(errors.length, 0);
    framer.write(Buffer.from('x' + suffix));
    for (let index = 0; index < 100; index++) framer.write(Buffer.alloc(1024));
    framer.end();
    assert.equal(errors.length, 1);
    assert.match(errors[0]!.message, /maxRecordBytes \(8 UTF-8 bytes\)/);
    assert.deepEqual(lines, []);
  }
});

it('allows exact record boundaries and resets the byte count between records', () => {
  const lines: string[] = [];
  const framer = new RecordFramer(
    4,
    (line) => lines.push(line),
    (error) => {
      throw error;
    },
  );
  framer.write(Buffer.from('🧩\n1234\r\n5678'));
  framer.end();
  assert.deepEqual(lines, ['🧩', '1234', '5678']);
});

it('the default accommodates every captured record and legitimate 1 MiB echoed prompts', async () => {
  for (const path of globSync('test/fixtures/**/*.jsonl')) {
    const records = (await readFile(path, 'utf8')).split(/\r?\n/);
    assert.ok(
      records.every((line) => Buffer.byteLength(line) < DEFAULT_MAX_RECORD_BYTES),
      path,
    );
  }
  const prompt = '🧩'.repeat(256 * 1024);
  assert.equal(Buffer.byteLength(prompt), 1024 * 1024);
  const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'echo' }, { prompt, requireSubscription: false }));
  assert.equal(result.ok, true, result.error?.message ?? '');
  assert.equal(result.text, prompt);
});

it('oversized terminated and unterminated records cancel execution and preserve exactly one final result', async () => {
  for (const FAKE_NEWLINE of ['0', '1']) {
    const agentRun = run(
      fakeSpec({ FAKE_MODE: 'long-record', FAKE_NEWLINE }, { requireSubscription: false, maxRecordBytes: 1024 }),
    );
    const result = await agentRun.result;
    assert.equal(result.error?.kind, 'agent');
    assert.match(result.error!.message, /maxRecordBytes/);
    const events = await collect(agentRun);
    assert.equal(events.filter((event) => event.type === 'done').length, 1);
    assert.equal(events.at(-1)?.type, 'done');
  }
  for (const maxRecordBytes of [0, -1, Infinity, 1.5, Number.MAX_SAFE_INTEGER + 1]) {
    assert.equal((await runToCompletion(fakeSpec({}, { maxRecordBytes }))).error?.kind, 'invalid_spec');
  }
});

it('a slow write waits for drain and only retains the current write', async () => {
  let release!: () => void;
  const output = new Writable({
    highWaterMark: 1,
    write(_chunk, _encoding, callback) {
      release = callback;
    },
  });
  let settled = false;
  const pending = writeOutput(output, 'record').then((ok) => {
    settled = true;
    return ok;
  });
  await Promise.resolve();
  assert.equal(settled, false);
  assert.equal(output.writableLength, 6);
  release();
  assert.equal(await pending, true);
  assert.equal(output.writableLength, 0);
  assert.equal(output.listenerCount('drain'), 0);
  output.destroy();
});

it('EPIPE, close, finish, synchronous write failure and cancellation release a pending drain', async () => {
  for (const event of ['error', 'close', 'finish', 'abort', 'throw']) {
    const output = new Writable({ highWaterMark: 1, write() {} });
    const aborter = new AbortController();
    if (event === 'throw')
      output.write = () => {
        throw new Error('closed');
      };
    const pending = writeOutput(output, 'record', aborter.signal);
    if (event === 'error') output.emit('error', Object.assign(new Error('broken pipe'), { code: 'EPIPE' }));
    else if (event === 'abort') aborter.abort();
    else if (event !== 'throw') output.emit(event);
    assert.equal(await pending, false, event);
    assert.equal(output.listenerCount('drain'), 0);
    assert.equal(output.listenerCount('error'), 0);
    output.destroy();
  }
});
