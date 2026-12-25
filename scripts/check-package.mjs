import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { chmod, mkdir, mkdtemp, rename, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const scratch = await mkdtemp(join(tmpdir(), 'hbridge-package-'));
const execute = (bin, args, cwd = scratch, env = {}) =>
  execFileSync(bin, args, {
    cwd,
    encoding: 'utf8',
    timeout: 120_000,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env, npm_config_cache: join(scratch, 'npm-cache'), ...env },
  });
try {
  const [packed] = JSON.parse(
    execute('npm', ['pack', '--ignore-scripts', '--json', '--pack-destination', scratch], join(root, 'packages/node')),
  );
  const files = packed.files.map(({ path }) => path);
  for (const path of ['dist/index.js', 'dist/index.d.ts', 'README.md', 'LICENSE'])
    assert.ok(files.includes(path), `package is missing ${path}`);
  assert.ok(!files.some((path) => path.startsWith('src/') || path.startsWith('test/') || path.startsWith('core/')));
  await writeFile(join(scratch, 'package.json'), JSON.stringify({ private: true, type: 'module' }));
  await mkdir(join(scratch, 'node_modules'));
  execute('tar', ['-xzf', join(scratch, packed.filename), '-C', join(scratch, 'node_modules')]);
  await rename(join(scratch, 'node_modules/package'), join(scratch, 'node_modules/local-harness-bridge'));
  const fixture = join(scratch, 'codex-fixture');
  await writeFile(
    fixture,
    `#!/bin/sh
if [ "$1" = "login" ]; then echo 'Logged in using ChatGPT'; exit 0; fi
cat >/dev/null
printf '%s\\n' '{"type":"thread.started","thread_id":"test-session"}' '{"type":"item.completed","item":{"type":"agent_message","text":"packed consumer"}}' '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":2}}'
`,
  );
  await chmod(fixture, 0o755);
  await writeFile(
    join(scratch, 'consumer.ts'),
    `import { createClient, run, runToCompletion, createPool, isSuccessfulResult, type RunSpec, type AgentEvent, type RunResult } from 'local-harness-bridge';
const spec: RunSpec = { harness: 'codex', prompt: 'test', sandbox: false };
const client = createClient({ bin: '/hbridge' });
const result: Promise<RunResult> = client.runToCompletion(spec);
const events: AsyncIterable<AgentEvent> = client.run(spec);
void result; void events; void run; void runToCompletion; void createPool; void isSuccessfulResult;
`,
  );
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
  await writeFile(
    join(scratch, 'consumer.mjs'),
    `import assert from 'node:assert/strict';
import { createClient, isSuccessfulResult } from 'local-harness-bridge';
const client = createClient({ bin: process.env.HBRIDGE_BIN });
const info = await client.request('protocol.info'); assert.equal(info.version, 1);
const spec = {harness:'codex',prompt:'test',sandbox:false,bin:process.env.FAKE_BIN};
const job=client.run(spec); const events=[]; for await(const event of job)events.push(event);
const result=await job.result; assert.ok(isSuccessfulResult(result), JSON.stringify(result)); assert.equal(result.text,'packed consumer');
assert.equal(events.filter(event=>event.type==='done').length,1);
assert.equal((await client.runToCompletion(spec)).text,'packed consumer');
console.log('Packed SDK declarations, imports, native RPC, events and final results passed.');
`,
  );
  console.log(
    execute(process.execPath, ['consumer.mjs'], scratch, {
      HBRIDGE_BIN: join(root, 'core/target/debug/hbridge'),
      FAKE_BIN: fixture,
    }).trim(),
  );
} finally {
  await rm(scratch, { recursive: true, force: true });
}
