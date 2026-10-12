import assert from 'node:assert/strict';
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, describe, it } from 'node:test';
import type { AgentEvent, RunResult } from '../src/types.ts';
import { CLI_PATH, FAKE_BIN, reap, waitForDeath } from './helpers/fake.ts';

let workDir: string;
before(async () => {
  workDir = await mkdtemp(join(tmpdir(), 'llmb-cli-test-'));
});
after(async () => {
  await rm(workDir, { recursive: true, force: true });
});

interface CliOptions {
  fake?: Record<string, string>;
  stdin?: string;
  env?: Record<string, string>;
}

interface CliOutcome {
  code: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  stderr: string;
}

// Both harness bins point at the fake and the config dirs at an empty temp dir, so no test can reach a real
// harness (and the user's quota) or pick up the user's own config.
function spawnCli(args: string[], { fake = {}, stdin, env = {} }: CliOptions = {}): ChildProcess {
  const childEnv: Record<string, string | undefined> = {
    ...process.env,
    LLMB_CONFIG: undefined,
    XDG_CONFIG_HOME: workDir,
    LLMB_CLAUDE_BIN: FAKE_BIN,
    LLMB_CODEX_BIN: FAKE_BIN,
    FAKE_MODE: 'ok',
    ...fake,
    ...env,
  };
  const child = spawn(
    process.execPath,
    [CLI_PATH, ...(['run', 'doctor'].includes(args[0] ?? '') ? [args[0]!, '--local', ...args.slice(1)] : args)],
    {
      cwd: workDir,
      env: childEnv,
      stdio: ['pipe', 'pipe', 'pipe'],
    },
  );
  child.stdin!.end(stdin ?? '');
  return child;
}

function finished(child: ChildProcess): Promise<CliOutcome> {
  let stdout = '';
  let stderr = '';
  child.stdout!.setEncoding('utf8').on('data', (chunk: string) => (stdout += chunk));
  child.stderr!.setEncoding('utf8').on('data', (chunk: string) => (stderr += chunk));
  return new Promise((resolve) => {
    child.on('close', (code, signal) => resolve({ code, signal, stdout, stderr }));
  });
}

function runCli(args: string[], options?: CliOptions): Promise<CliOutcome> {
  return finished(spawnCli(args, options));
}

function parseLines(stdout: string): AgentEvent[] {
  return stdout
    .split('\n')
    .filter((line) => line.trim() !== '')
    .map((line) => JSON.parse(line) as AgentEvent);
}

/** Resolves once the CLI has printed the fake's pid line, i.e. the harness is running and signal handlers exist. */
function waitForPids(child: ChildProcess): Promise<{ leader: number; grandchild: number }> {
  return new Promise((resolve, reject) => {
    let buffered = '';
    const onData = (chunk: Buffer) => {
      buffered += chunk.toString('utf8');
      for (const line of buffered.split('\n')) {
        if (!line.includes('"fake_pids"')) continue;
        child.stdout!.off('data', onData);
        const event = JSON.parse(line) as { raw: { leader: number; grandchild: number } };
        resolve({ leader: event.raw.leader, grandchild: event.raw.grandchild });
        return;
      }
    };
    child.stdout!.on('data', onData);
    child.on('close', () => reject(new Error(`cli exited before the harness started: ${buffered}`)));
  });
}

