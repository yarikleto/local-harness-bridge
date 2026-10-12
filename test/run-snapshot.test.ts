import assert from 'node:assert/strict';
import { getEventListeners } from 'node:events';
import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { it } from 'node:test';
import { createPoolWithStarter } from '../src/pool.ts';
import { run, runSnapshot, type AgentRun } from '../src/runner.ts';
import type { RunSnapshot } from '../src/run-snapshot.ts';
import type { RunResult, RunSpec } from '../src/types.ts';
import { collect, fakeSpec, withTempDir } from './helpers/fake.ts';

function controlledPool(options = { concurrency: 1, perHarness: { claude: 1 } }) {
  const started: RunSnapshot[] = [];
  const finish: (() => void)[] = [];
  const pool = createPoolWithStarter(options, (snapshot): AgentRun => {
    if (snapshot.spec.signal?.aborted || snapshot.error) return runSnapshot(snapshot);
    started.push(snapshot);
    let resolve!: (result: RunResult) => void;
    const result = new Promise<RunResult>((done) => {
      resolve = done;
    });
    finish.push(() =>
      resolve({
        harness: snapshot.spec.harness,
        ok: true,
        text: '',
        exitCode: 0,
        signal: null,
        durationMs: 0,
        stderr: '',
      }),
    );
    return { result, abort() {}, async *[Symbol.asyncIterator]() {} };
  });
  return { pool, started, finish };
}

it('run captures prompt, permission, arrays, environment and nested schema before validation awaits', async () => {
  await withTempDir(async (dir) => {
    const dump = join(dir, 'dump.json');
    const schema = { type: 'object', properties: { value: { enum: ['original'] } } };
    const spec = fakeSpec(
      { FAKE_DUMP: dump, SNAPSHOT_MARK: 'original' },
      {
        cwd: dir,
        prompt: 'original prompt',
        permission: 'read-only',
        extraArgs: ['--original'],
        schema,
      },
    );
    const agentRun = run(spec);
    spec.prompt = 'changed';
    spec.permission = 'full';
    spec.extraArgs![0] = '--changed';
    spec.env!.SNAPSHOT_MARK = 'changed';
    schema.properties.value.enum[0] = 'changed';
    await agentRun.result;
    const invocation = JSON.parse(await readFile(dump, 'utf8'));
    assert.equal(invocation.stdin, 'original prompt');
    assert.equal(invocation.env.SNAPSHOT_MARK, 'original');
    assert.ok(invocation.argv.includes('--original'));
    assert.ok(!invocation.argv.includes('--changed'));
    assert.ok(!invocation.argv.includes('--dangerously-skip-permissions'));
    const schemaArg = invocation.argv.find((arg: string) => arg.startsWith('--json-schema='));
    assert.match(schemaArg, /original/);
    assert.doesNotMatch(schemaArg, /changed/);
  });
});

it('pool owns queued nested data, harness accounting and copied caps', async () => {
  const options = { concurrency: 2, perHarness: { claude: 1 } };
  const { pool, started, finish } = controlledPool(options);
  const firstSpec: RunSpec = { harness: 'claude', prompt: 'first' };
  const first = pool.run(firstSpec);
  const schema = { properties: { value: { enum: ['original'] } } };
  const spec: RunSpec = {
    harness: 'claude',
    prompt: 'queued',
    env: { MARK: 'original' },
    addDirs: ['original'],
    extraArgs: ['original'],
    schema,
    sandbox: { kind: 'docker', mounts: ['original'], dockerArgs: ['original'] },
  };
  const queued = pool.run(spec);
  firstSpec.harness = 'codex';
  spec.harness = 'codex';
  spec.prompt = 'changed';
  spec.env!.MARK = 'changed';
  spec.addDirs![0] = 'changed';
  spec.extraArgs![0] = 'changed';
  (spec.sandbox as Exclude<RunSpec['sandbox'], false | undefined>).mounts![0] = 'changed';
  (spec.sandbox as Exclude<RunSpec['sandbox'], false | undefined>).dockerArgs![0] = 'changed';
  schema.properties.value.enum[0] = 'changed';
  options.perHarness.claude = 0;
  options.concurrency = 0;
  finish[0]!();
  await first.result;
  assert.deepEqual([pool.active, pool.queued], [1, 0]);
  const owned = started[1]!.spec;
  assert.equal(owned.harness, 'claude');
  assert.equal(owned.prompt, 'queued');
  assert.deepEqual(owned.env, { MARK: 'original' });
  assert.deepEqual(owned.addDirs, ['original']);
  assert.deepEqual(owned.extraArgs, ['original']);
  assert.deepEqual(owned.sandbox, { kind: 'docker', mounts: ['original'], dockerArgs: ['original'] });
  assert.deepEqual(owned.schema, { properties: { value: { enum: ['original'] } } });
  const after = pool.run({ harness: 'claude', prompt: 'after' });
  assert.equal(pool.queued, 1, 'release must use the original active harness');
  finish[1]!();
  await queued.result;
  assert.equal(started.length, 3);
  finish[2]!();
  await after.result;
  assert.equal(pool.active, 0);
});

