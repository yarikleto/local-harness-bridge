#!/usr/bin/env node
// Stands in for `claude -p --output-format stream-json` (or `codex exec --json` with FAKE_FORMAT=codex) so the real
// parsers read its output. Behaviour is chosen by FAKE_MODE; see the switch at the bottom.
import { spawn } from 'node:child_process';
import { readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const env = process.env;
const mode = env.FAKE_MODE ?? 'ok';
const format = env.FAKE_FORMAT ?? 'claude';
const sessionId = 'fake-session-0001';

// Answers the bridge's pre-run login check the way the real CLIs do, before any FAKE_MODE behaviour runs.
const argv = process.argv.slice(2);
if (argv[0] === 'auth' && argv[1] === 'status') {
  const loggedIn = env.FAKE_AUTH_LOGGED_IN !== '0';
  let authMethod = loggedIn ? (env.FAKE_AUTH_METHOD ?? 'claude.ai') : 'none';
  // Like real claude: without the setup-token it falls back to the stored login, unless a settings token is in play.
  if (authMethod === 'oauth_token' && env.CLAUDE_CODE_OAUTH_TOKEN === undefined && env.FAKE_TOKEN_IN_SETTINGS !== '1') {
    authMethod = 'claude.ai';
  }
  process.stdout.write(JSON.stringify({ loggedIn, authMethod, apiProvider: 'firstParty' }, null, 2) + '\n');
  process.exit(loggedIn ? 0 : 1);
}
if (argv[0] === 'login' && argv[1] === 'status') {
  const status = env.FAKE_LOGIN_STATUS ?? 'Logged in using ChatGPT';
  process.stderr.write(status + '\n');
  process.exit(/^Logged in/.test(status) ? 0 : 1);
}

function emit(record, { newline = true } = {}) {
  process.stdout.write(JSON.stringify(record) + (newline ? '\n' : ''));
}

function emitInit(apiKeySource = 'none') {
  if (format === 'codex') {
    emit({ type: 'thread.started', thread_id: sessionId });
    emit({ type: 'turn.started' });
    return;
  }
  emit({ type: 'system', subtype: 'init', session_id: sessionId, model: 'fake-model', apiKeySource });
}

function emitAnswer(text, { newline = true } = {}) {
  if (format === 'codex') {
    emit({ type: 'item.completed', item: { id: 'item_0', type: 'agent_message', text } });
    emit({ type: 'turn.completed', usage: { input_tokens: 1, cached_input_tokens: 0, output_tokens: 1 } }, { newline });
    return;
  }
  emit({
    type: 'assistant',
    session_id: sessionId,
    parent_tool_use_id: null,
    message: { content: [{ type: 'text', text }] },
  });
  emitResult({ result: text }, { newline });
}

function emitResult(fields, options) {
  emit(
    {
      type: 'result',
      subtype: 'success',
      is_error: false,
      session_id: sessionId,
      usage: { input_tokens: 1, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 1 },
      total_cost_usd: 0,
      ...fields,
    },
    options,
  );
}

async function readStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  return Buffer.concat(chunks).toString('utf8');
}

// Without detached the grandchild shares this process's group, which is what the bridge has to clean up.
// FAKE_GRANDCHILD=own-group mimics claude's tool shells and codex's MCP servers, which leave the leader's group.
function spawnGrandchild(kind, stdio) {
  if (kind === 'stubborn') {
    return spawn('/bin/sh', ['-c', 'trap "" TERM; exec sleep 1000'], { stdio });
  }
  if (kind === 'own-group') {
    return spawn('sleep', ['1000'], { stdio, detached: true });
  }
  return spawn('sleep', ['1000'], { stdio });
}

function hangForever() {
  setInterval(() => {}, 60_000);
}

const stdin = await readStdin();
if (env.FAKE_DUMP) {
  writeFileSync(env.FAKE_DUMP, JSON.stringify({ argv: process.argv.slice(2), env, cwd: process.cwd(), stdin }));
}
// Opt-in sidecars synchronize pipe tests without consuming the stdout they intentionally leave blocked.
if (env.FAKE_READY_FILE) writeFileSync(env.FAKE_READY_FILE, String(process.pid));

