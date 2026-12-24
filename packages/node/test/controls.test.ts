import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createControls, DockerCleanupError } from '../src/controls.ts';

// Error diagnostics come from an external executable and may lack structured partial outcomes.
test('Docker cleanup preserves malformed native diagnostics without trusting partial outcome data', async () => {
  for (const detail of [
    '{broken',
    'null',
    JSON.stringify({ removed: [42], failures: [] }),
    JSON.stringify({ removed: ['removed'], failures: [null] }),
    JSON.stringify({ removed: ['removed'], failures: [{ name: 'stuck', message: 42 }] }),
  ]) {
    const message = `Docker cleanup failed: ${detail}`;
    const controls = createControls({ request: () => Promise.reject(new Error(message)) });
    await assert.rejects(controls.collectOrphanContainers(), (error: unknown) => {
      if (!(error instanceof DockerCleanupError)) return false;
      assert.equal(error.message, message);
      assert.deepEqual(error.removed, []);
      assert.deepEqual(error.failures, []);
      return true;
    });
  }
});
