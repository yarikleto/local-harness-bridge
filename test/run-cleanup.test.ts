import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const runnerUrl = new URL('../src/runner.ts', import.meta.url).href;
const fakeDocker = `#!${process.execPath}
const fs = require('node:fs');
const args = process.argv.slice(2);
const state = JSON.parse(fs.readFileSync(process.env.FAKE_STATE, 'utf8'));
state.calls.push(args);
if (args[0] === 'create') state.name = args[args.indexOf('--name') + 1];
if (args[0] === 'rm') state.removals++;
fs.writeFileSync(process.env.FAKE_STATE, JSON.stringify(state));
if (args[0] === 'create') {
  if ((state.mode === 'create-fail' || state.mode === 'preflight-create-fail')) { console.error('create failed after allocation'); process.exit(1); }
  if (state.mode === 'create-cancel' || state.mode === 'create-timeout' || state.mode === 'preflight-create-cancel') {
    setTimeout(() => { state.creationSettled = true; fs.writeFileSync(process.env.FAKE_STATE, JSON.stringify(state)); console.log(state.name); }, 350);
  } else console.log(state.name);
} else if (args[0] === 'start') {
  if (state.mode === 'start-fail') { console.error('start failed'); process.exit(7); }
  if (state.mode === 'preflight-fail') { console.error('not logged in'); process.exit(1); }
  if (args[1] === '-a' && state.mode === 'preflight-success') { console.log('Logged in using ChatGPT'); process.exit(0); }
  if (state.mode === 'cancel' || state.mode === 'preflight-cancel') setInterval(() => {}, 1000);
  else { console.log(JSON.stringify({type: 'thread.started', thread_id: 'session'})); console.log(JSON.stringify({type: 'item.completed', item: {type: 'agent_message', text: 'OK'}})); console.log(JSON.stringify({type: 'turn.completed', usage: {input_tokens: 0, output_tokens: 0}})); }
} else if (args[0] === 'rm') {
  if (state.mode === 'absent') { console.error('not found'); process.exit(1); }
  if (state.mode === 'retry' && state.removals >= 2 || state.mode === 'success' || state.mode === 'cancel' || state.mode === 'preflight-cancel' || state.mode === 'create-cancel' || state.mode === 'create-timeout' || state.mode === 'preflight-create-cancel') { console.log(args[2]); }
  else { console.error('daemon rejected removal'); process.exit(1); }
} else if (args[0] === 'ps') {
  if (state.mode !== 'absent') console.log(state.name);
}
`;

