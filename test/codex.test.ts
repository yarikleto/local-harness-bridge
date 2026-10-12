import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, describe, test } from 'node:test';
import { codexAdapter } from '../src/adapters/codex.ts';
import { EFFORTS, type AgentEvent, type ParsedOutcome, type ResolvedSpec } from '../src/types.ts';

const FIXTURE_DIR = new URL('./fixtures/codex/', import.meta.url);
const tmpDirs: string[] = [];

after(() => {
  for (const dir of tmpDirs) rmSync(dir, { recursive: true, force: true });
});

function makeSpec(overrides: Partial<ResolvedSpec> = {}): ResolvedSpec {
  return { harness: 'codex', prompt: 'hi', permission: 'read-only', requireSubscription: false, ...overrides };
}

function makeTmpDir(): string {
  const dir = mkdtempSync(join(tmpdir(), 'llmb-codex-test-'));
  tmpDirs.push(dir);
  return dir;
}

function readFixture(name: string): string {
  return readFileSync(new URL(name, FIXTURE_DIR), 'utf8');
}

function fixtureLines(name: string): string[] {
  return readFixture(name)
    .split('\n')
    .filter((line) => line.trim() !== '');
}

function parseFixture(
  name: string,
  overrides: Partial<ResolvedSpec> = {},
): { events: AgentEvent[]; outcome: ParsedOutcome } {
  const parser = codexAdapter.createParser(makeSpec(overrides));
  const events = fixtureLines(name).flatMap((line) => parser.parseLine(line));
  return { events, outcome: parser.finish() };
}

function stripRaw(events: AgentEvent[]): unknown[] {
  return events.map((event) => {
    if (event.type === 'unknown') return { type: 'unknown' };
    const { raw: _raw, ...rest } = event as AgentEvent & { raw?: unknown };
    return rest;
  });
}

function ofType<T extends AgentEvent['type']>(events: AgentEvent[], type: T): Extract<AgentEvent, { type: T }>[] {
  return events.filter((event): event is Extract<AgentEvent, { type: T }> => event.type === type);
}

function buildArgs(overrides: Partial<ResolvedSpec> = {}): string[] {
  return codexAdapter.buildInvocation(makeSpec(overrides), makeTmpDir()).args;
}

function configOverride(args: string[], key: string): string | undefined {
  const index = args.findIndex((arg, i) => args[i - 1] === '-c' && arg.startsWith(`${key}=`));
  return index === -1 ? undefined : args[index]?.slice(key.length + 1);
}