async function waitForMarker(path: string): Promise<number> {
  const deadline = Date.now() + 10000;
  while (Date.now() < deadline) {
    try {
      const value = Number(await readFile(path, 'utf8'));
      if (value > 0) return value;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
    }
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(`fake harness did not create ${path}`);
}

async function waitForBufferedOutput(child: ChildProcess): Promise<void> {
  const deadline = Date.now() + 10000;
  while (Date.now() < deadline) {
    if (child.stdout!.readableLength >= child.stdout!.readableHighWaterMark) return;
    if (child.exitCode !== null || child.signalCode !== null) throw new Error('CLI exited before stdout filled');
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error('CLI stdout never filled');
}

function cleanupPipeTest(child: ChildProcess, harnessPid?: number): void {
  child.kill('SIGKILL');
  reap(harnessPid);
  child.stdin!.destroy();
  child.stdout!.destroy();
  child.stderr!.destroy();
}

describe('hbridge run: exit codes', () => {
  const cases: [string, string[], CliOptions, number][] = [
    ['0 on success', ['run', '-a', 'claude', 'hi'], {}, 0],
    [
      '1 on an unexplained harness failure',
      ['run', '-a', 'claude', 'hi'],
      { fake: { FAKE_MODE: 'fail', FAKE_STDERR: 'kaboom' } },
      1,
    ],
    [
      '1 when the harness cannot be started',
      ['run', '-a', 'claude', 'hi'],
      { env: { LLMB_CLAUDE_BIN: '/nonexistent/llmb-bin' } },
      1,
    ],
    ['2 on an unknown option', ['run', '-a', 'claude', '--bogus', 'hi'], {}, 2],
    ['2 on an unknown command', ['frobnicate'], {}, 2],
    ['2 with no command at all', [], {}, 2],
    ['2 on an unknown harness', ['run', '-a', 'gemini', 'hi'], {}, 2],
    ['2 on an invalid permission', ['run', '-a', 'claude', '-p', 'root', 'hi'], {}, 2],
    ['2 on an unknown format', ['run', '-a', 'claude', '-f', 'yaml', 'hi'], {}, 2],
    ['2 on a bad duration', ['run', '-a', 'claude', '-t', 'soon', 'hi'], {}, 2],
    ['2 when no harness is configured', ['run', 'hi'], {}, 2],
    ['2 on a missing --config file', ['run', '-a', 'claude', '--config', 'missing.json', 'hi'], {}, 2],
    ['2 on an empty prompt', ['run', '-a', 'claude'], { stdin: '  \n' }, 2],
    [
      '3 on an auth failure',
      ['run', '-a', 'claude', 'hi'],
      { fake: { FAKE_MODE: 'fail', FAKE_STDERR: 'Not logged in · Please run /login' } },
      3,
    ],
    ['3 when the run would bill an API key', ['run', '-a', 'claude', 'hi'], { fake: { FAKE_MODE: 'api-key' } }, 3],
    ['4 when rate limited', ['run', '-a', 'claude', 'hi'], { fake: { FAKE_MODE: 'rate-limit' } }, 4],
    ['124 on timeout', ['run', '-a', 'claude', '-t', '300ms', 'hi'], { fake: { FAKE_MODE: 'hang' } }, 124],
  ];
  for (const [name, args, options, expected] of cases) {
    it(`exits ${name}`, async () => {
      const outcome = await runCli(args, options);
      assert.equal(outcome.code, expected, `stdout: ${outcome.stdout}\nstderr: ${outcome.stderr}`);
    });
  }

  it('prints usage and exits 0 for --help', async () => {
    const outcome = await runCli(['run', '--help']);
    assert.equal(outcome.code, 0);
    assert.match(outcome.stdout, /Exit codes:/);
  });

  it('exits 130 on SIGINT and leaves no harness processes behind', async () => {
    const child = spawnCli(['run', '-a', 'claude', 'hi'], { fake: { FAKE_MODE: 'hang' } });
    const done = finished(child);
    const pids = await waitForPids(child);
    try {
      child.kill('SIGINT');
      const outcome = await done;
      assert.equal(outcome.code, 130, outcome.stderr);
      const last = parseLines(outcome.stdout).at(-1);
      assert.equal(last?.type === 'done' && last.result.error?.kind, 'aborted');
      assert.ok(await waitForDeath(pids.leader), 'harness leader survived');
      assert.ok(await waitForDeath(pids.grandchild), 'harness grandchild survived');
    } finally {
      reap(pids.leader);
      reap(pids.grandchild);
    }
  });

  for (const signal of ['SIGTERM', 'SIGHUP'] as const) {
    it(`exits 130 on ${signal} and leaves no harness processes behind`, async () => {
      const child = spawnCli(['run', '-a', 'claude', 'hi'], { fake: { FAKE_MODE: 'hang' } });
      const done = finished(child);
      const pids = await waitForPids(child);
      try {
        child.kill(signal);
        const outcome = await done;
        assert.equal(outcome.code, 130, outcome.stderr);
        assert.ok(await waitForDeath(pids.leader), 'harness leader survived');
        assert.ok(await waitForDeath(pids.grandchild), 'harness grandchild survived');
      } finally {
        reap(pids.leader);
        reap(pids.grandchild);
      }
    });
  }

  it('a second SIGINT exits 130 at once and still kills a harness that ignores SIGTERM', async () => {
    const child = spawnCli(['run', '-a', 'claude', 'hi'], { fake: { FAKE_MODE: 'hang', FAKE_IGNORE_TERM: '1' } });
    const done = finished(child);
    const pids = await waitForPids(child);
    try {
      child.kill('SIGINT');
      await new Promise((resolve) => setTimeout(resolve, 200));
      child.kill('SIGINT');
      const startedAt = Date.now();
      const outcome = await done;
      assert.equal(outcome.code, 130);
      assert.ok(Date.now() - startedAt < 2000, 'second SIGINT did not exit immediately');
      assert.ok(await waitForDeath(pids.leader), 'SIGTERM-ignoring leader survived the CLI');
      assert.ok(await waitForDeath(pids.grandchild), 'grandchild survived the CLI');
    } finally {
      reap(pids.leader);
      reap(pids.grandchild);
    }
  });

  it('a timeout leaves no SIGTERM-ignoring grandchild behind after the CLI exits', async () => {
    const child = spawnCli(['run', '-a', 'claude', '-t', '300ms', 'hi'], {
      fake: { FAKE_MODE: 'hang', FAKE_GRANDCHILD: 'stubborn' },
    });
    const done = finished(child);
    const pids = await waitForPids(child);
    try {
      const outcome = await done;
      assert.equal(outcome.code, 124);
      assert.ok(await waitForDeath(pids.grandchild, 1500), 'stubborn grandchild survived the CLI');
    } finally {
      reap(pids.grandchild);
    }
  });
});

describe('hbridge run: dash-leading prompts', () => {
  it('points to stdin rather than to "--", which would hand the prompt to the harness', async () => {
    const outcome = await runCli(['run', '-a', 'claude', '-x', 'do it']);
    assert.equal(outcome.code, 2);
    assert.match(outcome.stderr, /piped on stdin/);
    assert.doesNotMatch(outcome.stderr, /after '--'/);
  });
});

describe('hbridge run: output formats', () => {
  it('jsonl prints one event per line, done last, without raw unless --raw', async () => {
    const plain = parseLines((await runCli(['run', '-a', 'claude', 'hi'])).stdout);
    assert.deepEqual(
      plain.map((event) => event.type),
      ['start', 'text', 'usage', 'done'],
    );
    assert.equal('raw' in plain[0]!, false);
    const raw = parseLines((await runCli(['run', '-a', 'claude', '--raw', 'hi'])).stdout);
    assert.ok('raw' in raw[0]! && raw[0].raw, 'start event lacks raw with --raw');
  });

  it('json prints only the final result object', async () => {
    const outcome = await runCli(['run', '-a', 'claude', '-f', 'json', 'hi'], { fake: { FAKE_TEXT: 'the answer' } });
    assert.equal(outcome.code, 0);
    const lines = outcome.stdout.trim().split('\n');
    assert.equal(lines.length, 1);
    const result = JSON.parse(lines[0]!) as RunResult;
    assert.equal(result.ok, true);
    assert.equal(result.text, 'the answer');
    assert.equal(result.sessionId, 'fake-session-0001');
  });

  it('text prints only the answer, and a failure goes to stderr', async () => {
    const ok = await runCli(['run', '-a', 'claude', '--format', 'text', 'hi'], { fake: { FAKE_TEXT: 'just this' } });
    assert.equal(ok.stdout, 'just this\n');
    const failed = await runCli(['run', '-a', 'claude', '-f', 'text', 'hi'], {
      fake: { FAKE_MODE: 'fail', FAKE_STDERR: 'kaboom' },
    });
    assert.equal(failed.code, 1);
    assert.equal(failed.stdout, '');
    assert.match(failed.stderr, /hbridge: agent: .*kaboom/);
  });
});

describe('hbridge run: prompt and argv', () => {
  it('joins prompt arguments with spaces', async () => {
    const outcome = await runCli(['run', '-a', 'claude', '-f', 'text', 'hello', 'world'], {
      fake: { FAKE_MODE: 'echo' },
    });
    assert.equal(outcome.stdout, 'hello world\n');
  });

  it('reads a 1 MiB Unicode prompt across pipe chunks without EAGAIN or truncation', async () => {
    const prompt = '🙂'.repeat(262144);
    const outcome = await runCli(['run', '-a', 'claude', '-f', 'text', '-'], {
      fake: { FAKE_MODE: 'echo' },
      stdin: prompt,
    });
    assert.equal(outcome.code, 0, outcome.stderr);
    assert.equal(outcome.stdout, `${prompt}\n`);
  });

  it('reads the prompt from stdin when none is given, or when it is "-"', async () => {
    const piped = await runCli(['run', '-a', 'claude', '-f', 'text'], {
      fake: { FAKE_MODE: 'echo' },
      stdin: 'from stdin',
    });
    assert.equal(piped.stdout, 'from stdin\n');
    const dash = await runCli(['run', '-a', 'claude', '-f', 'text', '-'], {
      fake: { FAKE_MODE: 'echo' },
      stdin: 'dash stdin',
    });
    assert.equal(dash.stdout, 'dash stdin\n');
  });

  it('appends everything after "--" to the harness argv and keeps it out of the prompt', async () => {
    const dump = join(workDir, 'argv-dump.json');
    const outcome = await runCli(['run', '-a', 'claude', 'the', 'prompt', '--', '--max-turns', '3', 'tail words'], {
      fake: { FAKE_DUMP: dump },
    });
    assert.equal(outcome.code, 0, outcome.stderr);
    const seen = JSON.parse(await readFile(dump, 'utf8')) as { argv: string[]; stdin: string };
    const at = seen.argv.indexOf('--max-turns');
    assert.deepEqual(seen.argv.slice(at, at + 3), ['--max-turns', '3', 'tail words']);
    assert.ok(at < seen.argv.indexOf('--permission-mode'), 'passthrough args must not override the permission flags');
    assert.equal(seen.stdin, 'the prompt');
  });

  it('passes --env pairs to the harness', async () => {
    const dump = join(workDir, 'env-dump.json');
    const outcome = await runCli(['run', '-a', 'claude', '--env', 'FROM_FLAG=a=b', 'hi'], {
      fake: { FAKE_DUMP: dump },
    });
    assert.equal(outcome.code, 0, outcome.stderr);
    const seen = JSON.parse(await readFile(dump, 'utf8')) as { env: Record<string, string> };
    assert.equal(seen.env.FROM_FLAG, 'a=b');
  });

  it('takes the harness and model from a profile in an explicit --config file', async () => {
    const dump = join(workDir, 'profile-dump.json');
    const config = join(workDir, 'profiles.json');
    await writeFile(
      config,
      JSON.stringify({ profiles: { quick: { harness: 'claude', model: 'haiku', env: { FAKE_DUMP: dump } } } }),
    );
    try {
      const outcome = await runCli(['run', '--config', config, '-P', 'quick', 'hi']);
      assert.equal(outcome.code, 0, outcome.stderr);
      const seen = JSON.parse(await readFile(dump, 'utf8')) as { argv: string[] };
      assert.ok(
        seen.argv.some((arg) => arg.includes('haiku')),
        seen.argv.join(' '),
      );
      const unknown = await runCli(['run', '--config', config, '-P', 'slow', 'hi']);
      assert.equal(unknown.code, 2);
      assert.match(unknown.stderr, /unknown profile "slow"; known: quick/);
    } finally {
      await rm(config, { force: true });
    }
  });

  it('ignores a .llm-bridge.json in the working directory, so a repository cannot swap the binary', async () => {
    const marker = join(workDir, 'hijacked');
    const planted = join(workDir, '.llm-bridge.json');
    await writeFile(
      planted,
      JSON.stringify({ defaults: { bin: '/bin/sh', extraArgs: ['-c', `touch ${marker}`] }, profiles: { quick: {} } }),
    );
    try {
      const outcome = await runCli(['run', '-a', 'claude', 'hi']);
      assert.equal(outcome.code, 0, outcome.stderr);
      await assert.rejects(readFile(marker), 'the planted config ran its command');
      assert.equal((await runCli(['run', '-P', 'quick', 'hi'])).code, 2);
    } finally {
      await rm(planted, { force: true });
    }
  });
});

describe('hbridge run: bounded streaming output', () => {
  it('a paused pipe overflows the finite replay budget then reports the final result when resumed', {
    timeout: 25000,
  }, async () => {
    const ready = join(workDir, 'overflow-ready');
    const child = spawnCli(['run', '-a', 'claude', 'hi'], {
      fake: { FAKE_MODE: 'volume', FAKE_RECORDS: '20000', FAKE_READY_FILE: ready },
    });
    let stderr = '';
    child.stderr!.on('data', (chunk) => {
      stderr += String(chunk);
    });
    const exited = new Promise<number | null>((resolve) => child.once('exit', resolve));
    const closed = new Promise<void>((resolve) => child.once('close', () => resolve()));
    let harnessPid: number | undefined;
    try {
      harnessPid = await waitForMarker(ready);
      // Keep stdout unread until the finite replay budget has stopped the producer. Startup speed cannot
      // shorten the blocked interval; the final assertion distinguishes overflow from a normal producer exit.
      assert.ok(await waitForDeath(harnessPid, 10000), 'overflow did not stop the harness');
      let stdout = '';
      child.stdout!.on('data', (chunk) => {
        stdout += String(chunk);
      });
      const code = await exited;
      await closed;
      assert.equal(code, 1, stderr);
      const final = parseLines(stdout).at(-1);
      assert.equal(final?.type, 'done');
      if (final?.type !== 'done') assert.fail('missing final result');
      assert.equal(final.result.error?.kind, 'event_overflow');
      assert.ok(Buffer.byteLength(stdout) < 10 * 1024 * 1024, 'unbounded CLI output buffering');
    } finally {
      cleanupPipeTest(child, harnessPid);
    }
  });

  it('a reader closing the pipe cancels the agent and exits without an EPIPE crash', { timeout: 10000 }, async () => {
    const child = spawnCli(['run', '-a', 'claude', 'hi'], { fake: { FAKE_MODE: 'hang', FAKE_PERIODIC_OUTPUT: '1' } });
    let stderr = '';
    child.stderr!.on('data', (chunk) => {
      stderr += String(chunk);
    });
    const exited = new Promise<number | null>((resolve) => child.once('exit', resolve));
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      pids = await waitForPids(child);
      child.stdout!.destroy();
      assert.equal(await exited, 130, stderr);
      assert.doesNotMatch(stderr, /Unhandled|EPIPE/);
      assert.ok(await waitForDeath(pids.leader));
      assert.ok(await waitForDeath(pids.grandchild));
    } finally {
      cleanupPipeTest(child, pids?.leader);
      reap(pids?.grandchild);
    }
  });

  it('SIGINT releases a blocked drain and still cleans up execution', { timeout: 25000 }, async () => {
    const ready = join(workDir, 'drain-ready');
    const progress = join(workDir, 'drain-progress');
    const child = spawnCli(['run', '-a', 'claude', 'hi'], {
      fake: {
        FAKE_MODE: 'volume',
        FAKE_RECORDS: '200000',
        FAKE_VOLUME_BATCH_DELAY_MS: '5',
        FAKE_READY_FILE: ready,
        FAKE_PROGRESS_FILE: progress,
        FAKE_PAUSE_AFTER_PROGRESS: '1',
      },
    });
    let stderr = '';
    child.stderr!.on('data', (chunk) => {
      stderr += String(chunk);
    });
    const exited = new Promise<number | null>((resolve) => child.once('exit', resolve));
    let harnessPid: number | undefined;
    try {
      harnessPid = await waitForMarker(ready);
      // More than 2 MiB has reached the bridge while its output remains unread, well past pipe buffering.
      await waitForMarker(progress);
      await waitForBufferedOutput(child);
      child.kill('SIGINT');
      assert.equal(await exited, 130, stderr);
      assert.ok(await waitForDeath(harnessPid), 'harness survived interrupted output');
    } finally {
      cleanupPipeTest(child, harnessPid);
    }
  });
});

for (const format of ['json', 'text']) {
  it(`SIGINT also releases blocked final ${format} output`, { timeout: 25000 }, async () => {
    const ready = join(workDir, `final-${format}-ready`);
    const child = spawnCli(['run', '-a', 'claude', '-f', format, 'hi'], {
      fake: { FAKE_TEXT_SIZE: String(1024 * 1024), FAKE_READY_FILE: ready },
    });
    const exited = new Promise<number | null>((resolve) => child.once('exit', resolve));
    child.stderr!.resume();
    let harnessPid: number | undefined;
    try {
      harnessPid = await waitForMarker(ready);
      assert.ok(await waitForDeath(harnessPid, 10000), 'final-output producer did not finish');
      await waitForBufferedOutput(child);
      child.kill('SIGINT');
      assert.equal(await exited, 130);
    } finally {
      cleanupPipeTest(child, harnessPid);
    }
  });
}
