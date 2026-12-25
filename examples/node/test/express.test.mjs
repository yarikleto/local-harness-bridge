import assert from 'node:assert/strict';
import { request } from 'node:http';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import { createClient } from 'local-harness-bridge';
import { createExampleApp } from '../src/express.mjs';

const bin = fileURLToPath(new URL('../../../packages/node/test/fixtures/fake-core.mjs', import.meta.url));

async function withServer(bridge, use, { signal } = {}) {
  const shutdown = new AbortController();
  const server = createExampleApp({
    bridge,
    cwd: '/tmp',
    signal: signal ? AbortSignal.any([signal, shutdown.signal]) : shutdown.signal,
  }).listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = `http://127.0.0.1:${server.address().port}`;
  try {
    await use(url);
  } finally {
    shutdown.abort();
    await new Promise((resolve) => server.close(resolve));
  }
}

function submit(url, body) {
  return fetch(`${url}/run`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(5000),
  });
}

async function waitForRequests(log, predicate) {
  const deadline = Date.now() + 3000;
  while (Date.now() < deadline) {
    const contents = await readFile(log, 'utf8').catch((error) => {
      if (error.code === 'ENOENT') return '';
      throw error;
    });
    const requests = contents.trim() ? contents.trim().split('\n').map(JSON.parse) : [];
    if (predicate(requests)) return requests;
    await delay(10);
  }
  assert.fail('Timed out waiting for native requests');
}

test('Express example imports the published SDK and fixes execution settings', async () => {
  await withServer(createClient({ bin }), async (url) => {
    const response = await fetch(`${url}/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ prompt: 'hello', cwd: '/ignored', permission: 'full', harness: 'codex' }),
    });
    assert.equal(response.status, 200);
    const result = await response.json();
    assert.equal(result.text, 'hello');
    assert.equal(result.structured.cwd, '/tmp');
    assert.equal(result.structured.permission, 'read-only');
    assert.equal(result.structured.harness, 'claude');
    assert.equal(result.structured.sandbox, undefined);
    const invalid = await fetch(`${url}/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ prompt: '' }),
    });
    assert.equal(invalid.status, 400);
  });
});

test('Express example cancels native execution after HTTP client disconnect', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'hbridge-express-'));
  const log = join(directory, 'requests.jsonl');
  try {
    const bridge = createClient({ bin, env: { FAKE_CORE_MODE: 'wait', FAKE_CORE_LOG: log } });
    await withServer(bridge, async (url) => {
      const req = request(`${url}/run`, { method: 'POST', headers: { 'content-type': 'application/json' } });
      // Destroying the client before a response produces this expected transport error.
      req.on('error', (error) => assert.equal(error.code, 'ECONNRESET'));
      req.end(JSON.stringify({ prompt: 'wait for disconnect' }));
      await waitForRequests(log, (requests) => requests.some((entry) => entry.method === 'run'));
      req.destroy();
      await waitForRequests(log, (requests) => requests.some((entry) => entry.method === 'cancel'));
    });
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test('Express example distinguishes invalid bodies from agent failures', async () => {
  await withServer(createClient({ bin, env: { FAKE_CORE_MODE: 'exit' } }), async (url) => {
    for (const prompt of [undefined, null, 42, '   ', 'x'.repeat(12_001)]) {
      assert.equal((await submit(url, { prompt })).status, 400);
    }
    const malformed = await fetch(`${url}/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: '{broken',
      signal: AbortSignal.timeout(5000),
    });
    assert.equal(malformed.status, 400);
    const unsupported = await fetch(`${url}/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json; charset=iso-8859-1' },
      body: '{"prompt":"hello"}',
      signal: AbortSignal.timeout(5000),
    });
    assert.equal(unsupported.status, 415);
    assert.equal((await submit(url, { prompt: 'x'.repeat(17_000) })).status, 413);
    const failed = await submit(url, { prompt: 'hello' });
    assert.equal(failed.status, 502);
    assert.equal((await failed.json()).ok, false);
  });
});

test('Express example reports unexpected errors without exposing internal details', async (t) => {
  const diagnostic = t.mock.method(console, 'error', () => {});
  const bridge = {
    createPool: () => ({
      queued: 0,
      runToCompletion: () => {
        throw new Error('private details');
      },
    }),
  };
  await withServer(bridge, async (url) => {
    const response = await submit(url, { prompt: 'hello' });
    assert.equal(response.status, 500);
    assert.deepEqual(await response.json(), { error: 'Internal server error.' });
    assert.equal(diagnostic.mock.callCount(), 1);
    assert.equal(diagnostic.mock.calls[0].arguments[1].message, 'private details');
  });
});

test('Express example shutdown cancels active and queued runs and rejects new work', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'hbridge-shutdown-'));
  const log = join(directory, 'requests.jsonl');
  const shutdown = new AbortController();
  try {
    const bridge = createClient({ bin, env: { FAKE_CORE_MODE: 'wait', FAKE_CORE_LOG: log } });
    const pool = bridge.createPool({ concurrency: 2 });
    bridge.createPool = () => pool;
    await withServer(
      bridge,
      async (url) => {
        const active = [submit(url, { prompt: 'first' }), submit(url, { prompt: 'second' })];
        await waitForRequests(log, (requests) => requests.filter((entry) => entry.method === 'run').length === 2);
        const queued = Array.from({ length: 8 }, (_, index) => submit(url, { prompt: `queued ${index}` }));
        const deadline = Date.now() + 3000;
        while (pool.queued < 8 && Date.now() < deadline) await delay(10);
        assert.equal(pool.queued, 8);
        assert.equal((await submit(url, { prompt: 'overflow' })).status, 429);
        shutdown.abort();
        for (const response of await Promise.all([...active, ...queued])) {
          assert.equal(response.status, 502);
          assert.equal((await response.json()).error.kind, 'aborted');
        }
        const requests = await waitForRequests(
          log,
          (entries) => entries.filter((entry) => entry.method === 'cancel').length === 2,
        );
        assert.equal(requests.filter((entry) => entry.method === 'run').length, 2);
        assert.equal((await submit(url, { prompt: 'late' })).status, 503);
      },
      { signal: shutdown.signal },
    );
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});
