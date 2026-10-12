import assert from 'node:assert/strict';
import { test } from 'node:test';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { getProvider } from '../src/providers.ts';
import { getAdapter } from '../src/adapters/index.ts';
import { doctor, doctorDocker, checkCapabilities, type HarnessReport } from '../src/doctor.ts';
import { inspectSubscriptionLogin, createSubscriptionLoginVerifier } from '../src/preflight.ts';

test('login interpretation validates shapes, exit status and multiline Codex status', () => {
  const claude = getProvider('claude');
  for (const stdout of ['null', '[]', '1', '{}', '{"loggedIn":"true"}', 'broken']) {
    assert.equal(claude.interpretLogin({ code: 0, stdout, text: stdout }).unreadable, true);
  }
  assert.equal(
    claude.interpretLogin({ code: 1, stdout: '{"loggedIn":true,"authMethod":"claude.ai"}', text: '' }).subscription,
    false,
  );
  const codex = getProvider('codex');
  assert.equal(
    codex.interpretLogin({ code: 0, stdout: '', text: 'warning\nLogged in using ChatGPT' }).subscription,
    true,
  );
  assert.equal(codex.interpretLogin({ code: 1, stdout: '', text: 'Logged in using ChatGPT' }).loggedIn, false);
  assert.equal(codex.interpretLogin({ code: 0, stdout: '', text: 'Not logged in' }).loggedIn, false);
  assert.equal(
    codex.interpretLogin({ code: 0, stdout: '', text: 'Logged in using an API key - sk-***' }).loggedIn,
    true,
  );
  assert.equal(getAdapter('codex'), codex.adapter);
});

test('capability probes distinguish unsupported flags from probes that failed', async () => {
  const report: HarnessReport = { harness: 'codex', bin: 'fake', installed: true, missingFlags: [], problems: [] };
  await checkCapabilities(
    report,
    [
      { args: ['exec', '--help'], flags: ['--json', '--model'] },
      { args: ['exec', 'resume', '--help'], flags: ['--json'] },
    ],
    async (args) =>
      args.includes('resume')
        ? { code: 1, stdout: '--json', stderr: 'help unavailable' }
        : { code: 0, stdout: '--json-extra --model', stderr: '' },
  );
  assert.deepEqual(report.missingFlags, ['exec --help: --json']);
  assert.deepEqual(report.unverifiedCapabilities, ['exec resume --help']);
  assert.match(report.problems[0]!, /unverified.*help unavailable/);
});

test('narrow parser context owns model and structured output policy', () => {
  const context = { model: 'requested', structuredOutput: true };
  const parser = getProvider('codex').createParser(context);
  context.model = 'mutated';
  context.structuredOutput = false;
  const event = parser.parseLine('{"type":"thread.started","thread_id":"id"}')[0];
  assert.equal(event?.type === 'start' && event.model, 'requested');
  parser.parseLine('{"type":"item.completed","item":{"type":"agent_message","text":"not JSON"}}');
  parser.parseLine('{"type":"turn.completed","usage":{"input_tokens":0,"output_tokens":0}}');
  assert.equal(parser.finish().error?.kind, 'schema');
});

test('host and image doctors use fresh login interpretation and the same capability probes', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'llmb-doctor-'));
  const host = join(dir, 'claude');
  const fixture = join(dir, 'status.json');
  const flags = getProvider('claude')
    .helpChecks.flatMap((check) => check.flags)
    .join(' ');
  writeFileSync(fixture, '{"loggedIn":true,"authMethod":"claude.ai"}');
  writeFileSync(
    host,
    `#!${process.execPath}\nconst fs=require('node:fs'); const args=process.argv.slice(2); if(args.includes('--version')) console.log('fixture 1'); else if(args.includes('--help')) console.log(${JSON.stringify(flags)}); else { if(JSON.stringify(args)!=='["auth","status","--json"]') process.exit(7); console.log(fs.readFileSync(${JSON.stringify(fixture)},'utf8')); }\n`,
    { mode: 0o755 },
  );
  writeFileSync(
    join(dir, 'docker'),
    `#!${process.execPath}\nconst fs=require('node:fs');const a=process.argv.slice(2); if(a[0]==='version') console.log('daemon'); else if(a[0]==='image') console.log('image-id'); else if(a[0]==='run') { if(a.includes('--version')) console.log('fixture 1'); else if(a.includes('--help')) console.log(${JSON.stringify(flags)}); } else if(a[0]==='create') { if(!a.includes('--json')) process.exit(8); console.log('container'); } else if(a[0]==='start') console.log(fs.readFileSync(${JSON.stringify(fixture)},'utf8')); else if(a[0]==='rm') console.log(a[a.length-1]);\n`,
    { mode: 0o755 },
  );
  const previousBin = process.env.LLMB_CLAUDE_BIN;
  const previousPath = process.env.PATH;
  process.env.LLMB_CLAUDE_BIN = host;
  process.env.PATH = `${dir}:${previousPath}`;
  try {
    const target = { harness: 'claude' as const, bin: host, env: { PATH: process.env.PATH }, forwardEnv: [] };
    const cached = createSubscriptionLoginVerifier();
    assert.equal(await cached(target), undefined);
    for (const status of [
      '{"loggedIn":true,"authMethod":"api_key","apiProvider":"anthropic"}',
      'null',
      '{"loggedIn":false}',
    ]) {
      writeFileSync(fixture, status);
      assert.equal(await cached(target), undefined, 'diagnostics must bypass a cached prior success');
      const login = await inspectSubscriptionLogin(target);
      const [hostReport] = await doctor(['claude'], false);
      const [imageReport] = await doctorDocker({ kind: 'docker', image: 'fixture' }, ['claude']);
      for (const report of [hostReport!, imageReport!]) {
        assert.equal(report.loggedIn, login.loggedIn);
        assert.deepEqual(report.missingFlags, []);
        assert.deepEqual(report.unverifiedCapabilities, undefined);
        assert.equal(report.problems.length, 1);
        assert.match(
          report.problems[0]!,
          login.problem?.kind === 'billing' ? /would bill api_key/ : /could not read|not logged in/,
        );
      }
    }
  } finally {
    if (previousBin === undefined) delete process.env.LLMB_CLAUDE_BIN;
    else process.env.LLMB_CLAUDE_BIN = previousBin;
    if (previousPath === undefined) delete process.env.PATH;
    else process.env.PATH = previousPath;
    rmSync(dir, { recursive: true, force: true });
  }
});
