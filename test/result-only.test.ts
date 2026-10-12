import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { it } from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { getProvider } from '../src/providers.ts';
import { run, runToCompletion } from '../src/runner.ts';
import type { AgentEvent } from '../src/types.ts';
import { collect, fakeSpec, withTempDir } from './helpers/fake.ts';

it('result-only parses more than 10 MiB of protocol records without queueing their events', async (context) => {
  const parsedEvents = new WeakSet<object>();
  let records = 0;
  let parsedBytes = 0;
  let queuedRecords = 0;
  const provider = getProvider('claude');
  const createParser = provider.createParser;
  context.mock.method(provider, 'createParser', function (...args: Parameters<typeof createParser>) {
    const parser = createParser(...args);
    const parseLine = parser.parseLine.bind(parser);
    parser.parseLine = (line) => {
      const events = parseLine(line);
      for (const event of events) {
        if (event.type === 'unknown' && (event.raw as { type?: string })?.type === 'fake_progress') {
          records++;
          parsedBytes += Buffer.byteLength(line, 'utf8');
          parsedEvents.add(event);
        }
      }
      return events;
    };
    return parser;
  });
  // Observe insertion of the exact parsed progress events, after parser construction of its
  // event array. This measures retention deterministically instead of relying on heap/GC timing.
  const push = Array.prototype.push;
  context.after(() => {
    Array.prototype.push = push;
  });
  Array.prototype.push = function (this: unknown[], ...values: unknown[]) {
    for (const value of values) {
      if (typeof value === 'object' && value !== null && parsedEvents.has(value)) queuedRecords++;
    }
    return push.apply(this, values);
  };
  const result = await runToCompletion(
    fakeSpec({ FAKE_MODE: 'volume', FAKE_RECORDS: '12000' }, { requireSubscription: false }),
  );
  assert.equal(result.ok, true, result.error?.message ?? '');
  assert.equal(result.text, 'volume complete');
  assert.equal(result.sessionId, 'fake-session-0001');
  assert.equal(result.usage?.outputTokens, 1);
  assert.equal(records, 12000);
  assert.ok(parsedBytes > 10 * 1024 * 1024);
  assert.equal(queuedRecords, 0);

  // The same observation must detect retention in public run(), which still supports late replay.
  const agentRun = run(fakeSpec({ FAKE_MODE: 'volume', FAKE_RECORDS: '32' }, { requireSubscription: false }));
  await agentRun.result;
  assert.equal(queuedRecords, 32);
  Array.prototype.push = push;
  context.mock.restoreAll();
  const events = await collect(agentRun);
  const progress = events.filter((event) => event.type === 'unknown') as Extract<AgentEvent, { type: 'unknown' }>[];
  assert.equal(progress.length, 32);
  assert.equal((progress.at(-1)?.raw as { index: number }).index, 31);
  assert.equal(events.at(-1)?.type, 'done');
});

it('result-only keeps the in-stream subscription billing guard', async () => {
  const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'api-key' }, { timeoutMs: 2000 }));
  assert.equal(result.error?.kind, 'billing');
  assert.equal(result.ok, false);
});

it('result-only responds to the retained caller signal after launch', async () => {
  await withTempDir(async (dir) => {
    const marker = join(dir, 'started.json');
    const controller = new AbortController();
    const resultPromise = runToCompletion(
      fakeSpec(
        { FAKE_MODE: 'api-key', FAKE_DUMP: marker },
        { allowApiKeys: true, signal: controller.signal, timeoutMs: 5000 },
      ),
    );
    try {
      const deadline = Date.now() + 3000;
      while (!existsSync(marker) && Date.now() < deadline) await sleep(10);
      assert.ok(existsSync(marker), 'child did not launch');
    } finally {
      controller.abort();
    }
    assert.equal((await resultPromise).error?.kind, 'aborted');
  });
});
