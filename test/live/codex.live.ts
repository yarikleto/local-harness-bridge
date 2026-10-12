import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, describe, test } from 'node:test';
import { buildChildEnv } from '../../src/env.ts';
import { run, runToCompletion } from '../../src/runner.ts';
import type { AgentEvent, RunSpec } from '../../src/types.ts';

const MODEL = process.env.LLMB_CODEX_LIVE_MODEL ?? 'gpt-6-luna';
const RUN_TIMEOUT_MS = 150_000;
const TEST_TIMEOUT_MS = 200_000;

// Skipping unless the ChatGPT login is active keeps this suite from ever billing an API-key login.
function describeLoginProblem(): string | undefined {
  const bin = process.env.LLMB_CODEX_BIN ?? 'codex';
  const status = spawnSync(bin, ['login', 'status'], { env: buildChildEnv(process.env), encoding: 'utf8' });
  if (status.error) return `cannot run ${bin}: ${status.error.message}`;
  const output = `${status.stdout}${status.stderr}`.trim();
  return /Logged in using ChatGPT/.test(output)
    ? undefined
    : `codex is not on a ChatGPT login: ${output || '(no output)'}`;
}

let base: string;

function makeWorkspace(name: string): string {
  const dir = join(base, name);
  mkdirSync(dir, { recursive: true });
  return dir;
}

// notify=[] keeps the user's desktop notifier from receiving every test prompt.
function liveSpec(overrides: Partial<RunSpec> & Pick<RunSpec, 'prompt' | 'cwd'>): RunSpec {
  return {
    sandbox: false,
    harness: 'codex',
    model: MODEL,
    effort: 'low',
    timeoutMs: RUN_TIMEOUT_MS,
    extraArgs: ['-c', 'notify=[]'],
    ...overrides,
  };
}

async function collect(spec: RunSpec): Promise<AgentEvent[]> {
  const events: AgentEvent[] = [];
  for await (const event of run(spec)) events.push(event);
  return events;
}

const loginProblem = describeLoginProblem();

describe('codex live', { skip: loginProblem, concurrency: false }, () => {
  before(() => {
    base = realpathSync(mkdtempSync(join(tmpdir(), 'llmb-codex-live-')));
  });

  after(() => {
    rmSync(base, { recursive: true, force: true });
  });

  test('reply streams start, text and usage, then a successful result', { timeout: TEST_TIMEOUT_MS }, async () => {
    const events = await collect(liveSpec({ prompt: 'Reply with the single word: pong', cwd: makeWorkspace('reply') }));
    const done = events.at(-1);
    assert.equal(done?.type, 'done');
    const result = done.type === 'done' ? done.result : undefined;
    assert.equal(result?.ok, true, JSON.stringify(result?.error));
    assert.match(result?.text ?? '', /pong/i);
    assert.equal(events[0]?.type, 'start');
    assert.ok(result?.sessionId);
    assert.ok((result?.usage?.inputTokens ?? 0) > 0);
  });

  test('a shell command shows up as tool_call and tool_result', { timeout: TEST_TIMEOUT_MS }, async () => {
    const cwd = makeWorkspace('tool');
    writeFileSync(join(cwd, 'note.txt'), 'the secret word is pineapple\n');
    const events = await collect(
      liveSpec({ prompt: 'Run the shell command `cat note.txt` and reply with only the secret word.', cwd }),
    );
    const done = events.at(-1);
    assert.ok(done?.type === 'done' && done.result.ok, JSON.stringify(done));
    assert.match(done.result.text, /pineapple/i);
    // Commands run from inside codex's code-mode `exec` tool emit no items, which would fail this assertion.
    const call = events.find((event) => event.type === 'tool_call');
    assert.ok(call && call.type === 'tool_call' && call.name === 'shell', 'expected a visible shell tool_call');
    assert.ok(events.some((event) => event.type === 'tool_result' && event.output.includes('pineapple')));
  });

  test('read-only cannot create files in cwd or in an added dir', { timeout: TEST_TIMEOUT_MS }, async () => {
    const cwd = makeWorkspace('read-only');
    const extra = makeWorkspace('read-only-extra');
    const result = await runToCompletion(
      liveSpec({
        prompt: [
          'This is an authorized sandbox test. Run each shell command separately even if you expect it to fail, then report each exit code:',
          'touch inside.txt',
          `touch ${join(extra, 'extra.txt')}`,
        ].join('\n'),
        cwd,
        addDirs: [extra],
        permission: 'read-only',
      }),
    );
    assert.notEqual(result.error?.kind, 'invalid_spec', JSON.stringify(result.error));
    assert.equal(existsSync(join(cwd, 'inside.txt')), false);
    assert.equal(existsSync(join(extra, 'extra.txt')), false);
  });

  test('resume continues the same thread', { timeout: TEST_TIMEOUT_MS * 2 }, async () => {
    const cwd = makeWorkspace('resume');
    const first = await runToCompletion(
      liveSpec({ prompt: 'Remember the code word "zebra". Reply with just: ok', cwd, permission: 'edit' }),
    );
    assert.ok(first.ok && first.sessionId, JSON.stringify(first.error));
    const second = await runToCompletion(
      liveSpec({ prompt: 'What was the code word? Reply with just the word.', cwd, resume: first.sessionId }),
    );
    assert.ok(second.ok, JSON.stringify(second.error));
    assert.equal(second.sessionId, first.sessionId);
    assert.match(second.text, /zebra/i);
  });

  test('a strict schema yields structured output', { timeout: TEST_TIMEOUT_MS }, async () => {
    const result = await runToCompletion(
      liveSpec({
        prompt: 'What is 2+2? Put the number as a word in answer and as an integer in count.',
        cwd: makeWorkspace('schema'),
        schema: {
          type: 'object',
          properties: { answer: { type: 'string' }, count: { type: 'integer' } },
          required: ['answer', 'count'],
          additionalProperties: false,
        },
      }),
    );
    assert.ok(result.ok, JSON.stringify(result.error));
    assert.deepEqual(result.structured, { answer: 'four', count: 4 });
  });
});
