#!/usr/bin/env node
import { createInterface } from 'node:readline';
import { appendFileSync } from 'node:fs';

if (process.argv[2] !== 'rpc') process.exit(17);
const mode = process.env.FAKE_CORE_MODE ?? 'normal';
const emit = (id, data) => process.stdout.write(`${JSON.stringify({ version: 1, id, ...data })}\n`);
let request;
let timer;
const done = (error) => {
  clearTimeout(timer);
  const result = {
    harness: request.params.spec.harness,
    ok: !error,
    text: error ? '' : request.params.spec.prompt,
    ...(error && { error }),
    exitCode: error ? null : 0,
    signal: error ? 'SIGTERM' : null,
    durationMs: 1,
    stderr: '',
    structured: request.params.spec,
  };
  emit(request.id, { event: { type: 'done', result } });
};

createInterface({ input: process.stdin }).on('line', (line) => {
  const envelope = JSON.parse(line);
  if (process.env.FAKE_CORE_LOG) appendFileSync(process.env.FAKE_CORE_LOG, `${line}\n`);
  if (envelope.method === 'cancel') {
    if (envelope.params.runId !== request?.id) process.exit(18);
    emit(envelope.id, { result: { cancelled: true } });
    if (mode !== 'ignore-cancel') done({ kind: 'aborted', message: 'cancelled by native core' });
    return;
  }
  if (envelope.method !== 'run') {
    if (mode === 'docker-partial' && envelope.method === 'docker.gc') {
      emit(envelope.id, {
        error: {
          kind: 'invalid_spec',
          message:
            'Docker cleanup failed: ' +
            JSON.stringify({
              removed: ['removed'],
              failures: [{ resource: 'container', name: 'stuck', message: 'daemon timeout' }],
            }),
        },
      });
    } else if (envelope.method === 'fail' || envelope.params.repo === 'fail' || envelope.params.source === 'fail') {
      emit(envelope.id, { error: { kind: 'invalid_spec', message: 'native control failure' } });
    } else emit(envelope.id, { result: { method: envelope.method, params: envelope.params } });
    return;
  }
  request = envelope;
  if (mode === 'exit') {
    process.stderr.write('core crashed');
    process.exit(23);
  }
  if (mode === 'malformed') {
    process.stdout.write('{broken}\n');
    timer = setTimeout(() => {}, 20_000);
    return;
  }
  if (mode === 'oversize') {
    process.stdout.write(`${'x'.repeat(4096)}\n`);
    timer = setTimeout(() => {}, 20_000);
    return;
  }
  if (mode === 'rpc-error') {
    emit(request.id, { error: { kind: 'invalid_spec', message: 'prompt is empty' } });
    return;
  }
  if (envelope.params.stream) {
    const lines = Buffer.from(
      [
        { type: 'start', harness: request.params.spec.harness, sessionId: 'native-session' },
        { type: 'text', text: 'Привет 🦀' },
      ]
        .map((event) => JSON.stringify({ version: 1, id: request.id, event }))
        .join('\n') + '\n',
    );
    // Deliberately split in the middle of the first multi-byte Cyrillic character.
    const offset = lines.indexOf(Buffer.from('П')) + 1;
    process.stdout.write(lines.subarray(0, offset));
    process.stdout.write(lines.subarray(offset));
    if (mode === 'flood') {
      for (let i = 0; i < 20; i++) emit(request.id, { event: { type: 'text', text: 'x'.repeat(100) } });
    }
  }
  if (
    mode === 'wait' ||
    mode === 'ignore-cancel' ||
    (mode === 'flood' && envelope.params.stream) ||
    request.params.spec.prompt === 'hold'
  ) {
    timer = setTimeout(() => done(), 20_000);
  } else timer = setTimeout(() => done(), 10);
});