describe('codex parser on captured fixtures', () => {
  test('every event carries the JSON line it came from', () => {
    const jsonlFixtures = readdirSync(FIXTURE_DIR).filter((name) => name.endsWith('.jsonl'));
    assert.ok(jsonlFixtures.length >= 10);
    for (const name of jsonlFixtures) {
      const parser = codexAdapter.createParser(makeSpec());
      for (const line of fixtureLines(name)) {
        for (const event of parser.parseLine(line)) {
          assert.ok('raw' in event, `${name}: ${event.type} has no raw`);
          assert.deepEqual(event.raw, JSON.parse(line), `${name}: raw differs from its line`);
        }
      }
    }
  });

  test('plain reply', () => {
    const { events, outcome } = parseFixture('reply-ok.jsonl');
    assert.deepEqual(stripRaw(events), [
      { type: 'start', harness: 'codex', sessionId: '00000000-0000-4000-8000-000000000259', model: undefined },
      { type: 'text', text: 'OK' },
      { type: 'usage', usage: { inputTokens: 17329, cachedInputTokens: 13184, outputTokens: 5, reasoningTokens: 0 } },
    ]);
    assert.deepEqual(outcome, {
      text: 'OK',
      sessionId: '00000000-0000-4000-8000-000000000259',
      structured: undefined,
      usage: { inputTokens: 17329, cachedInputTokens: 13184, outputTokens: 5, reasoningTokens: 0 },
      error: undefined,
      sawTerminalEvent: true,
    });
  });

  test('start reports the requested model and leaves auth unknown', () => {
    const { events, outcome } = parseFixture('system-prompt-uppercase.jsonl', { model: 'gpt-6-luna' });
    const [start] = ofType(events, 'start');
    assert.equal(start?.model, 'gpt-6-luna');
    assert.equal(start?.auth, undefined);
    assert.equal(outcome.text, 'HELLO THERE');
  });

  test('command execution becomes one tool_call and one tool_result', () => {
    const { events, outcome } = parseFixture('tool-call.jsonl');
    assert.deepEqual(stripRaw(events).slice(1, 4), [
      { type: 'tool_call', id: 'item_0', name: 'shell', input: { command: "/bin/zsh -lc 'cat note.txt'" } },
      { type: 'tool_result', id: 'item_0', output: 'the secret word is pineapple\n', isError: false },
      { type: 'text', text: 'pineapple' },
    ]);
    assert.equal(ofType(events, 'tool_call').length, 1);
    assert.equal(outcome.text, 'pineapple');
    assert.equal(outcome.error, undefined);
  });

  test('a shell write under workspace-write is an ordinary successful command', () => {
    const { events } = parseFixture('edit-shell-write.jsonl');
    const [result] = ofType(events, 'tool_result');
    assert.deepEqual({ output: result?.output, isError: result?.isError }, { output: '', isError: false });
  });

  test('file_change reports the changed paths', () => {
    const { events, outcome } = parseFixture('file-change.jsonl');
    const changes = [{ path: '/tmp/llmb-live/r6/greeting.txt', kind: 'add' }];
    assert.deepEqual(stripRaw(ofType(events, 'tool_call')), [
      { type: 'tool_call', id: 'item_0', name: 'apply_patch', input: { changes } },
    ]);
    assert.deepEqual(stripRaw(ofType(events, 'tool_result')), [
      { type: 'tool_result', id: 'item_0', output: 'add /tmp/llmb-live/r6/greeting.txt', isError: false },
    ]);
    assert.equal(outcome.text, 'done');
  });

  test('commentary messages are streamed and the last message is the answer', () => {
    // Code-mode tool calls (the JS `exec` tool) emit no items, so this read-only run shows no tool events at all.
    const { events, outcome } = parseFixture('read-only-code-mode.jsonl');
    assert.equal(ofType(events, 'text').length, 2);
    assert.equal(ofType(events, 'tool_call').length, 0);
    assert.match(outcome.text, /^Both commands were run separately/);
    assert.match(outcome.text, /Operation not permitted/);
  });

  test('resumed runs report the original thread id', () => {
    const original = parseFixture('edit-shell-write.jsonl').outcome.sessionId;
    const resumed = parseFixture('resume-read-only.jsonl').outcome.sessionId;
    assert.ok(original);
    assert.equal(resumed, original);
    assert.equal(
      parseFixture('resume-new-cwd.jsonl').outcome.sessionId,
      parseFixture('file-change.jsonl').outcome.sessionId,
    );
  });

  test('a stream cut off by abort has no terminal event and no parser error', () => {
    const { events, outcome } = parseFixture('aborted-mid-command.jsonl');
    assert.deepEqual(
      events.map((event) => event.type),
      ['start', 'text', 'tool_call'],
    );
    assert.equal(outcome.sawTerminalEvent, false);
    assert.equal(outcome.error, undefined);
    assert.equal(outcome.sessionId, '00000000-0000-4000-8000-000000000251');
  });

  test('schema run yields the parsed answer', () => {
    const { outcome } = parseFixture('schema-ok.jsonl', { schema: { type: 'object' } });
    assert.deepEqual(outcome.structured, { answer: 'four', count: 4 });
    assert.equal(outcome.error, undefined);
  });

  test('a non-strict schema is a schema error with the strict-mode rule spelled out', () => {
    const { events, outcome } = parseFixture('schema-not-strict.jsonl', { schema: { type: 'object' } });
    const errors = ofType(events, 'error');
    assert.equal(errors.length, 1, 'the turn.failed duplicate of the error line is folded');
    assert.equal(outcome.error?.kind, 'schema');
    assert.match(outcome.error?.message ?? '', /^Invalid schema for response_format 'codex_output_schema'/);
    assert.match(outcome.error?.message ?? '', /"additionalProperties": false/);
    assert.equal(outcome.structured, undefined);
    assert.equal(outcome.sawTerminalEvent, true);
  });

  test('an effort the model rejects is an invalid spec with the API message unwrapped', () => {
    const { events, outcome } = parseFixture('effort-unsupported.jsonl');
    assert.deepEqual(stripRaw(ofType(events, 'error')), [
      {
        type: 'error',
        error: {
          kind: 'invalid_spec',
          message:
            "Unsupported value: 'minimal' is not supported with the 'gpt-6-luna' model. Supported values are: 'none', 'low', 'medium', 'high', 'xhigh', and 'max'.",
        },
      },
    ]);
    assert.equal(outcome.error?.kind, 'invalid_spec');
  });

  test('an unknown model is an invalid spec; the metadata warning does not decide the outcome', () => {
    const { events, outcome } = parseFixture('model-invalid.jsonl');
    assert.deepEqual(
      ofType(events, 'error').map((event) => event.error.kind),
      ['agent', 'invalid_spec'],
    );
    assert.deepEqual(outcome.error, {
      kind: 'invalid_spec',
      message: "The 'no-such-model-xyz' model is not supported when using Codex with a ChatGPT account.",
    });
  });

  test('reasoning summaries become reasoning events', () => {
    const { events, outcome } = parseFixture('reasoning.jsonl');
    assert.deepEqual(stripRaw(ofType(events, 'reasoning')), [
      { type: 'reasoning', text: "**Checking 391's factors**" },
    ]);
    assert.equal(outcome.usage?.reasoningTokens, 42);
    assert.match(outcome.text, /17 \\times 23/);
  });

  test('a rejected API key is an auth failure after the reconnect attempts', () => {
    const { events, outcome } = parseFixture('api-key-invalid.jsonl');
    const errorLines = fixtureLines('api-key-invalid.jsonl').filter((line) => JSON.parse(line).type === 'error').length;
    const errors = ofType(events, 'error');
    assert.equal(errors.length, errorLines + 1, 'one per error line plus the transport warning item');
    assert.ok(errors.every((event) => event.error.kind === 'auth'));
    assert.equal(outcome.error?.kind, 'auth');
    assert.match(outcome.error?.message ?? '', /Incorrect API key provided/);
  });
});

