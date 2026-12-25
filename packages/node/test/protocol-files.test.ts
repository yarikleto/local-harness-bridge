import { execFile } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { test } from 'node:test';

test('files generated from the protocol schema are current', async () => {
  const generator = fileURLToPath(new URL('../../../scripts/generate-protocol.mjs', import.meta.url));
  await promisify(execFile)(process.execPath, [generator, '--check']);
});
