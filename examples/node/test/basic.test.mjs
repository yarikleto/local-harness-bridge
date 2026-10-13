import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { once } from 'node:events';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const script = fileURLToPath(new URL('../src/basic.mjs', import.meta.url));
const bin = fileURLToPath(new URL('../../../packages/node/test/fixtures/fake-core.mjs', import.meta.url));

test('CLI example streams text and exits successfully', async () => {
  const { stdout, stderr } = await execute(process.execPath, [script, 'hello'], {
    env: { ...process.env, HBRIDGE_BIN: bin, FAKE_CORE_MODE: 'normal' },
    timeout: 5000,
  });
  assert.equal(stdout, 'Привет 🦀\n');
  assert.equal(stderr, '');
});

for (const signal of ['SIGINT', 'SIGTERM']) {
  test(`CLI example waits for native cancellation on ${signal}`, async () => {
    const execution = execute(process.execPath, [script, 'wait'], {
      env: { ...process.env, HBRIDGE_BIN: bin, FAKE_CORE_MODE: 'wait' },
      timeout: 5000,
    });
    // Observe rejection immediately: cancelled runs intentionally exit with code 1.
    const outcome = execution.then(
      () => assert.fail('Cancelled execution unexpectedly succeeded'),
      (error) => error,
    );
    try {
      await once(execution.child.stdout, 'data', { signal: AbortSignal.timeout(3000) });
      execution.child.kill(signal);
      const error = await outcome;
      assert.equal(error.code, 1);
      assert.equal(error.signal, null);
      assert.match(error.stderr, /aborted/);
      assert.match(error.stderr, /cancelled by native core/);
    } finally {
      execution.child.kill(signal);
      await outcome;
    }
  });
}
