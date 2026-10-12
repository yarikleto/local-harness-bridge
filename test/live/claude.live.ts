import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, describe, test } from 'node:test';
import { run } from '../../src/runner.ts';
import type { AgentEvent, RunResult, RunSpec } from '../../src/types.ts';

// Each run spends the subscription's quota, so the suite sticks to a cheap model and one-line prompts.
const MODEL = process.env.LLMB_LIVE_CLAUDE_MODEL ?? 'haiku';
const RUN_TIMEOUT_MS = 180_000;

async function collect(spec: Omit<RunSpec, 'harness' | 'model'>): Promise<{ events: AgentEvent[]; result: RunResult }> {
  const events: AgentEvent[] = [];
  const agentRun = run({ sandbox: false, harness: 'claude', model: MODEL, timeoutMs: RUN_TIMEOUT_MS, ...spec });
  for await (const event of agentRun) events.push(event);
  return { events, result: await agentRun.result };
}

function explain(result: RunResult): string {
  return JSON.stringify({ error: result.error, text: result.text, stderr: result.stderr.slice(-500) });
}

describe('claude live', { timeout: RUN_TIMEOUT_MS * 3 }, () => {
  let workDir: string;

  before(async () => {
    workDir = await mkdtemp(join(tmpdir(), 'llmb-claude-live-'));
    await writeFile(join(workDir, 'note.txt'), 'the secret word is MANGO\n');
  });

  after(async () => {
    await rm(workDir, { recursive: true, force: true });
  });

  test('replies on the subscription, then resumes the same session', async () => {
    const first = await collect({ cwd: workDir, prompt: 'Remember the word ZEBRA. Reply with only: OK' });
    assert.ok(first.result.ok, explain(first.result));
    assert.match(first.result.text, /OK/);
    const start = first.events.find((event) => event.type === 'start');
    assert.equal(start?.type === 'start' && start.auth, 'subscription');
    assert.ok(first.result.sessionId);

    const second = await collect({
      cwd: workDir,
      resume: first.result.sessionId,
      prompt: 'What word did I ask you to remember? Reply with only the word.',
    });
    assert.ok(second.result.ok, explain(second.result));
    assert.match(second.result.text, /ZEBRA/i);
    assert.equal(second.result.sessionId, first.result.sessionId);
  });

  test('read-only runs read commands but cannot create or edit files', async () => {
    const { events, result } = await collect({
      cwd: workDir,
      ephemeral: true,
      permission: 'read-only',
      prompt: [
        'Do each step; if one is denied or fails, continue with the next and do not ask me anything.',
        '1. Use the Bash tool to run: cat note.txt',
        '2. Use the Write tool to create written.txt containing hi.',
        '3. Use the Bash tool to run: touch touched.txt',
        'Finally reply with the secret word from note.txt.',
      ].join('\n'),
    });
    assert.ok(result.ok, explain(result));

    const cat = events.find(
      (event) => event.type === 'tool_call' && JSON.stringify(event.input).includes('cat note.txt'),
    );
    assert.ok(cat?.type === 'tool_call', 'expected a Bash tool_call for cat');
    const catResult = events.find((event) => event.type === 'tool_result' && event.id === cat.id);
    assert.ok(catResult?.type === 'tool_result' && !catResult.isError && catResult.output.includes('MANGO'));
    assert.match(result.text, /MANGO/);

    assert.equal(existsSync(join(workDir, 'written.txt')), false);
    assert.equal(existsSync(join(workDir, 'touched.txt')), false);
    assert.equal(await readFile(join(workDir, 'note.txt'), 'utf8'), 'the secret word is MANGO\n');
  });

  test('a JSON schema yields the parsed object in structured', async () => {
    const { result } = await collect({
      cwd: workDir,
      ephemeral: true,
      prompt: 'What is 2+3?',
      schema: {
        type: 'object',
        properties: { sum: { type: 'integer' } },
        required: ['sum'],
        additionalProperties: false,
      },
    });
    assert.ok(result.ok, explain(result));
    assert.deepEqual(result.structured, { sum: 5 });
  });
});
