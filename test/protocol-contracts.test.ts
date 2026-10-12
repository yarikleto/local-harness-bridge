import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createClaudeParser } from '../src/adapters/claude.ts';
import { createCodexParser } from '../src/adapters/codex.ts';
import { run } from '../src/runner.ts';
import { getProvider } from '../src/providers.ts';
import { collect, fakeSpec } from './helpers/fake.ts';
import { guardParser } from '../src/adapters/safe-parser.ts';
import { isSuccessfulResult, type RunResult } from '../src/types.ts';

const claudeSuccess = { type: 'result', subtype: 'success', is_error: false, result: '' };

for (const terminal of [
  { ...claudeSuccess, is_error: undefined },
  { ...claudeSuccess, is_error: 'false' },
  { ...claudeSuccess, subtype: 1 },
  { ...claudeSuccess, subtype: '' },
  { ...claudeSuccess, result: {} },
]) {
  test(`claude rejects malformed terminal ${JSON.stringify(terminal)}`, () => {
    const parser = createClaudeParser();
    const events = parser.parseLine(JSON.stringify(terminal));
    assert.equal(events[0]?.type, 'error');
    assert.equal(parser.finish().sawTerminalEvent, true);
    assert.match(parser.finish().error!.message, /malformed terminal/);
  });
}

for (const error of [undefined, null, 'error', {}, { message: 1 }]) {
  test(`codex rejects malformed turn.failed error ${JSON.stringify(error)}`, () => {
    const parser = createCodexParser({ structuredOutput: false });
    const events = parser.parseLine(JSON.stringify({ type: 'turn.failed', error }));
    assert.equal(events[0]?.type, 'error');
    assert.match(parser.finish().error!.message, /malformed terminal error.message/);
  });
}

test('incomplete, empty success and failure remain distinct; missing accounting is not failure', () => {
  for (const parser of [createClaudeParser(), createCodexParser({ structuredOutput: false })]) {
    assert.equal(parser.finish().sawTerminalEvent, false);
    assert.equal(parser.finish().error, undefined);
  }
  const claude = createClaudeParser();
  claude.parseLine(JSON.stringify({ type: 'assistant', message: { content: [{ type: 'text', text: 'earlier' }] } }));
  claude.parseLine(JSON.stringify({ ...claudeSuccess, future_extension: { arbitrary: true } }));
  assert.equal(claude.finish().text, '');
  assert.equal(claude.finish().sawTerminalEvent, true);
  assert.equal(claude.finish().error, undefined);
  assert.equal(claude.finish().usage, undefined);
  const codex = createCodexParser({ structuredOutput: false });
  codex.parseLine(JSON.stringify({ type: 'turn.completed', future_extension: { arbitrary: true } }));
  assert.equal(codex.finish().text, '');
  assert.equal(codex.finish().sawTerminalEvent, true);
  assert.equal(codex.finish().error, undefined);
  assert.equal(codex.finish().usage, undefined);
});

test('successful terminal after provider errors clears failure while retaining error events', () => {
  const codex = createCodexParser({ structuredOutput: false });
  assert.equal(
    codex.parseLine(JSON.stringify({ type: 'turn.failed', error: { message: 'temporary' } }))[0]?.type,
    'error',
  );
  codex.parseLine(JSON.stringify({ type: 'turn.completed' }));
  assert.equal(codex.finish().error, undefined);
  const claude = createClaudeParser();
  assert.equal(claude.parseLine(JSON.stringify({ type: 'assistant', error: 'server_error' }))[0]?.type, 'error');
  claude.parseLine(JSON.stringify(claudeSuccess));
  assert.equal(claude.finish().error, undefined);
});

test('unknown optional terminal subtype remains extensible with valid boolean status', () => {
  const parser = createClaudeParser();
  parser.parseLine(JSON.stringify({ ...claudeSuccess, subtype: 'future_success', future_field: 99 }));
  assert.equal(parser.finish().error, undefined);
});

