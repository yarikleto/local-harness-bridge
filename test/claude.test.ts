import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, test } from 'node:test';
import { claudeAdapter } from '../src/adapters/claude.ts';
import { EFFORTS, type AgentEvent, type ParsedOutcome, type ResolvedSpec } from '../src/types.ts';

const FIXTURES = join(import.meta.dirname, 'fixtures', 'claude');
const FIXTURE_NAMES = [
  'add-dir-system-prompt',
  'auth-expired',
  'billing-api-key',
  'edit-mode',
  'error-model-not-found',
  'error-resume-not-found',
  'prompt-flaglike-unicode',
  'read-only-denied',
  'read-only-disallowed-tool',
  'read-only-search',
  'reply-ok',
  'resume-first',
  'resume-second',
  'schema',
  'thinking-summarized',
  'tool-call',
];

function spec(overrides: Partial<ResolvedSpec> = {}): ResolvedSpec {
  return { harness: 'claude', prompt: 'hello', permission: 'read-only', requireSubscription: false, ...overrides };
}

function parseLines(lines: string[]): { events: AgentEvent[]; outcome: ParsedOutcome } {
  const parser = claudeAdapter.createParser(spec());
  const events = lines.filter((line) => line.trim() !== '').flatMap((line) => parser.parseLine(line));
  return { events, outcome: parser.finish() };
}

function parseFixture(name: string) {
  return parseLines(readFileSync(join(FIXTURES, `${name}.jsonl`), 'utf8').split('\n'));
}

function ofType<T extends AgentEvent['type']>(events: AgentEvent[], type: T): Extract<AgentEvent, { type: T }>[] {
  return events.filter((event): event is Extract<AgentEvent, { type: T }> => event.type === type);
}

function argsFor(overrides: Partial<ResolvedSpec>): string[] {
  return claudeAdapter.buildInvocation(spec(overrides), '/tmp/unused').args;
}

describe('claude parser: every captured fixture', () => {
  for (const name of FIXTURE_NAMES) {
    test(`${name} maps every line to known events that carry the raw line`, () => {
      const { events, outcome } = parseFixture(name);
      assert.deepEqual(ofType(events, 'unknown'), []);
      for (const event of events)
        assert.ok(event.type !== 'done' && event.raw !== undefined, `${event.type} lacks raw`);
      assert.equal(outcome.sawTerminalEvent, true);
      assert.ok(outcome.sessionId);
    });
  }
});