describe('codex parser edge cases', () => {
  const parse = (lines: unknown[], overrides: Partial<ResolvedSpec> = {}) => {
    const parser = codexAdapter.createParser(makeSpec(overrides));
    const events = lines.flatMap((line) => parser.parseLine(typeof line === 'string' ? line : JSON.stringify(line)));
    return { events, outcome: parser.finish() };
  };

  test('a non-JSON line is unknown and keeps the line', () => {
    assert.deepEqual(parse(['Reading prompt from stdin...']).events, [
      { type: 'unknown', raw: 'Reading prompt from stdin...' },
    ]);
  });

  test('unrecognized event and item types are unknown', () => {
    const { events } = parse([
      { type: 'thread.compacted' },
      { type: 'item.started', item: { id: 'item_9', type: 'collab_tool_call' } },
      { type: 'item.completed', item: { id: 'item_9', type: 'collab_tool_call' } },
    ]);
    assert.deepEqual(
      events.map((event) => event.type),
      ['unknown', 'unknown', 'unknown'],
    );
  });

  test('todo_list progress is kept as unknown; tool item updates are dropped', () => {
    const todo = { id: 'item_1', type: 'todo_list', items: [{ text: 'step', completed: false }] };
    const { events } = parse([
      { type: 'item.started', item: todo },
      { type: 'item.updated', item: { ...todo, items: [{ text: 'step', completed: true }] } },
      { type: 'item.updated', item: { id: 'item_2', type: 'command_execution', command: 'ls', status: 'in_progress' } },
    ]);
    assert.deepEqual(
      events.map((event) => event.type),
      ['unknown', 'unknown'],
    );
  });

  test('failed and declined tool items are errors', () => {
    const { events } = parse([
      {
        type: 'item.completed',
        item: {
          id: 'a',
          type: 'command_execution',
          command: 'false',
          aggregated_output: '',
          exit_code: 1,
          status: 'failed',
        },
      },
      { type: 'item.completed', item: { id: 'b', type: 'file_change', changes: [], status: 'declined' } },
      {
        type: 'item.completed',
        item: {
          id: 'c',
          type: 'mcp_tool_call',
          server: 'docs',
          tool: 'search',
          arguments: { q: 'x' },
          result: null,
          error: { message: 'boom' },
          status: 'failed',
        },
      },
    ]);
    assert.deepEqual(
      ofType(events, 'tool_result').map((event) => [event.id, event.isError, event.output]),
      [
        ['a', true, ''],
        ['b', true, ''],
        ['c', true, 'boom'],
      ],
    );
    assert.deepEqual(
      ofType(events, 'tool_call').map((event) => event.name),
      ['shell', 'apply_patch', 'docs.search'],
    );
  });

  test('mcp results are flattened from their content blocks', () => {
    const { events } = parse([
      {
        type: 'item.completed',
        item: {
          id: 'm',
          type: 'mcp_tool_call',
          server: 'docs',
          tool: 'search',
          arguments: {},
          result: {
            content: [
              { type: 'text', text: 'line one' },
              { type: 'text', text: 'line two' },
            ],
          },
          error: null,
          status: 'completed',
        },
      },
    ]);
    assert.equal(ofType(events, 'tool_result')[0]?.output, 'line one\nline two');
  });

  test('a reconnect error followed by a completed turn is not a failure', () => {
    const { events, outcome } = parse([
      { type: 'thread.started', thread_id: 't' },
      { type: 'error', message: 'Reconnecting... 1/5 (stream disconnected before completion)' },
      { type: 'item.completed', item: { id: 'item_0', type: 'agent_message', text: 'fine' } },
      { type: 'turn.completed', usage: { input_tokens: 1, output_tokens: 1 } },
    ]);
    assert.equal(ofType(events, 'error').length, 1);
    assert.equal(outcome.error, undefined);
    assert.equal(outcome.text, 'fine');
  });

  test('a stream error without a terminal event becomes the outcome', () => {
    const { outcome } = parse([{ type: 'error', message: "You've hit your usage limit. Try again later." }]);
    assert.equal(outcome.sawTerminalEvent, false);
    assert.equal(outcome.error?.kind, 'rate_limit');
  });

  test('a turn.failed that differs from the last error line is still reported', () => {
    const { events, outcome } = parse([
      { type: 'error', message: 'Reconnecting... 1/5 (timeout)' },
      { type: 'turn.failed', error: { message: 'stream disconnected' } },
    ]);
    assert.equal(ofType(events, 'error').length, 2);
    assert.deepEqual(outcome.error, { kind: 'agent', message: 'stream disconnected' });
  });

  test('API errors map by status when the message is not specific', () => {
    const body = (status: number, message: string) =>
      JSON.stringify({ type: 'error', status, error: { type: 'x', message } });
    assert.equal(parse([{ type: 'turn.failed', error: { message: body(401, 'nope') } }]).outcome.error?.kind, 'auth');
    assert.equal(
      parse([{ type: 'turn.failed', error: { message: body(429, 'slow down') } }]).outcome.error?.kind,
      'rate_limit',
    );
    assert.deepEqual(parse([{ type: 'turn.failed', error: { message: body(500, 'oops') } }]).outcome.error, {
      kind: 'agent',
      message: 'oops',
    });
  });

  test('a schema run whose answer is not JSON is a schema error', () => {
    const { outcome } = parse(
      [
        { type: 'item.completed', item: { id: 'item_0', type: 'agent_message', text: 'not json' } },
        { type: 'turn.completed', usage: {} },
      ],
      { schema: { type: 'object' } },
    );
    assert.equal(outcome.error?.kind, 'schema');
  });
});

