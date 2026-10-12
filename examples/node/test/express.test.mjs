import assert from 'node:assert/strict';
import { request } from 'node:http';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { createClient } from 'harness-bridge';
import { createExampleApp } from '../src/express.mjs';

const bin = fileURLToPath(new URL('../../../packages/node/test/fixtures/fake-core.mjs', import.meta.url));

async function withServer(bridge, use) {
  const server = createExampleApp({ bridge, cwd: '/tmp' }).listen(0, '127.0.0.1');
  await new Promise((resolve, reject) => {
    server.once('listening', resolve);
    server.once('error', reject);
  });
  const url = `http://127.0.0.1:${server.address().port}`;
  try {
    await use(url);
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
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
      req.on('error', () => {});
      req.end(JSON.stringify({ prompt: 'wait for disconnect' }));
      const deadline = Date.now() + 3000;
      let requests = '';
      while (Date.now() < deadline) {
        requests = await readFile(log, 'utf8').catch(() => '');
        if (requests.includes('"method":"run"')) break;
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
      assert.match(requests, /"method":"run"/);
      req.destroy();
      while (Date.now() < deadline) {
        requests = await readFile(log, 'utf8');
        if (requests.includes('"method":"cancel"')) break;
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
      assert.match(requests, /"method":"cancel"/);
    });
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});
