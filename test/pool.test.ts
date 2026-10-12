import assert from 'node:assert/strict';
import { getEventListeners } from 'node:events';
import { existsSync } from 'node:fs';
import { mkdir } from 'node:fs/promises';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { createPool } from '../src/pool.ts';
import type { Harness, RunSpec } from '../src/types.ts';
import {
  collect,
  fakePids,
  fakeSpec,
  firstEvent,
  isFakePids,
  reap,
  waitForDeath,
  withTempDir,
} from './helpers/fake.ts';

function slowSpec(counterDir: string, harness: Harness = 'claude', delayMs = 300): RunSpec {
  const fake = { FAKE_MODE: 'slow', FAKE_COUNTER_DIR: counterDir, FAKE_DELAY_MS: String(delayMs) };
  return fakeSpec(harness === 'codex' ? { ...fake, FAKE_FORMAT: 'codex' } : fake, { harness });
}

const peakOverlap = (texts: string[]) => Math.max(...texts.map(Number));

describe('createPool', () => {
  it('rejects caps that are not positive integers', () => {
    assert.throws(() => createPool({ concurrency: 0 }), RangeError);
    assert.throws(() => createPool({ concurrency: 1.5 }), RangeError);
    assert.throws(() => createPool({ concurrency: 2, perHarness: { claude: 0 } }), /perHarness\.claude/);
    assert.throws(() => createPool({ concurrency: 2, perHarness: { codex: -1 } }), RangeError);
  });

  it('never runs more than `concurrency` harness processes at once', async () => {
    await withTempDir(async (counter) => {
      const pool = createPool({ concurrency: 2 });
      const runs = Array.from({ length: 6 }, () => pool.run(slowSpec(counter)));
      assert.equal(pool.active, 2);
      assert.equal(pool.queued, 4);
      const results = await Promise.all(runs.map((agentRun) => agentRun.result));
      assert.ok(
        results.every((result) => result.ok),
        JSON.stringify(results.map((result) => result.error)),
      );
      assert.equal(peakOverlap(results.map((result) => result.text)), 2);
      assert.equal(pool.active, 0);
      assert.equal(pool.queued, 0);
    });
  });

  it('honours a per-harness cap without blocking the other harness', async () => {
    await withTempDir(async (dir) => {
      const claudeCounter = join(dir, 'claude');
      const codexCounter = join(dir, 'codex');
      await mkdir(claudeCounter);
      await mkdir(codexCounter);
      const pool = createPool({ concurrency: 3, perHarness: { claude: 1 } });
      const claudeRuns = Array.from({ length: 3 }, () => pool.run(slowSpec(claudeCounter, 'claude')));
      const codexRuns = Array.from({ length: 3 }, () => pool.run(slowSpec(codexCounter, 'codex')));
      assert.equal(pool.active, 3, 'queued claude runs must not hold back codex');
      const claudeResults = await Promise.all(claudeRuns.map((agentRun) => agentRun.result));
      const codexResults = await Promise.all(codexRuns.map((agentRun) => agentRun.result));
      for (const result of [...claudeResults, ...codexResults])
        assert.equal(result.ok, true, result.error?.message ?? '');
      assert.equal(peakOverlap(claudeResults.map((result) => result.text)), 1);
      assert.ok(peakOverlap(codexResults.map((result) => result.text)) <= 2);
    });
  });

  it('frees the slot before the result resolves, so the next queued run is already active', async () => {
    await withTempDir(async (counter) => {
      const pool = createPool({ concurrency: 1 });
      const first = pool.run(slowSpec(counter, 'claude', 50));
      const second = pool.run(slowSpec(counter, 'claude', 50));
      assert.deepEqual([pool.active, pool.queued], [1, 1]);
      await first.result;
      assert.deepEqual([pool.active, pool.queued], [1, 0]);
      await second.result;
      assert.deepEqual([pool.active, pool.queued], [0, 0]);
    });
  });

  it('starts the deadline only when a queued job acquires its execution slot', async () => {
    const pool = createPool({ concurrency: 1 });
    const blocker = pool.run(fakeSpec({ FAKE_MODE: 'hang' }));
    const queued = pool.run(fakeSpec({}, { timeoutMs: 400 }));
    await new Promise((resolve) => setTimeout(resolve, 800));
    assert.equal(pool.queued, 1);
    blocker.abort();
    await blocker.result;
    const result = await queued.result;
    assert.equal(result.ok, true, result.error?.message ?? '');
    assert.equal(result.error, undefined);
  });

  it('drops an aborted queued run without spawning it and keeps the queue moving', async () => {
    await withTempDir(async (dir) => {
      const pool = createPool({ concurrency: 1 });
      const blocker = pool.run(fakeSpec({ FAKE_MODE: 'hang' }));
      const dump = join(dir, 'dump.json');
      const queued = pool.run(fakeSpec({ FAKE_DUMP: dump }));
      const after = pool.run(fakeSpec({ FAKE_TEXT: 'after' }));
      assert.equal(pool.queued, 2);

      queued.abort();
      assert.equal(pool.queued, 1, 'an aborted run must leave the queue immediately');
      const events = await collect(queued);
      assert.equal(events.at(-1)?.type, 'done');
      assert.equal((await queued.result).error?.kind, 'aborted');
      assert.equal(existsSync(dump), false, 'the aborted run was spawned');

      blocker.abort();
      assert.equal((await blocker.result).error?.kind, 'aborted');
      const afterResult = await after.result;
      assert.equal(afterResult.text, 'after');
      assert.equal(pool.active, 0);
    });
  });

  it('drops a queued run when its own spec.signal aborts', async () => {
    await withTempDir(async (dir) => {
      const pool = createPool({ concurrency: 1 });
      const blocker = pool.run(fakeSpec({ FAKE_MODE: 'hang' }));
      const controller = new AbortController();
      const dump = join(dir, 'dump.json');
      const queued = pool.run(fakeSpec({ FAKE_DUMP: dump }, { signal: controller.signal }));
      controller.abort();
      assert.equal(pool.queued, 0);
      assert.equal((await queued.result).error?.kind, 'aborted');
      assert.equal(existsSync(dump), false);
      blocker.abort();
      await blocker.result;
    });
  });

  it('never queues a run whose signal is already aborted', async () => {
    await withTempDir(async (dir) => {
      const pool = createPool({ concurrency: 1 });
      const blocker = pool.run(fakeSpec({ FAKE_MODE: 'hang' }));
      const dump = join(dir, 'dump.json');
      const queued = pool.run(fakeSpec({ FAKE_DUMP: dump }, { signal: AbortSignal.abort() }));
      assert.equal(pool.queued, 0);
      assert.equal((await queued.result).error?.kind, 'aborted');
      assert.equal(existsSync(dump), false);
      blocker.abort();
      await blocker.result;
    });
  });

  it('aborting a started run stops its child and releases the slot', async () => {
    const pool = createPool({ concurrency: 1 });
    const started = pool.run(fakeSpec({ FAKE_MODE: 'hang' }));
    assert.equal(pool.active, 1);
    const pids = fakePids(await firstEvent(started, isFakePids));
    try {
      started.abort();
      const result = await started.result;
      assert.equal(result.error?.kind, 'aborted');
      assert.equal(result.signal, 'SIGTERM');
      assert.equal(pool.active, 0);
      assert.ok(await waitForDeath(pids.grandchild));
    } finally {
      reap(pids.grandchild);
    }
  });

  it('streams the inner run events, ending with done', async () => {
    const pool = createPool({ concurrency: 1 });
    const events = await collect(pool.run(fakeSpec({ FAKE_TEXT: 'streamed' })));
    assert.deepEqual(
      events.map((event) => event.type),
      ['start', 'text', 'usage', 'done'],
    );
  });

  it('releases the slot for runs that fail validation or cannot spawn', async () => {
    const pool = createPool({ concurrency: 1 });
    const invalid = pool.run(fakeSpec({}, { prompt: '' }));
    const missing = pool.run(fakeSpec({}, { bin: '/nonexistent/llmb-bin' }));
    const ok = pool.run(fakeSpec());
    assert.equal((await invalid.result).error?.kind, 'invalid_spec');
    assert.equal((await missing.result).error?.kind, 'spawn');
    assert.equal((await ok.result).ok, true);
    assert.deepEqual([pool.active, pool.queued], [0, 0]);
  });

  it('leaves no abort listeners behind on a signal shared by many runs', async () => {
    const shared = new AbortController();
    const pool = createPool({ concurrency: 2 });
    const runs = Array.from({ length: 5 }, () => pool.run(fakeSpec({}, { signal: shared.signal })));
    await Promise.all(runs.map((agentRun) => agentRun.result));
    assert.equal(getEventListeners(shared.signal, 'abort').length, 0);
  });
});