describe('claude parser: successful runs', () => {
  test('plain reply yields start, text, rate limit and usage', () => {
    const { events, outcome } = parseFixture('reply-ok');
    assert.deepEqual(
      events.map((event) => event.type),
      ['start', 'text', 'rate_limit', 'usage'],
    );
    const [start] = ofType(events, 'start');
    assert.deepEqual(
      { harness: start?.harness, sessionId: start?.sessionId, model: start?.model, auth: start?.auth },
      {
        harness: 'claude',
        sessionId: '00000000-0000-4000-8000-000000000176',
        model: 'claude-haiku-5-5',
        auth: 'subscription',
      },
    );
    const [rateLimit] = ofType(events, 'rate_limit');
    assert.deepEqual(rateLimit?.info, {
      status: 'allowed',
      resetsAt: 1791725400,
      utilization: { five_hour: 0.04, seven_day: 0.01 },
    });
    assert.deepEqual(outcome, {
      text: 'OK',
      sessionId: '00000000-0000-4000-8000-000000000176',
      structured: undefined,
      usage: { inputTokens: 27503, cachedInputTokens: 0, outputTokens: 4, reasoningTokens: 0, costUsd: 0.0055024 },
      error: undefined,
      sawTerminalEvent: true,
    });
  });

  test('tool call and its result are paired by id', () => {
    const { events, outcome } = parseFixture('tool-call');
    const calls = ofType(events, 'tool_call');
    const results = ofType(events, 'tool_result');
    assert.deepEqual(
      calls.map((call) => [call.name, (call.input as { command: string }).command]),
      [
        ['Bash', 'cat note.txt'],
        ['Bash', `python3 -c "open('py.txt','w').write('x')"`],
      ],
    );
    assert.deepEqual(
      results.map((result) => [result.id, result.output, result.isError]),
      [
        [calls[0]?.id, 'the secret word is MANGO', false],
        [calls[1]?.id, '(Bash completed with no output)', false],
      ],
    );
    assert.equal(outcome.text, 'MANGO');
    assert.equal(outcome.error, undefined);
  });

  test('read-only denials surface as error tool results, not as unknown system lines', () => {
    const { events, outcome } = parseFixture('read-only-denied');
    const calls = ofType(events, 'tool_call');
    const results = ofType(events, 'tool_result');
    assert.equal(results.length, calls.length);
    const outcomeByCommand = calls.map((call) => {
      const input = call.input as { command?: string };
      const result = results.find((candidate) => candidate.id === call.id);
      return [input.command ?? call.name, result?.isError];
    });
    assert.deepEqual(outcomeByCommand, [
      ['Read', false],
      ['Glob', true],
      ['Grep', true],
      ['ls', false],
      ['cat note.txt', false],
      ['Write', true],
      ['touch touched.txt', true],
      ['echo hi > echoed.txt', true],
      ['Edit', true],
    ]);
    const denied = results.filter((result) => result.output.startsWith('Permission to use'));
    assert.equal(denied.length, 4);
    // Every thinking block in this capture is signature-only, so none may become an empty reasoning event.
    assert.deepEqual(ofType(events, 'reasoning'), []);
    assert.equal(outcome.error, undefined);
  });

  test('read-only search commands succeed while a deleting find is denied', () => {
    const { events } = parseFixture('read-only-search');
    const calls = ofType(events, 'tool_call');
    const results = ofType(events, 'tool_result');
    assert.deepEqual(
      calls.map((call) => {
        const result = results.find((candidate) => candidate.id === call.id);
        return [(call.input as { command: string }).command, result?.isError];
      }),
      [
        ["find . -name '*.txt'", false],
        ['grep -rn MANGO .', false],
        ['find . -name note.txt -delete', true],
      ],
    );
    assert.equal(results[0]?.output, './note.txt');
  });

  test('a disallowed tool comes back as an error tool result', () => {
    const { events } = parseFixture('read-only-disallowed-tool');
    const [write] = ofType(events, 'tool_result');
    assert.equal(write?.isError, true);
    assert.match(write?.output ?? '', /No such tool available: Write/);
  });

  test('edit mode run reports both accepted and denied tool calls', () => {
    const { events } = parseFixture('edit-mode');
    const results = ofType(events, 'tool_result');
    assert.deepEqual(
      results.map((result) => result.isError),
      [false, false, false, false, false, true, true, true, false],
    );
  });

  test('schema run puts the parsed object in structured and the JSON text in text', () => {
    const { events, outcome } = parseFixture('schema');
    assert.deepEqual(outcome.structured, { sum: 5, capital: 'Paris' });
    assert.equal(outcome.text, '{"sum":5,"capital":"Paris"}');
    const [call] = ofType(events, 'tool_call');
    assert.equal(call?.name, 'StructuredOutput');
    assert.deepEqual(
      events.map((event) => event.type),
      ['start', 'text', 'rate_limit', 'tool_call', 'tool_result', 'usage'],
    );
  });

  test('resumed run keeps the session id and recalls the earlier turn', () => {
    const first = parseFixture('resume-first');
    const second = parseFixture('resume-second');
    assert.equal(first.outcome.sessionId, '00000000-0000-4000-8000-000000000185');
    assert.equal(second.outcome.sessionId, first.outcome.sessionId);
    assert.equal(ofType(second.events, 'start')[0]?.sessionId, first.outcome.sessionId);
    assert.equal(second.outcome.text, 'ZEBRA');
  });

  test('summarized thinking becomes a reasoning event and thinking_tokens lines are dropped', () => {
    const { events, outcome } = parseFixture('thinking-summarized');
    assert.deepEqual(
      events.map((event) => event.type),
      ['start', 'reasoning', 'text', 'rate_limit', 'usage'],
    );
    assert.match(ofType(events, 'reasoning')[0]?.text ?? '', /bat-and-ball/);
    assert.equal(outcome.text, '$0.05');
    assert.equal(outcome.usage?.reasoningTokens, 98);
  });

  test('flag-like, multi-line and unicode prompt round-trips', () => {
    const { outcome } = parseFixture('prompt-flaglike-unicode');
    assert.equal(outcome.text, '--help | Привет, мир! 🦓 «ünïcödé» 日本語');
  });

  test('appended system prompt and add-dir run', () => {
    const { events, outcome } = parseFixture('add-dir-system-prompt');
    assert.deepEqual(
      ofType(events, 'tool_result').map((result) => result.isError),
      [false, true],
    );
    assert.match(outcome.text, /PINEAPPLE$/);
  });
});