describe('codex classifyFailure on stderr', () => {
  test('an unknown resume id is an invalid spec', () => {
    const error = codexAdapter.classifyFailure({ exitCode: 1, stderr: readFixture('resume-missing.stderr.txt') });
    assert.equal(error?.kind, 'invalid_spec');
    assert.match(error?.message ?? '', /no rollout found for thread id 00000000-0000-4000-8000-000000000260/);
  });

  test('forced ChatGPT login meeting an API key is a billing failure that names the lost login', () => {
    const error = codexAdapter.classifyFailure({ exitCode: 1, stderr: readFixture('forced-login-logout.stderr.txt') });
    assert.equal(error?.kind, 'billing');
    assert.match(error?.message ?? '', /codex login/);
  });

  test('logged-out and unrecognized stderr', () => {
    assert.equal(codexAdapter.classifyFailure({ exitCode: 1, stderr: 'Not logged in' })?.kind, 'auth');
    assert.equal(codexAdapter.classifyFailure({ exitCode: 1, stderr: 'something else broke' }), undefined);
  });
});

describe('codex buildInvocation', () => {
  const HEAD = ['exec', '--json', '--skip-git-repo-check', '--color', 'never'];

  test('read-only default sends the prompt over stdin', () => {
    const invocation = codexAdapter.buildInvocation(makeSpec({ prompt: '--help\nline two ✓' }), makeTmpDir());
    assert.deepEqual(invocation.args, [...HEAD, '-s', 'read-only', '-c', 'approval_policy="never"', '-']);
    assert.equal(invocation.stdin, '--help\nline two ✓');
  });

  test('permission levels', () => {
    const tmpDir = makeTmpDir();
    const edit = codexAdapter.buildInvocation(makeSpec({ permission: 'edit' }), tmpDir);
    assert.deepEqual(edit.args, [
      ...HEAD,
      '-s',
      'workspace-write',
      '-c',
      'approval_policy="never"',
      '-c',
      'sandbox_workspace_write.exclude_slash_tmp=true',
      '-c',
      'sandbox_workspace_write.exclude_tmpdir_env_var=true',
      '--add-dir',
      join(tmpDir, 'tmp'),
      '-',
    ]);
    assert.deepEqual(edit.env, { TMPDIR: join(tmpDir, 'tmp') });
    assert.ok(existsSync(join(tmpDir, 'tmp')), 'the per-run TMPDIR must exist before codex starts');
    assert.deepEqual(buildArgs({ permission: 'full' }), [...HEAD, '--dangerously-bypass-approvals-and-sandbox', '-']);
  });

  test("inside a docker sandbox every level bypasses codex's own sandbox, which cannot start there", () => {
    for (const permission of ['read-only', 'edit', 'full'] as const) {
      const invocation = codexAdapter.buildInvocation(
        makeSpec({ permission, sandbox: { kind: 'docker' } }),
        makeTmpDir(),
      );
      assert.deepEqual(invocation.args, [...HEAD, '--dangerously-bypass-approvals-and-sandbox', '-'], permission);
      assert.equal(invocation.env, undefined, permission);
    }
  });

  test('model, cwd, addDirs and ephemeral', () => {
    const args = buildArgs({ model: 'gpt-6-luna', cwd: '/w', addDirs: ['/a', '/b'], ephemeral: true });
    assert.deepEqual(args.slice(HEAD.length + 4), [
      '-m',
      'gpt-6-luna',
      '-C',
      '/w',
      '--add-dir',
      '/a',
      '--add-dir',
      '/b',
      '--ephemeral',
      '-',
    ]);
  });

  test('every effort maps to a value the API accepts', () => {
    const expected = { minimal: 'low', low: 'low', medium: 'medium', high: 'high', xhigh: 'xhigh', max: 'max' };
    for (const effort of EFFORTS) {
      assert.equal(configOverride(buildArgs({ effort }), 'model_reasoning_effort'), `"${expected[effort]}"`, effort);
    }
  });

  test('systemPrompt becomes a TOML-escaped developer_instructions override', () => {
    const systemPrompt = 'Say "hi"\nthen \\ stop — ✓';
    const override = configOverride(buildArgs({ systemPrompt }), 'developer_instructions');
    assert.equal(JSON.parse(override ?? 'null'), systemPrompt);
  });

  test('schema is written to the run tmp dir', () => {
    const tmpDir = makeTmpDir();
    const schema = {
      type: 'object',
      properties: { a: { type: 'string' } },
      required: ['a'],
      additionalProperties: false,
    };
    const { args } = codexAdapter.buildInvocation(makeSpec({ schema }), tmpDir);
    const schemaPath = args[args.indexOf('--output-schema') + 1] ?? '';
    assert.equal(schemaPath, join(tmpDir, 'output-schema.json'));
    assert.deepEqual(JSON.parse(readFileSync(schemaPath, 'utf8')), schema);
  });

  test('places extraArgs before adapter permission overrides', () => {
    const args = buildArgs({ extraArgs: ['-c', 'notify=[]', '-c', 'approval_policy="on-request"'] });
    assert.deepEqual(args, [
      ...HEAD,
      '-c',
      'notify=[]',
      '-c',
      'approval_policy="on-request"',
      '-s',
      'read-only',
      '-c',
      'approval_policy="never"',
      '-',
    ]);
  });

  test('subscription-only runs pin the built-in provider after extraArgs, so the ChatGPT login is what gets billed', () => {
    const args = buildArgs({ requireSubscription: true, extraArgs: ['-c', 'model_provider="thirdparty"'] });
    const pins = args.flatMap((arg, i) => (args[i - 1] === '-c' && arg.startsWith('model_provider=') ? [i] : []));
    assert.equal(args[pins.at(-1)!], 'model_provider="openai"');
    assert.ok(pins.at(-1)! > args.indexOf('model_provider="thirdparty"'));
    assert.equal(configOverride(buildArgs({ requireSubscription: false }), 'model_provider'), undefined);
  });

  test('a repeated flag from extraArgs is reported as invalid_spec', () => {
    const error = codexAdapter.classifyFailure({
      exitCode: 2,
      stderr:
        "error: the argument '--sandbox <SANDBOX_MODE>' cannot be used multiple times\n\nUsage: codex exec [OPTIONS] [PROMPT]\n",
    });
    assert.equal(error?.kind, 'invalid_spec');
  });

  test('resume puts every exec option before the subcommand', () => {
    const args = buildArgs({
      resume: '00000000-0000-4000-8000-000000000253',
      permission: 'edit',
      model: 'gpt-6-luna',
      effort: 'low',
      cwd: '/w',
      addDirs: ['/a'],
      systemPrompt: 'be brief',
      schema: { type: 'object' },
      extraArgs: ['--enable', 'x'],
    });
    assert.deepEqual(args.slice(-3), ['resume', '00000000-0000-4000-8000-000000000253', '-']);
    const beforeResume = args.slice(0, args.indexOf('resume'));
    for (const flag of ['-s', '-C', '--add-dir', '--color', '-m', '--output-schema', '--enable']) {
      assert.ok(beforeResume.includes(flag), `${flag} must precede resume`);
    }
  });

  test('full permission on resume', () => {
    const args = buildArgs({ resume: 'abc', permission: 'full' });
    assert.deepEqual(args, [...HEAD, '--dangerously-bypass-approvals-and-sandbox', 'resume', 'abc', '-']);
  });
});