async function fixture(mode: string, cli = false, preAborted = false) {
  const dir = mkdtempSync(join(tmpdir(), 'llmb-run-cleanup-'));
  const stateFile = join(dir, 'state.json');
  writeFileSync(stateFile, JSON.stringify({ mode, removals: 0, calls: [] }));
  writeFileSync(join(dir, 'docker'), fakeDocker, { mode: 0o755 });
  const code = `
    import {run} from ${JSON.stringify(runnerUrl)};
    import fs from 'node:fs';
    const controller = new AbortController();
    if (${preAborted}) controller.abort();
    const agent = run({harness: 'codex', prompt: 'test', sandbox: {kind: 'docker'}, requireSubscription: ${mode.startsWith('preflight-')}, signal: controller.signal, timeoutMs: ${mode === 'create-timeout' ? '150' : 'undefined'}});
    if (${['cancel', 'preflight-cancel', 'create-cancel', 'preflight-create-cancel'].includes(mode)}) {
      const timer = setInterval(() => { const state = JSON.parse(fs.readFileSync(process.env.FAKE_STATE)); if (state.calls.some(args => args[0] === ${JSON.stringify(mode.includes('create-cancel') ? 'create' : 'start')})) { clearInterval(timer); agent.abort(); } }, 10);
    }
    const events = [];
    let stateAtDone;
    for await (const event of agent) { events.push(event); if (event.type === 'done') stateAtDone = JSON.parse(fs.readFileSync(process.env.FAKE_STATE)); }
    const result = await agent.result;
    console.log(JSON.stringify({result, events, same: events.at(-1).result === result, stateAtDone}));
  `;
  try {
    let output: { stdout: string; stderr: string; code: number | string | undefined };
    try {
      const result = await execute(
        process.execPath,
        cli
          ? ['src/cli.ts', 'run', '--harness', 'codex', 'test', '--docker', '--allow-api-keys', '--format', 'json']
          : ['--input-type=module', '-e', code],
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

for (const mode of ['fail', 'start-fail', 'create-fail', 'preflight-fail', 'preflight-create-fail']) {
  test(`${mode}: completion preserves primary error, reports cleanup failure, and follows cleanup`, async () => {
    const fixtureResult = await fixture(mode);
    assert.equal(fixtureResult.code, 0, fixtureResult.stderr);
    const output = JSON.parse(fixtureResult.stdout);
    assert.equal(output.result.ok, false);
    assert.equal(
      output.result.error?.kind,
      mode === 'fail' ? undefined : mode === 'preflight-fail' ? 'auth' : mode === 'start-fail' ? 'agent' : 'spawn',
    );
    assert.equal(output.result.cleanupIssues.length, 1);
    assert.equal(output.result.cleanupIssues[0].resource, 'container');
    assert.match(output.result.cleanupIssues[0].message, /daemon rejected removal/);
    assert.equal(output.same, true);
    assert.equal(output.events.at(-1).type, 'done');
    assert.equal(output.events.filter((event: { type: string }) => event.type === 'done').length, 1);
    assert.equal(output.stateAtDone.removals, 3);
    if (mode === 'preflight-fail')
      assert.equal(
        output.stateAtDone.calls.filter((args: string[]) => args[0] === 'create').length,
        1,
        'failed preflight must never create an agent container',
      );
  });
}

for (const [mode, removals] of [
  ['success', 1],
  ['absent', 1],
  ['retry', 2],
] as const) {
  test(`${mode}: confirmed cleanup succeeds before done`, async () => {
    const fixtureResult = await fixture(mode);
    assert.equal(fixtureResult.code, 0, fixtureResult.stderr);
    const output = JSON.parse(fixtureResult.stdout);
    assert.equal(output.result.ok, true);
    assert.equal(output.result.cleanupIssues, undefined);
    assert.equal(output.stateAtDone.removals, removals);
    assert.equal(fixtureResult.state.removals, removals, 'confirmed cleanup must release exit-hook tracking');
  });
}

test('cancellation cleans the container before its single aborted completion', async () => {
  const fixtureResult = await fixture('cancel');
  assert.equal(fixtureResult.code, 0, fixtureResult.stderr);
  const output = JSON.parse(fixtureResult.stdout);
  assert.equal(output.result.error.kind, 'aborted');
  assert.equal(output.result.cleanupIssues, undefined);
  assert.ok(output.stateAtDone.removals >= 1);
  assert.equal(output.events.filter((event: { type: string }) => event.type === 'done').length, 1);
});

test('a run aborted before preparation publishes one result without allocating a container', async () => {
  const fixtureResult = await fixture('success', false, true);
  const output = JSON.parse(fixtureResult.stdout);
  assert.equal(output.result.error.kind, 'aborted');
  assert.equal(output.same, true);
  assert.equal(output.events.filter((event: { type: string }) => event.type === 'done').length, 1);
  assert.equal(output.stateAtDone.calls.length, 0);
});

test('CLI execution success still exits unsuccessfully and describes failed cleanup', async () => {
  const fixtureResult = await fixture('fail', true);
  assert.equal(fixtureResult.code, 1, fixtureResult.stderr);
  const output = JSON.parse(fixtureResult.stdout);
  assert.equal(output.error, undefined);
  assert.equal(output.ok, false);
  assert.equal(output.cleanupIssues.length, 1);
  assert.match(fixtureResult.stderr, /cleanup container.*daemon rejected removal/);
  assert.doesNotMatch(fixtureResult.stderr, /undefined/);
});

test('a successful preflight with failed cleanup remains visible alongside agent cleanup', async () => {
  const fixtureResult = await fixture('preflight-success');
  assert.equal(fixtureResult.code, 0, fixtureResult.stderr);
  const output = JSON.parse(fixtureResult.stdout);
  assert.equal(output.result.error, undefined);
  assert.equal(output.result.ok, false);
  assert.equal(output.result.cleanupIssues.length, 2);
  assert.notEqual(output.result.cleanupIssues[0].name, output.result.cleanupIssues[1].name);
  assert.equal(output.stateAtDone.removals, 6);
});

test('cancellation during preflight cleans its container without launching the agent', async () => {
  const fixtureResult = await fixture('preflight-cancel');
  assert.equal(fixtureResult.code, 0, fixtureResult.stderr);
  const output = JSON.parse(fixtureResult.stdout);
  assert.equal(output.result.error.kind, 'aborted');
  assert.equal(output.result.cleanupIssues, undefined);
  assert.equal(output.stateAtDone.removals, 1);
  assert.equal(output.stateAtDone.calls.filter((args: string[]) => args[0] === 'create').length, 1);
  assert.equal(output.events.filter((event: { type: string }) => event.type === 'done').length, 1);
});

for (const mode of ['create-cancel', 'preflight-create-cancel', 'create-timeout']) {
  test(`${mode}: waits for creation settlement, confirms cleanup, and never starts`, async () => {
    const fixtureResult = await fixture(mode);
    assert.equal(fixtureResult.code, 0, fixtureResult.stderr);
    const output = JSON.parse(fixtureResult.stdout);
    assert.equal(output.result.error.kind, mode === 'create-timeout' ? 'timeout' : 'aborted');
    assert.equal(output.result.cleanupIssues, undefined);
    assert.equal(output.stateAtDone.creationSettled, true);
    assert.equal(output.stateAtDone.calls.filter((args: string[]) => args[0] === 'start').length, 0);
    assert.equal(output.stateAtDone.removals, 1);
    assert.equal(output.same, true);
  });
}