it('queued cancellation uses and detaches the retained signal after the caller replaces it', async () => {
  const { pool, finish, started } = controlledPool();
  const first = pool.run({ harness: 'claude', prompt: 'first' });
  const controller = new AbortController();
  const replacement = new AbortController();
  const spec: RunSpec = { harness: 'claude', prompt: 'queued', signal: controller.signal };
  const queued = pool.run(spec);
  spec.signal = replacement.signal;
  controller.abort();
  assert.equal((await queued.result).error?.kind, 'aborted');
  assert.equal(pool.queued, 0);
  assert.equal(started.length, 1);
  assert.equal(getEventListeners(controller.signal, 'abort').length, 0);
  assert.equal(getEventListeners(replacement.signal, 'abort').length, 0);
  finish[0]!();
  await first.result;
});

it('started jobs detach queued listeners from the original signal after replacement', async () => {
  const { pool, finish } = controlledPool();
  const first = pool.run({ harness: 'claude', prompt: 'first' });
  const controller = new AbortController();
  const spec: RunSpec = { harness: 'claude', prompt: 'queued', signal: controller.signal };
  const queued = pool.run(spec);
  spec.signal = new AbortController().signal;
  finish[0]!();
  await first.result;
  assert.equal(getEventListeners(controller.signal, 'abort').length, 0);
  finish[1]!();
  await queued.result;
});

it('unsupported schemas resolve invalid_spec and exactly one done, for direct and pooled runs', async () => {
  const cyclic: Record<string, unknown> = {};
  cyclic.self = cyclic;
  const schemas = [
    cyclic,
    { value: 1n },
    { value: undefined },
    { value: () => {} },
    { value: NaN },
    { value: new Date() },
    { value: Symbol('x') },
    [],
  ];
  for (const schema of schemas) {
    const spec = fakeSpec({}, { schema: schema as RunSpec['schema'] });
    for (const agentRun of [run(spec), createPoolWithStarter({ concurrency: 1 }, runSnapshot).run(spec)]) {
      const result = await agentRun.result;
      assert.equal(result.error?.kind, 'invalid_spec');
      const events = await collect(agentRun);
      assert.equal(events.filter((event) => event.type === 'done').length, 1);
      assert.equal(events.at(-1)?.type, 'done');
    }
  }
});

it('run retains the live submitted AbortSignal after the caller replaces it', async () => {
  const original = new AbortController();
  const spec = fakeSpec({}, { signal: original.signal });
  const agentRun = run(spec);
  spec.signal = new AbortController().signal;
  original.abort();
  assert.equal((await agentRun.result).error?.kind, 'aborted');
  assert.equal(getEventListeners(original.signal, 'abort').length, 0);
});

it('pool snapshots preserve invalid environment and signal inputs for validation', async () => {
  for (const overrides of [{ env: ['invalid'] as unknown as RunSpec['env'] }, { signal: {} as AbortSignal }]) {
    const pool = createPoolWithStarter({ concurrency: 1 }, runSnapshot);
    const result = await pool.run(fakeSpec({}, overrides)).result;
    assert.equal(result.error?.kind, 'invalid_spec');
    assert.equal(pool.active, 0);
  }
});

it('a queued run retains its explicit local selection when the caller switches to Docker', async () => {
  const { pool, started, finish } = controlledPool({ concurrency: 1, perHarness: { claude: 1 } });
  const first = pool.run({ harness: 'claude', prompt: 'first' });
  const spec: RunSpec = { harness: 'claude', prompt: 'local', sandbox: false };
  const queued = pool.run(spec);
  spec.sandbox = { kind: 'docker' };
  assert.equal(started.length, 1);
  finish[0]!();
  await first.result;
  assert.equal(started[1]!.spec.sandbox, false);
  finish[1]!();
  await queued.result;
});
