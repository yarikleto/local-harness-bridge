// Checks that the examples behave the same: node examples/test.mjs [node|python|go]...
// It uses the real hbridge with a fake agent, so it needs no Docker and no login. HBRIDGE_BIN selects the hbridge to use.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { chmod, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { text } from 'node:stream/consumers';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const directory = (language) => fileURLToPath(new URL(language, import.meta.url));
const HBRIDGE = process.env.HBRIDGE_BIN ?? fileURLToPath(new URL('../core/target/debug/hbridge', import.meta.url));
const SESSION = '00000000-0000-4000-8000-000000000001';
const LIMIT_MS = 20_000;

/** Speaks like Claude Code. The prompt selects what it does. */
const FAKE_AGENT = `#!/usr/bin/env python3
import json, os, sys, time
def emit(**record): print(json.dumps({"session_id": "${SESSION}", **record}), flush=True)
def say(text): emit(type="assistant", message={"content": [{"type": "text", "text": text}]})
if sys.argv[1:3] == ["auth", "status"]:
    print(json.dumps({"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty"})); sys.exit()
prompt = sys.stdin.read()
if "fail" in prompt: sys.exit(1)
emit(type="system", subtype="init", model="fake", apiKeySource="none")
say("first")
if "hang" in prompt:
    open(os.environ["FAKE_PIDS"], "a").write(f"{os.getpid()}\\n"); time.sleep(60)
time.sleep(0.5)
say("resumed" if "--resume=${SESSION}" in sys.argv else "second")
emit(type="result", subtype="success", is_error=False, result="")
`;

/** Replaces only the sandbox of the example's request, then becomes the real hbridge. */
const WRAPPER = `#!/usr/bin/env python3
import json, os, sys
spec = json.load(sys.stdin)
assert spec["sandbox"] == {"kind": "docker", "home": "example-app"} and spec["permission"] == "read-only", spec
here = os.path.dirname(os.path.abspath(__file__))
spec.update(sandbox=False, bin=f"{here}/agent", env={"FAKE_PIDS": f"{here}/pids"})
path = f"{here}/spec-{os.getpid()}.json"
json.dump(spec, open(path, "w"))
os.execv(os.environ["REAL_HBRIDGE"], ["hbridge", *sys.argv[1:-1], path])
`;

async function command(language, scratch) {
  if (language === 'node') return ['node', join(directory('node'), 'server.mjs')];
  if (language === 'python') return ['python3', join(directory('python'), 'server.py')];
  if (process.env.EXAMPLE_GO_BINARY) return [process.env.EXAMPLE_GO_BINARY];
  execFileSync('go', ['build', '-o', join(scratch, 'server'), '.'], { cwd: directory('go'), stdio: 'inherit' });
  return [join(scratch, 'server')];
}

function ask(port, body, headers = {}) {
  const payload = typeof body === 'string' ? body : JSON.stringify(body);
  const sent = { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(payload), ...headers };
  const req = request({ host: '127.0.0.1', port, path: '/ask', method: 'POST', headers: sent });
  req.on('error', () => {});
  req.end(payload);
  return req;
}
const answer = async (req) => (await once(req, 'response', { signal: AbortSignal.timeout(LIMIT_MS) }))[0];
const lines = async (response) => (await text(response)).trim().split('\n').map((line) => JSON.parse(line));

async function until(what, condition) {
  for (const end = Date.now() + LIMIT_MS; Date.now() < end; await sleep(50)) if (await condition()) return;
  assert.fail(`timed out: ${what}`);
}
const alive = (pid) => {
  try {
    return process.kill(pid, 0);
  } catch {
    return false;
  }
};

async function check(language, port) {
  const scratch = await realpath(await mkdtemp(join(tmpdir(), `hbridge-example-${language}-`)));
  const agents = async () => (await readFile(join(scratch, 'pids'), 'utf8').catch(() => '')).split('\n').filter(Boolean).map(Number);
  for (const [name, code] of [['agent', FAKE_AGENT], ['hbridge', WRAPPER]]) {
    await writeFile(join(scratch, name), code);
    await chmod(join(scratch, name), 0o755);
  }
  const [program, ...args] = await command(language, scratch);
  const env = { ...process.env, PORT: port, AGENT_WORKSPACE: scratch, HBRIDGE_BIN: join(scratch, 'hbridge'), REAL_HBRIDGE: HBRIDGE };
  const server = spawn(program, args, { env, stdio: ['ignore', 'pipe', 'pipe'] });
  const exited = once(server, 'exit');
  let log = '';
  server.stderr.on('data', (chunk) => (log += chunk));
  try {
    await once(server.stdout, 'data', { signal: AbortSignal.timeout(LIMIT_MS) });

    const streamed = await answer(ask(port, { prompt: 'hello' }));
    assert.equal(streamed.statusCode, 200);
    const [first] = await once(streamed, 'data');
    assert.deepEqual(JSON.parse(first), { type: 'text', text: 'first' }, 'the first text arrives before the rest');
    assert.deepEqual(await lines(streamed), [{ type: 'text', text: 'second' }, { type: 'done', session: SESSION }]);

    const resumed = await lines(await answer(ask(port, { prompt: 'hello', session: SESSION })));
    assert.equal(resumed[1].text, 'resumed');
    assert.deepEqual(await lines(await answer(ask(port, { prompt: 'fail' }))), [{ type: 'error', kind: 'agent' }]);

    for (const [status, body, headers] of [
      [400, { prompt: ' ' }],
      [400, '{'],
      [400, '[]'],
      [400, { prompt: 'hello', session: 1 }],
      [403, { prompt: 'hello' }, { Host: `attacker.example:${port}` }],
      [413, { prompt: 'x'.repeat(65 * 1024) }],
      [415, { prompt: 'hello' }, { 'Content-Type': 'text/plain' }],
    ]) {
      const refused = await answer(ask(port, body, headers));
      assert.equal(refused.statusCode, status, JSON.stringify(body).slice(0, 60));
      refused.resume();
    }

    const hanging = [ask(port, { prompt: 'hang' }), ask(port, { prompt: 'hang' })];
    await Promise.all(hanging.map(answer));
    await until('two agents run', async () => (await agents()).length === 2);
    const busy = await answer(ask(port, { prompt: 'hello' }));
    assert.equal(busy.statusCode, 429);
    busy.resume();
    hanging[0].destroy();
    await until('a disconnect stops one agent', async () => (await agents()).filter(alive).length === 1);

    server.kill('SIGTERM');
    const [code] = await Promise.race([exited, sleep(LIMIT_MS, ['did not exit'], { ref: false })]);
    assert.equal(code, 0, 'the server exits cleanly');
    assert.deepEqual((await agents()).filter(alive), [], 'no agent is left behind');
    console.log(`${language}: ok`);
  } catch (error) {
    console.error(`${language}: failed\n${log}`);
    throw error;
  } finally {
    server.kill('SIGKILL');
    for (const pid of (await agents()).filter(alive)) process.kill(pid, 'SIGKILL');
    await rm(scratch, { recursive: true, force: true });
  }
}

const languages = process.argv.length > 2 ? process.argv.slice(2) : ['node', 'python', 'go'];
const outcomes = await Promise.allSettled(languages.map((language, index) => check(language, 43110 + index)));
for (const { reason } of outcomes) if (reason) console.error(reason);
process.exitCode = outcomes.some(({ status }) => status === 'rejected') ? 1 : 0;