switch (mode) {
  case 'ok':
    emitInit();
    emitAnswer(env.FAKE_TEXT_SIZE ? 'x'.repeat(Number(env.FAKE_TEXT_SIZE)) : (env.FAKE_TEXT ?? 'OK'));
    break;

  case 'echo':
    emitInit();
    emitAnswer(stdin);
    break;

  case 'long-record':
    emitInit();
    process.stdout.write('x'.repeat(2048) + (env.FAKE_NEWLINE === '1' ? '\n' : ''));
    hangForever();
    break;

  case 'volume': {
    emitInit();
    if (env.FAKE_VOLUME_DELAY_MS) await sleep(Number(env.FAKE_VOLUME_DELAY_MS));
    const payload = '🧩'.repeat(Number(env.FAKE_PAYLOAD_SIZE ?? 256));
    let writtenBytes = 0;
    let progressReported = false;
    for (let index = 0; index < Number(env.FAKE_RECORDS ?? 10000); index++) {
      if (env.FAKE_VOLUME_BATCH_DELAY_MS && index % 32 === 0) await sleep(Number(env.FAKE_VOLUME_BATCH_DELAY_MS));
      const line = JSON.stringify({ type: 'fake_progress', index, payload }) + '\n';
      if (!process.stdout.write(line)) await new Promise((resolve) => process.stdout.once('drain', resolve));
      writtenBytes += Buffer.byteLength(line);
      if (env.FAKE_PROGRESS_FILE && !progressReported && writtenBytes >= 2 * 1024 * 1024) {
        writeFileSync(env.FAKE_PROGRESS_FILE, String(writtenBytes));
        progressReported = true;
        if (env.FAKE_PAUSE_AFTER_PROGRESS === '1') {
          hangForever();
          await new Promise(() => {});
        }
      }
    }
    emitAnswer('volume complete');
    break;
  }

  case 'api-key':
    emitInit('ANTHROPIC_API_KEY');
    hangForever();
    break;

  case 'hang': {
    if (env.FAKE_IGNORE_TERM) process.on('SIGTERM', () => {});
    emitInit();
    const grandchild = spawnGrandchild(env.FAKE_GRANDCHILD ?? 'sleep', 'ignore');
    emit({ type: 'fake_pids', leader: process.pid, grandchild: grandchild.pid });
    if (env.FAKE_PERIODIC_OUTPUT) setInterval(() => emit({ type: 'fake_progress' }), 25);
    hangForever();
    break;
  }

  case 'orphan': {
    // A tool shell in its own group backgrounds a job and exits two seconds later, leaving the job reparented to init.
    emitInit();
    const shell = spawn('/bin/sh', ['-c', 'sleep 1000 & echo $!; sleep 2'], {
      stdio: ['ignore', 'pipe', 'ignore'],
      detached: true,
    });
    const orphan = await new Promise((resolve) =>
      shell.stdout.once('data', (chunk) => resolve(Number(String(chunk).trim()))),
    );
    emit({ type: 'fake_pids', leader: process.pid, grandchild: orphan });
    if (env.FAKE_ORPHAN_EXIT === '1') {
      await sleep(3500);
      emitAnswer('OK');
      // The orphan still holds the shell's stdout pipe, which would keep this process alive forever.
      shell.stdout.destroy();
      shell.unref();
      break;
    }
    hangForever();
    break;
  }

  case 'linger': {
    // The leader finishes normally but leaves a grandchild that still holds stdout and stderr open.
    emitInit();
    const grandchild = spawnGrandchild(env.FAKE_GRANDCHILD ?? 'sleep', ['ignore', 'inherit', 'inherit']);
    grandchild.unref();
    emit({ type: 'fake_pids', leader: process.pid, grandchild: grandchild.pid });
    emitAnswer('OK');
    break;
  }

  case 'fail':
    process.stderr.write(`${env.FAKE_STDERR ?? 'something broke'}\n`);
    process.exitCode = Number(env.FAKE_EXIT ?? 1);
    break;

  case 'no-result':
    emitInit();
    emit({
      type: 'assistant',
      session_id: sessionId,
      parent_tool_use_id: null,
      message: { content: [{ type: 'text', text: 'partial' }] },
    });
    break;

  case 'no-newline':
    emitInit();
    emitAnswer('tail', { newline: false });
    break;

  case 'rate-limit':
    emitInit();
    emitResult({ is_error: true, api_error_status: 429, result: 'API Error: 429 rate limited' });
    process.exitCode = 1;
    break;

  case 'replay':
    process.stdout.write(readFileSync(env.FAKE_FIXTURE, 'utf8'));
    process.exitCode = Number(env.FAKE_EXIT ?? 0);
    break;

  case 'slow': {
    // Each live run leaves a marker file, so the count a run sees at start is how many runs overlap it.
    const marker = join(env.FAKE_COUNTER_DIR, String(process.pid));
    writeFileSync(marker, '');
    const overlapping = readdirSync(env.FAKE_COUNTER_DIR).length;
    emitInit();
    await sleep(Number(env.FAKE_DELAY_MS ?? 200));
    rmSync(marker);
    emitAnswer(String(overlapping));
    break;
  }

  default:
    process.stderr.write(`fake-harness: unknown FAKE_MODE "${mode}"\n`);
    process.exitCode = 99;
}
