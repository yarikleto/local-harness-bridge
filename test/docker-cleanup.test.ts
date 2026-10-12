import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const moduleUrl = new URL('../src/sandbox/docker.ts', import.meta.url).href;
const fakeDocker = `#!${process.execPath}
const fs = require('node:fs');
const lock = process.env.FAKE_STATE + '.lock';
for (;;) {
  try { fs.mkdirSync(lock); break; }
  catch (error) { if (error.code !== 'EEXIST') throw error; Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5); }
}
const state = JSON.parse(fs.readFileSync(process.env.FAKE_STATE, 'utf8'));
const args = process.argv.slice(2);
state.calls.push(args);
if (args[0] === 'rm') state.removals++;
fs.writeFileSync(process.env.FAKE_STATE, JSON.stringify(state));
fs.rmdirSync(lock);
if (args[0] === 'rm') {
  if (state.mode === 'absent-success') process.exit(0);
  else if (state.mode === 'hang') setTimeout(() => process.exit(1), 60000);
  else if (state.mode === 'retry' && state.removals >= 2 || state.mode === 'exit' && state.removals >= 4 || args[2] === 'good' || state.mode === 'success') {
    process.stdout.write(args.slice(2).join('\\n')); process.exit(0);
  } else { process.stderr.write('daemon rejected removal'); process.exit(1); }
} else if (state.mode === 'daemon' || state.mode === 'exit') {
  process.stderr.write('cannot connect to daemon'); process.exit(1);
} else if (args.includes('--filter')) {
  process.stdout.write('good\\t0\\nabsent\\t0\\nbad\\t0\\n');
} else if (state.mode !== 'absent' && state.mode !== 'absent-success') { process.stdout.write('bad\\ncontainer\\n'); }
`;

async function fixture(mode: string, code: string, cli = false) {
  const dir = mkdtempSync(join(tmpdir(), 'llmb-cleanup-'));
  const stateFile = join(dir, 'state.json');
  writeFileSync(stateFile, JSON.stringify({ mode, removals: 0, calls: [] }));
  writeFileSync(join(dir, 'docker'), fakeDocker, { mode: 0o755 });
  try {
    let output: { stdout: string; stderr: string; code: number | string | undefined };
    try {
      const result = await execute(
        process.execPath,
        cli
          ? ['src/cli.ts', 'docker', 'gc']
          : ['--input-type=module', '-e', `import * as docker from ${JSON.stringify(moduleUrl)}; ${code}`],
        {
          env: { ...process.env, PATH: `${dir}:${process.env.PATH}`, FAKE_STATE: stateFile },
          timeout: 30_000,
        },
      );
      output = { ...result, code: 0 };
    } catch (error) {
      const failure = error as Error & { stdout: string; stderr: string; code: number | string };
      output = { stdout: failure.stdout, stderr: failure.stderr, code: failure.code };
    }
    return { ...output, state: JSON.parse(readFileSync(stateFile, 'utf8')) };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('daemon failure is failed removal; retries are bounded and exit cleanup retains it after untrack', async () => {
  const result = await fixture(
    'exit',
    `docker.trackContainer('container'); const outcome = await docker.removeContainer('container'); docker.untrackContainer('container'); console.log(JSON.stringify(outcome));`,
  );
  assert.equal(JSON.parse(result.stdout).status, 'failed');
  assert.equal(result.state.removals, 4, 'three asynchronous attempts and a successful exit retry');
  assert.equal(result.code, 0);
});

test('only a successful daemon listing establishes an already absent resource', async () => {
  const result = await fixture('absent', `console.log(JSON.stringify(await docker.removeContainer('container')));`);
  assert.deepEqual(JSON.parse(result.stdout), { name: 'container', status: 'already_absent' });
  assert.equal(result.state.removals, 1);
});

test('concurrent removals share retries and successful cleanup releases tracking', async () => {
  const result = await fixture(
    'retry',
    `docker.trackContainer('container'); const first = docker.removeContainer('container'); const second = docker.removeContainer('container'); console.log(JSON.stringify({ shared: first === second, outcomes: await Promise.all([first, second]) }));`,
  );
  const output = JSON.parse(result.stdout);
  assert.equal(output.shared, true);
  assert.equal(output.outcomes[0].status, 'removed');
  assert.deepEqual(output.outcomes[0], output.outcomes[1]);
  assert.equal(result.state.removals, 2, 'exit does not retry a confirmed removal');
});

test('repeated successful removal is harmless', async () => {
  const result = await fixture(
    'success',
    `console.log(JSON.stringify([await docker.removeContainer('container'), await docker.removeContainer('container')]));`,
  );
  assert.deepEqual(
    JSON.parse(result.stdout).map((outcome: { status: string }) => outcome.status),
    ['removed', 'removed'],
  );
  assert.equal(result.state.removals, 2);
});

test('GC preserves confirmed partial results in a structured error and never reports failed or absent removals', async () => {
  const result = await fixture(
    'partial',
    `try { await docker.collectOrphanContainers(); } catch (error) { console.log(JSON.stringify({ type: error instanceof docker.DockerCleanupError, removed: error.removed, alreadyAbsent: error.alreadyAbsent, failures: error.failures })); }`,
  );
  const output = JSON.parse(result.stdout);
  assert.equal(output.type, true);
  assert.deepEqual(output.removed, ['good']);
  assert.deepEqual(output.alreadyAbsent, ['absent']);
  assert.deepEqual(
    output.failures.map((failure: { name: string }) => failure.name),
    ['bad'],
  );
  assert.match(output.failures[0].message, /daemon rejected/);
});

test('CLI GC exits unsuccessfully when cleanup fails', async () => {
  const result = await fixture('partial', '', true);
  assert.equal(result.code, 1);
  assert.match(result.stderr, /could not remove Docker containers: bad/);
  assert.doesNotMatch(result.stdout, /removed:.*bad/);
});

test('a hanging daemon consumes one total cleanup budget rather than one timeout per retry', async () => {
  const result = await fixture(
    'hang',
    `
    const started = performance.now();
    const outcome = await docker.removeContainer('container');
    const fs = await import('node:fs');
    const state = JSON.parse(fs.readFileSync(process.env.FAKE_STATE, 'utf8'));
    const attempts = state.removals;
    state.mode = 'success'; fs.writeFileSync(process.env.FAKE_STATE, JSON.stringify(state));
    console.log(JSON.stringify({ outcome, attempts, elapsed: performance.now() - started }));
  `,
  );
  const output = JSON.parse(result.stdout);
  assert.equal(output.outcome.status, 'failed');
  assert.equal(output.attempts, 1);
  assert.ok(output.elapsed >= 19_000 && output.elapsed < 26_000, `elapsed ${output.elapsed}ms`);
});

test('Docker success without a removal name is verified as absent rather than counted as a removal', async () => {
  const result = await fixture(
    'absent-success',
    `console.log(JSON.stringify(await docker.removeContainer('container')));`,
  );
  assert.equal(JSON.parse(result.stdout).status, 'already_absent');
  assert.equal(result.state.calls.filter((args: string[]) => args[0] === 'ps').length, 1);
});
