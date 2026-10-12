import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { it } from 'node:test';
import { loadConfig, resolveSpec, loadSchema } from '../src/config.ts';
import { buildChildEnv } from '../src/env.ts';
import { copySchema, normalizeRunSpec, resolveBillingPolicy, validateRunSpec } from '../src/input-rules.ts';
import { snapshotRunSpec } from '../src/run-snapshot.ts';
import { runToCompletion } from '../src/runner.ts';
import type { RunSpec } from '../src/types.ts';
import { withTempDir } from './helpers/fake.ts';

it('preserves all nine explicit/default billing combinations and forwarding decisions', () => {
  for (const allowApiKeys of [undefined, false, true]) {
    for (const requireSubscription of [undefined, false, true]) {
      const policy = resolveBillingPolicy({ allowApiKeys, requireSubscription });
      assert.equal(policy.allowApiKeys, allowApiKeys === true);
      assert.equal(policy.requireSubscription, requireSubscription ?? allowApiKeys !== true);
      const env = buildChildEnv(
        { OPENAI_API_KEY: 'parent', CLAUDE_CODE_OAUTH_TOKEN: 'subscription' },
        { allowApiKeys: policy.allowApiKeys, extra: { ANTHROPIC_API_KEY: 'explicit' } },
      );
      assert.equal(env.OPENAI_API_KEY, allowApiKeys === true ? 'parent' : undefined);
      assert.equal(env.ANTHROPIC_API_KEY, allowApiKeys === true ? 'explicit' : undefined);
      assert.equal(env.CLAUDE_CODE_OAUTH_TOKEN, 'subscription');
      const resolved = normalizeRunSpec(
        { harness: 'claude', prompt: 'x', allowApiKeys, requireSubscription },
        '/origin',
      );
      assert.equal(resolved.requireSubscription, policy.requireSubscription);
      assert.equal(resolved.permission, 'read-only');
    }
  }
});

it('anchors submitted paths and binary to captured origin rather than the run cwd', () => {
  const snapshot = snapshotRunSpec({
    harness: 'claude',
    prompt: 'x',
    cwd: 'workspace',
    bin: './tool',
    addDirs: ['shared'],
    sandbox: { kind: 'docker', mounts: ['mounted'] },
  });
  const resolved = normalizeRunSpec(snapshot.spec, snapshot.origin!);
  assert.equal(resolved.cwd, join(snapshot.origin!, 'workspace'));
  assert.equal(resolved.bin, join(snapshot.origin!, 'tool'));
  assert.deepEqual(resolved.addDirs, [join(snapshot.origin!, 'shared')]);
  assert.deepEqual(resolved.sandbox?.mounts, [join(snapshot.origin!, 'mounted')]);
  assert.equal(normalizeRunSpec({ harness: 'claude', prompt: 'x', bin: 'tool' }, '/origin').bin, 'tool');
});

it('shares field errors across partial profiles and complete runs, while allowing incomplete profiles', async () => {
  await withTempDir(async (dir) => {
    const path = join(dir, 'c.json');
    for (const [key, value] of [
      ['harness', 'gemini'],
      ['effort', 'extreme'],
      ['permission', 'root'],
      ['timeoutMs', 0],
      ['env', { A: 1 }],
      ['addDirs', [1]],
      ['allowApiKeys', 'false'],
      ['sandbox', { kind: 'docker', cpus: 0 }],
      ['sandbox', true],
      ['sandbox', null],
      ['sandbox', 'docker'],
      ['sandbox', []],
    ] as const) {
      await writeFile(path, JSON.stringify({ defaults: { [key]: value } }));
      const problem = validateRunSpec({ harness: 'claude', prompt: 'x', [key]: value } as RunSpec);
      assert.equal(problem?.kind, 'invalid_spec');
      await assert.rejects(loadConfig([path]), (error: Error) => error.message.includes(problem!.message));
    }
    await writeFile(
      path,
      JSON.stringify({
        defaults: { ephemeral: true },
        profiles: { resume: { resume: '11111111-1111-1111-1111-111111111111' } },
      }),
    );
    const { config } = await loadConfig([path]);
    await assert.rejects(resolveSpec(config, 'resume', { harness: 'claude', prompt: 'x' }), /mutually exclusive/);
    const spec = await resolveSpec(config, 'resume', { harness: 'claude', prompt: 'x', ephemeral: false });
    assert.equal(validateRunSpec(spec), undefined);
  });
});

it('keeps filesystem checks in preparation while config and pure rules accept absent paths', async () => {
  const spec: RunSpec = { harness: 'claude', prompt: 'x', cwd: '/nonexistent/llmb-w8-directory' };
  assert.equal(validateRunSpec(spec), undefined);
  assert.equal((await resolveSpec({ defaults: {}, profiles: {} }, undefined, spec)).cwd, spec.cwd);
  const result = await runToCompletion(spec);
  assert.equal(result.error?.kind, 'invalid_spec');
  assert.match(result.error!.message, /not a directory/);
});

it('centralizes schema diagnostics and preserves unknown schema extensions', async () => {
  const schema = { type: 'object', 'x-provider-extension': { arbitrary: ['x', null, 1] } };
  assert.deepEqual(await loadSchema(JSON.stringify(schema)), copySchema(schema));
  const invalid = { value: undefined };
  const configError = await resolveSpec({ defaults: { harness: 'claude', schema: invalid }, profiles: {} }, undefined, {
    prompt: 'x',
  }).catch((error: Error) => error);
  assert.ok(configError instanceof Error);
  const result = await runToCompletion({ harness: 'claude', prompt: 'x', schema: invalid });
  assert.equal(result.error?.kind, 'invalid_spec');
  assert.ok(result.error!.message.includes(configError.message));
});

it('normalizes omitted sandbox to Docker and explicit false to local execution', () => {
  const spec: RunSpec = { harness: 'codex', prompt: 'hello' };
  assert.deepEqual(normalizeRunSpec(spec, '/origin').sandbox, { kind: 'docker' });
  assert.equal(normalizeRunSpec({ ...spec, sandbox: false }, '/origin').sandbox, undefined);
  assert.equal(validateRunSpec({ ...spec, sandbox: false }), undefined);
});