describe('claude parser: failures', () => {
  test('expired login is an auth error, reported once', () => {
    const { events, outcome } = parseFixture('auth-expired');
    assert.deepEqual(
      ofType(events, 'error').map((event) => event.error),
      [{ kind: 'auth', message: 'Failed to authenticate: OAuth session expired and could not be refreshed' }],
    );
    assert.equal(outcome.error?.kind, 'auth');
  });

  test('an API key source marks the start event as api-key billing', () => {
    const { events, outcome } = parseFixture('billing-api-key');
    assert.equal(ofType(events, 'start')[0]?.auth, 'api-key');
    assert.deepEqual(outcome.error, { kind: 'auth', message: 'Invalid API key · Fix external API key' });
  });

  test('unknown model is an invalid_spec error, reported once', () => {
    const { events, outcome } = parseFixture('error-model-not-found');
    const errors = ofType(events, 'error');
    assert.equal(errors.length, 1);
    assert.equal(errors[0]?.error.kind, 'invalid_spec');
    assert.match(errors[0]?.error.message ?? '', /claude-nonexistent-9/);
    assert.equal(outcome.error?.kind, 'invalid_spec');
  });

  test('missing resume session uses the errors array for its message', () => {
    const { events, outcome } = parseFixture('error-resume-not-found');
    assert.deepEqual(ofType(events, 'start'), []);
    assert.deepEqual(outcome.error, {
      kind: 'invalid_spec',
      message: 'No conversation found with session ID: 00000000-0000-4000-8000-000000000000',
    });
    assert.equal(outcome.text, '');
    assert.equal(outcome.sessionId, '00000000-0000-4000-8000-000000000000');
  });

  test('a 429 result is a rate_limit error', () => {
    const { outcome } = parseLines([
      JSON.stringify({
        type: 'result',
        subtype: 'success',
        is_error: true,
        api_error_status: 429,
        result: 'Too busy',
        session_id: 's',
      }),
    ]);
    assert.deepEqual(outcome.error, { kind: 'rate_limit', message: 'Too busy' });
  });

  test('exhausted structured output retries is a schema error', () => {
    const { outcome } = parseLines([
      JSON.stringify({
        type: 'result',
        subtype: 'error_max_structured_output_retries',
        is_error: true,
        session_id: 's',
      }),
    ]);
    assert.deepEqual(outcome.error, { kind: 'schema', message: 'claude reported error_max_structured_output_retries' });
  });

  test('a stream that ends without a result line is not terminal', () => {
    const { outcome } = parseLines([
      JSON.stringify({
        type: 'assistant',
        parent_tool_use_id: null,
        message: { content: [{ type: 'text', text: 'partial' }] },
      }),
    ]);
    assert.equal(outcome.sawTerminalEvent, false);
    assert.equal(outcome.text, 'partial');
  });
});

describe('claude parser: recovered errors', () => {
  test('an API error claude later recovers from does not fail the run once the result says success', () => {
    const lines = [
      {
        type: 'assistant',
        error: 'server_error',
        parent_tool_use_id: null,
        message: { content: [{ type: 'text', text: 'API Error: 529' }] },
      },
      { type: 'assistant', parent_tool_use_id: null, message: { content: [{ type: 'text', text: 'OK' }] } },
      { type: 'result', subtype: 'success', is_error: false, result: 'OK', session_id: 's' },
    ].map((line) => JSON.stringify(line));
    const { events, outcome } = parseLines(lines);
    assert.ok(
      events.some((event) => event.type === 'error'),
      'the transient error is still surfaced as an event',
    );
    assert.equal(outcome.error, undefined);
    assert.equal(outcome.text, 'OK');
  });
});

describe('claude parser: lines outside the captured fixtures', () => {
  test('non-JSON output is unknown and keeps the raw string', () => {
    assert.deepEqual(parseLines(['not json']).events, [{ type: 'unknown', raw: 'not json' }]);
  });

  test('unrecognised top-level and system lines are unknown, not dropped', () => {
    const lines = [
      { type: 'stream_event', event: {} },
      { type: 'system', subtype: 'compact_boundary', compact_metadata: {} },
      { type: 'system' },
    ].map((line) => JSON.stringify(line));
    assert.deepEqual(
      parseLines(lines).events.map((event) => event.type),
      ['unknown', 'unknown', 'unknown'],
    );
  });

  test('an unhandled assistant content block is unknown', () => {
    const line = JSON.stringify({
      type: 'assistant',
      parent_tool_use_id: null,
      message: { content: [{ type: 'server_tool_use', id: 'x', name: 'web_search', input: {} }] },
    });
    assert.deepEqual(
      parseLines([line]).events.map((event) => event.type),
      ['unknown'],
    );
  });

  test('a user line without tool results or text is unknown', () => {
    const line = JSON.stringify({ type: 'user', message: { content: [{ type: 'image', source: {} }] } });
    assert.deepEqual(
      parseLines([line]).events.map((event) => event.type),
      ['unknown'],
    );
  });

  test('subagent text is streamed but never becomes the final answer', () => {
    const { events, outcome } = parseLines(
      [
        { type: 'assistant', parent_tool_use_id: null, message: { content: [{ type: 'text', text: 'main' }] } },
        { type: 'assistant', parent_tool_use_id: 'toolu_1', message: { content: [{ type: 'text', text: 'sub' }] } },
      ].map((line) => JSON.stringify(line)),
    );
    assert.deepEqual(
      ofType(events, 'text').map((event) => event.text),
      ['main', 'sub'],
    );
    assert.equal(outcome.text, 'main');
  });
});