test('parser exceptions retain diagnostics, partial outcome and raw records without replacing provider error', () => {
  const parser = guardParser(
    {
      parseLine() {
        throw new Error('unexpected block shape');
      },
      finish() {
        return { text: 'partial', sawTerminalEvent: true };
      },
    },
    'claude',
  );
  assert.deepEqual(
    parser.parseLine('record').map((event) => event.type),
    ['error', 'unknown'],
  );
  assert.deepEqual(
    parser.parseLine('second').map((event) => event.type),
    ['unknown'],
  );
  assert.equal(parser.finish().text, 'partial');
  assert.match(parser.finish().error!.message, /claude parser parseLine failed: unexpected block shape/);
  const failedFinish = guardParser(
    {
      parseLine() {
        return [];
      },
      finish() {
        throw 'terminal fault';
      },
    },
    'codex',
  );
  assert.match(failedFinish.finish().error!.message, /codex parser finish failed: terminal fault/);
  const providerFailure = guardParser(
    {
      parseLine() {
        throw new Error('secondary');
      },
      finish() {
        return { text: '', sawTerminalEvent: true, error: { kind: 'auth', message: 'primary' } };
      },
    },
    'claude',
  );
  providerFailure.parseLine('record');
  assert.equal(providerFailure.finish().error?.message, 'primary');
  const extensions = guardParser(createClaudeParser(), 'claude');
  assert.equal(extensions.parseLine('{"type":"new_extension"}')[0]?.type, 'unknown');
  assert.equal(extensions.finish().error, undefined);
});

test('public success narrowing checks execution and cleanup independently', () => {
  const result: RunResult = {
    harness: 'claude',
    ok: true,
    text: '',
    exitCode: 0,
    signal: null,
    durationMs: 0,
    stderr: '',
  };
  assert.equal(isSuccessfulResult(result), true);
  assert.equal(isSuccessfulResult({ ...result, ok: false }), false);
  assert.equal(isSuccessfulResult({ ...result, error: { kind: 'agent', message: 'bad' } }), false);
  assert.equal(
    isSuccessfulResult({
      ...result,
      ok: false,
      cleanupIssues: [{ resource: 'container', name: 'test', message: 'busy' }],
    }),
    false,
  );
});

test('Claude captured success subtype can carry is_error true; boolean is authoritative', () => {
  const parser = createClaudeParser();
  parser.parseLine(JSON.stringify({ ...claudeSuccess, is_error: true, result: 'Too busy', api_error_status: 429 }));
  assert.equal(parser.finish().error?.kind, 'rate_limit');
});

for (const phase of ['parseLine', 'finish'] as const) {
  test(`runner publishes one final diagnostic outcome after ${phase} exception`, async (context) => {
    const provider = getProvider('claude');
    const createParser = provider.createParser;
    context.mock.method(provider, 'createParser', (...args: Parameters<typeof createParser>) => {
      const parser = createParser(...args);
      parser[phase] = () => {
        throw new Error('injected parser diagnostic');
      };
      return parser;
    });
    const agent = run(fakeSpec({}, { requireSubscription: false }));
    const events = await collect(agent);
    const result = await agent.result;
    assert.equal(result.ok, false);
    assert.equal(result.error?.kind, 'agent');
    assert.match(result.error!.message, new RegExp(`claude parser ${phase} failed: injected parser diagnostic`));
    assert.equal(result.exitCode, 0);
    const final = events.filter((event) => event.type === 'done');
    assert.equal(final.length, 1);
    assert.equal(final[0]?.result, result);
    if (phase === 'parseLine')
      assert.ok(events.some((event) => event.type === 'unknown' && typeof event.raw === 'string'));
  });
}

test('Claude absent result text retains assistant fallback while explicit empty text wins', () => {
  const parser = createClaudeParser();
  parser.parseLine(JSON.stringify({ type: 'assistant', message: { content: [{ type: 'text', text: 'fallback' }] } }));
  parser.parseLine(JSON.stringify({ type: 'result', subtype: 'success', is_error: false }));
  assert.equal(parser.finish().text, 'fallback');
  parser.parseLine(JSON.stringify(claudeSuccess));
  assert.equal(parser.finish().text, '');
});
