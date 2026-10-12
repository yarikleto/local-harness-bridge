import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const scratch = await mkdtemp(join(tmpdir(), 'llmb-package-'));
const execute = (bin, args, cwd = scratch) =>
  execFileSync(bin, args, {
    cwd,
    encoding: 'utf8',
    timeout: 60_000,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env, npm_config_cache: join(scratch, 'npm-cache') },
  });

try {
  const [packed] = JSON.parse(
    execute('npm', ['pack', '--ignore-scripts', '--json', '--pack-destination', scratch], root),
  );
  const files = packed.files.map(({ path }) => path);
  for (const path of ['dist/index.js', 'dist/index.d.ts', 'dist/cli.js', 'docker/Dockerfile']) {
    assert.ok(files.includes(path), `package is missing ${path}`);
  }
  assert.ok(!files.some((path) => path.startsWith('src/') || path.startsWith('test/')));
  await writeFile(join(scratch, 'package.json'), JSON.stringify({ private: true, type: 'module' }));
  await mkdir(join(scratch, 'node_modules'), { recursive: true });
  // Extract the actual publish artifact, without contacting a registry or invoking install hooks.
  execute('tar', ['-xzf', join(scratch, packed.filename), '-C', join(scratch, 'node_modules')]);
  await rename(join(scratch, 'node_modules/package'), join(scratch, 'node_modules/harness-bridge'));
  await copyFile(join(root, 'checks/package-consumer.ts'), join(scratch, 'consumer.ts'));
  await copyFile(join(root, 'checks/package-consumer.mjs'), join(scratch, 'consumer.mjs'));
  await writeFile(
    join(scratch, 'tsconfig.json'),
    JSON.stringify({
      compilerOptions: {
        target: 'ES2023',
        module: 'NodeNext',
        moduleResolution: 'NodeNext',
        strict: true,
        noEmit: true,
        skipLibCheck: false,
        typeRoots: [join(root, 'node_modules/@types')],
        types: ['node'],
      },
      files: ['consumer.ts'],
    }),
  );
  execute(process.execPath, [join(root, 'node_modules/typescript/bin/tsc'), '-p', 'tsconfig.json']);
  process.stdout.write(execute(process.execPath, ['consumer.mjs']));
  const installed = join(scratch, 'node_modules/harness-bridge');
  const manifest = JSON.parse(await readFile(join(installed, 'package.json'), 'utf8'));
  assert.equal(manifest.engines.node, '>=22.18');
  assert.match(execute(process.execPath, [join(installed, manifest.bin.hbridge), '--help']), /Usage:\s+hbridge run/);
  console.log('Packed declarations, imports, result/events, files, and CLI smoke check passed.');
} finally {
  await rm(scratch, { recursive: true, force: true });
}
