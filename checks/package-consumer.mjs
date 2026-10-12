import assert from 'node:assert/strict';
import * as bridge from 'cli-llm-bridge';

const existingExports = [
  'run',
  'runToCompletion',
  'createPool',
  'ConfigError',
  'configPaths',
  'loadConfig',
  'loadSchema',
  'resolveSpec',
  'doctor',
  'doctorDocker',
  'collectOrphanContainers',
  'createWorktree',
  'listWorktrees',
  'pruneWorktrees',
  'removeWorktree',
  'WorktreeError',
  'buildChildEnv',
  'HARNESSES',
  'PERMISSIONS',
  'EFFORTS',
  'ERROR_KINDS',
  'DockerCleanupError',
  'isSuccessfulResult',
];
for (const name of existingExports) assert.ok(name in bridge, `missing root export: ${name}`);
const spec = { harness: 'claude', prompt: '' }; // invalid, so no providers or credentials are needed
const agent = bridge.run(spec);
const result = await agent.result;
assert.equal(result.ok, false);
assert.equal(bridge.isSuccessfulResult(result), false);
assert.equal(result.error.kind, 'invalid_spec');
assert.equal(result.harness, 'claude');
assert.equal(result.text, '');
assert.equal(result.exitCode, null);
assert.equal(result.signal, null);
assert.equal(typeof result.durationMs, 'number');
assert.equal(typeof result.stderr, 'string');
const events = [];
for await (const event of agent) events.push(event);
assert.deepEqual(
  events.map(({ type }) => type),
  ['error', 'done'],
);
assert.equal(events.at(-1).result, result);
assert.deepEqual(events[0].error, result.error);
assert.equal((await bridge.runToCompletion(spec)).error.kind, 'invalid_spec');
const pool = bridge.createPool({ concurrency: 1 });
assert.equal((await pool.run(spec).result).error.kind, 'invalid_spec');
assert.equal(pool.active, 0);
assert.equal(pool.queued, 0);
assert.equal(bridge.buildChildEnv({ OPENAI_API_KEY: 'private', PATH: '/bin' }).OPENAI_API_KEY, undefined);
console.log('External ESM consumer passed.');