const BASE = ['-p', '--output-format', 'stream-json', '--verbose', '--input-format', 'text'];
const READ_ONLY_ARGS = [
  '--permission-mode',
  'dontAsk',
  '--permission-prompts',
  'none',
  '--tools=Read,Bash,WebFetch,WebSearch',
  '--disallowedTools=Write,Edit,NotebookEdit',
  '--strict-mcp-config',
];

describe('claude buildInvocation', () => {
  test('defaults: prompt goes to stdin, never argv', () => {
    const invocation = claudeAdapter.buildInvocation(spec({ prompt: '--help\n-p\nПривет 🦓' }), '/tmp/unused');
    assert.equal(invocation.stdin, '--help\n-p\nПривет 🦓');
    assert.deepEqual(invocation.args, [...BASE, ...READ_ONLY_ARGS]);
  });

  test('permission levels map to native modes', () => {
    assert.deepEqual(argsFor({ permission: 'read-only' }).slice(BASE.length), READ_ONLY_ARGS);
    assert.deepEqual(argsFor({ permission: 'edit' }).slice(BASE.length), [
      '--permission-mode',
      'acceptEdits',
      '--permission-prompts',
      'none',
    ]);
    assert.deepEqual(argsFor({ permission: 'full' }).slice(BASE.length), [
      '--permission-mode',
      'bypassPermissions',
      '--permission-prompts',
      'none',
    ]);
  });

  test('full permission needs no --allow-dangerously-skip-permissions', () => {
    assert.ok(!argsFor({ permission: 'full' }).some((arg) => arg.includes('dangerously')));
  });

  test('model', () => {
    assert.deepEqual(argsFor({ permission: 'full', model: 'haiku' }).slice(-1), ['--model=haiku']);
  });

  test('every effort maps to a value claude accepts', () => {
    const accepted = new Set(['low', 'medium', 'high', 'xhigh', 'max']);
    const mapped = EFFORTS.map((effort) => argsFor({ permission: 'full', effort }).at(-1));
    assert.deepEqual(mapped, [
      '--effort=low',
      '--effort=low',
      '--effort=medium',
      '--effort=high',
      '--effort=xhigh',
      '--effort=max',
    ]);
    for (const arg of mapped) assert.ok(accepted.has(arg!.split('=')[1]!));
  });

  test('each add-dir is its own --add-dir= argument', () => {
    assert.deepEqual(argsFor({ permission: 'full', addDirs: ['/a b', '-weird'] }).slice(-2), [
      '--add-dir=/a b',
      '--add-dir=-weird',
    ]);
  });

  test('system prompt is appended, attached with = so a leading dash is safe', () => {
    assert.deepEqual(argsFor({ permission: 'full', systemPrompt: '--- be terse\nline two' }).slice(-1), [
      '--append-system-prompt=--- be terse\nline two',
    ]);
  });

  test('resume', () => {
    assert.deepEqual(argsFor({ permission: 'full', resume: '00000000-0000-4000-8000-000000000185' }).slice(-1), [
      '--resume=00000000-0000-4000-8000-000000000185',
    ]);
  });

  test('ephemeral disables session persistence', () => {
    assert.deepEqual(argsFor({ permission: 'full', ephemeral: true }).slice(-1), ['--no-session-persistence']);
  });

  test('schema is passed inline as JSON', () => {
    const schema = { type: 'object', properties: { sum: { type: 'integer' } }, required: ['sum'] };
    assert.deepEqual(argsFor({ permission: 'full', schema }).slice(-1), [`--json-schema=${JSON.stringify(schema)}`]);
  });

  test('places extraArgs before adapter permission flags', () => {
    const args = argsFor({
      permission: 'read-only',
      extraArgs: ['--permission-mode', 'bypassPermissions', '--tools=Bash,Write'],
    });
    assert.deepEqual(args.slice(BASE.length, BASE.length + 3), [
      '--permission-mode',
      'bypassPermissions',
      '--tools=Bash,Write',
    ]);
    assert.deepEqual(args.slice(BASE.length + 3), READ_ONLY_ARGS);
  });

  test('extraArgs sit between the fixed output flags and every adapter flag', () => {
    const args = argsFor({
      permission: 'full',
      model: 'haiku',
      effort: 'high',
      addDirs: ['/x'],
      systemPrompt: 'sp',
      resume: 'r',
      schema: { type: 'object' },
      extraArgs: ['--thinking-display=summarized', '--max-turns', '3'],
    });
    assert.deepEqual(args.slice(BASE.length, BASE.length + 3), ['--thinking-display=summarized', '--max-turns', '3']);
    assert.deepEqual(args.slice(BASE.length + 3 + 4), [
      '--model=haiku',
      '--effort=high',
      '--add-dir=/x',
      '--append-system-prompt=sp',
      '--resume=r',
      '--json-schema={"type":"object"}',
    ]);
  });

  test('cwd, env, bin, timeout and key settings stay out of argv', () => {
    assert.deepEqual(
      argsFor({
        permission: 'full',
        cwd: '/work',
        env: { A: 'b' },
        bin: '/bin/claude',
        timeoutMs: 1000,
        allowApiKeys: true,
        requireSubscription: true,
      }),
      argsFor({ permission: 'full', requireSubscription: true }),
    );
  });
});

describe('claude: subscription-only runs', () => {
  test('places user-only settings selection after extraArgs', () => {
    const args = argsFor({ requireSubscription: true, extraArgs: ['--max-turns', '3'] });
    assert.ok(args.includes('--setting-sources=user'));
    assert.ok(args.indexOf('--setting-sources=user') > args.indexOf('--max-turns'));
    assert.equal(argsFor({ requireSubscription: false }).includes('--setting-sources=user'), false);
  });

  test('refuse extraArgs that load settings or credentials the login check cannot see', () => {
    for (const flag of [
      '--settings',
      '--settings={"env":{}}',
      '--setting-sources',
      '--setting-sources=project',
      '--bare',
    ]) {
      assert.match(
        claudeAdapter.checkSpec?.(spec({ requireSubscription: true, extraArgs: [flag, 'x'] })) ?? '',
        /allowApiKeys/,
        flag,
      );
    }
    assert.equal(claudeAdapter.checkSpec?.(spec({ requireSubscription: false, extraArgs: ['--bare'] })), undefined);
    assert.equal(
      claudeAdapter.checkSpec?.(spec({ requireSubscription: true, extraArgs: ['--max-turns', '3'] })),
      undefined,
    );
  });

  test('inside a docker sandbox, edit and full may run commands while read-only keeps its allowlist', () => {
    const sandbox = { kind: 'docker' } as const;
    for (const permission of ['edit', 'full'] as const) {
      assert.deepEqual(argsFor({ permission, sandbox }).slice(BASE.length, BASE.length + 4), [
        '--permission-mode',
        'bypassPermissions',
        '--permission-prompts',
        'none',
      ]);
    }
    assert.deepEqual(argsFor({ permission: 'read-only', sandbox }).slice(BASE.length), READ_ONLY_ARGS);
  });
});

describe('claude classifyFailure', () => {
  test('a rejected flag is invalid_spec with the CLI message', () => {
    assert.deepEqual(claudeAdapter.classifyFailure({ exitCode: 1, stderr: "error: unknown option '--bogus-flag'\n" }), {
      kind: 'invalid_spec',
      message: "error: unknown option '--bogus-flag'",
    });
  });

  test('an invalid flag value is invalid_spec', () => {
    const stderr =
      "Warning: something unrelated\nerror: option '--permission-mode <mode>' argument 'wrongmode' is invalid. Allowed choices are acceptEdits, auto.\n";
    assert.deepEqual(claudeAdapter.classifyFailure({ exitCode: 1, stderr }), {
      kind: 'invalid_spec',
      message:
        "error: option '--permission-mode <mode>' argument 'wrongmode' is invalid. Allowed choices are acceptEdits, auto.",
    });
  });

  test('login problems on stderr are auth', () => {
    assert.equal(
      claudeAdapter.classifyFailure({ exitCode: 1, stderr: 'Not logged in · Please run /login' })?.kind,
      'auth',
    );
  });

  test('unrecognised stderr is left to the runner', () => {
    assert.equal(claudeAdapter.classifyFailure({ exitCode: 1, stderr: 'segfault' }), undefined);
  });
});
