import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { chmod, mkdir, readdir, readFile, realpath, symlink, writeFile } from 'node:fs/promises';
import { delimiter, dirname, join, relative } from 'node:path';
import { describe, it } from 'node:test';
import { run, runToCompletion } from '../src/runner.ts';
import type { AgentEvent, ErrorKind, Harness, RunResult, RunSpec } from '../src/types.ts';
import {
  collect,
  FAKE_BIN,
  fakePids,
  fakeSpec,
  firstEvent,
  isFakePids,
  reap,
  waitForDeath,
  withTempDir,
} from './helpers/fake.ts';

function assertDoneLast(events: AgentEvent[]): RunResult {
  const last = events.at(-1);
  assert.equal(last?.type, 'done', `last event is ${last?.type}`);
  assert.equal(events.filter((event) => event.type === 'done').length, 1);
  return (last as Extract<AgentEvent, { type: 'done' }>).result;
}

describe('run: normal completion', () => {
  it('streams start, text and usage, then done with the result last', async () => {
    const agentRun = run(fakeSpec({ FAKE_TEXT: 'hello there' }));
    const events = await collect(agentRun);
    const result = assertDoneLast(events);
    assert.deepEqual(
      events.map((event) => event.type),
      ['start', 'text', 'usage', 'done'],
    );
    assert.equal(result.ok, true);
    assert.equal(result.text, 'hello there');
    assert.equal(result.sessionId, 'fake-session-0001');
    assert.equal(result.exitCode, 0);
    assert.deepEqual(await agentRun.result, result);
    const start = events[0] as Extract<AgentEvent, { type: 'start' }>;
    assert.equal(start.auth, 'subscription');
    assert.ok(start.raw, 'non-done events carry the raw harness line');
  });

  it('buffers every event when nobody iterates until the run is over', async () => {
    const agentRun = run(fakeSpec());
    const result = await agentRun.result;
    const events = await collect(agentRun);
    assert.equal(assertDoneLast(events), result);
    assert.equal(events[0]?.type, 'start');
  });

  it('runToCompletion resolves the same result', async () => {
    const result = await runToCompletion(fakeSpec({ FAKE_TEXT: 'x' }));
    assert.equal(result.ok, true);
    assert.equal(result.text, 'x');
  });

  it('delivers a 1 MB prompt with multi-byte characters intact through stdin', async () => {
    const unit = 'Привет, мир! 🧩 emoji + кириллица; ';
    const prompt = unit.repeat(Math.ceil((1024 * 1024) / Buffer.byteLength(unit)));
    assert.ok(Buffer.byteLength(prompt) >= 1024 * 1024);
    const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'echo' }, { prompt }));
    assert.equal(result.ok, true, result.error?.message ?? '');
    assert.equal(result.text.length, prompt.length);
    assert.ok(result.text === prompt, 'echoed prompt differs from the one sent');
  });

  it('parses a final line that has no trailing newline', async () => {
    const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'no-newline' }));
    assert.equal(result.ok, true, result.error?.message ?? '');
    assert.equal(result.text, 'tail');
  });

  it('replays a captured claude fixture into a successful run', async () => {
    const fixture = new URL('./fixtures/claude/reply-ok.jsonl', import.meta.url).pathname;
    const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'replay', FAKE_FIXTURE: fixture }));
    assert.equal(result.ok, true, result.error?.message ?? '');
    assert.equal(result.text, 'OK');
  });
});

describe('run: failures', () => {
  it('reports a missing binary as a spawn error', async () => {
    const events = await collect(run(fakeSpec({}, { bin: '/nonexistent/llmb-no-such-bin' })));
    const result = assertDoneLast(events);
    assert.equal(result.error?.kind, 'spawn');
    assert.match(result.error?.message ?? '', /ENOENT/);
    assert.ok(events.some((event) => event.type === 'error'));
  });

  it('reports a non-executable binary as a spawn error', async () => {
    await withTempDir(async (dir) => {
      const bin = join(dir, 'not-executable');
      await writeFile(bin, '#!/bin/sh\necho hi\n');
      await chmod(bin, 0o644);
      const result = await runToCompletion(fakeSpec({}, { bin }));
      assert.equal(result.error?.kind, 'spawn');
    });
  });

  it('rejects NUL bytes in env values as invalid_spec instead of letting spawn() throw', async () => {
    const result = await runToCompletion(fakeSpec({ FAKE_BAD: 'nul\0byte' }));
    assert.equal(result.error?.kind, 'invalid_spec');
    assert.match(result.error?.message ?? '', /NUL/);
  });

  it('classifies a non-zero exit with an auth message on stderr', async () => {
    const result = await runToCompletion(
      fakeSpec({ FAKE_MODE: 'fail', FAKE_STDERR: 'Not logged in · Please run /login' }),
    );
    assert.equal(result.ok, false);
    assert.equal(result.error?.kind, 'auth');
    assert.equal(result.exitCode, 1);
    assert.match(result.stderr, /Not logged in/);
  });

  it('reports an unexplained non-zero exit as an agent error with the stderr tail', async () => {
    const result = await runToCompletion(
      fakeSpec({ FAKE_MODE: 'fail', FAKE_STDERR: 'kaboom happened', FAKE_EXIT: '7' }),
    );
    assert.equal(result.error?.kind, 'agent');
    assert.match(result.error?.message ?? '', /code 7: kaboom happened/);
    assert.equal(result.exitCode, 7);
  });

  it('reports a clean exit without a result line as an agent error', async () => {
    const events = await collect(run(fakeSpec({ FAKE_MODE: 'no-result' })));
    const result = assertDoneLast(events);
    assert.equal(result.error?.kind, 'agent');
    assert.match(result.error?.message ?? '', /without reporting a result/);
    assert.equal(result.text, 'partial');
  });

  it('surfaces an in-stream auth failure from a captured fixture', async () => {
    const fixture = new URL('./fixtures/claude/auth-expired.jsonl', import.meta.url).pathname;
    const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'replay', FAKE_FIXTURE: fixture, FAKE_EXIT: '1' }));
    assert.equal(result.error?.kind, 'auth');
  });
});

describe('run: stopping', () => {
  it('times out, kills the whole process group and reports kind timeout', async () => {
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      const agentRun = run(fakeSpec({ FAKE_MODE: 'hang' }, { timeoutMs: 400 }));
      pids = fakePids(await firstEvent(agentRun, isFakePids));
      const result = await agentRun.result;
      assert.equal(result.error?.kind, 'timeout');
      assert.equal(result.signal, 'SIGTERM');
      assert.ok(await waitForDeath(pids.leader), 'leader still alive');
      assert.ok(await waitForDeath(pids.grandchild), 'grandchild still alive');
    } finally {
      reap(pids?.grandchild);
    }
  });

  it('abort() kills the process group and reports kind aborted', async () => {
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      const agentRun = run(fakeSpec({ FAKE_MODE: 'hang' }));
      const iterator = agentRun[Symbol.asyncIterator]();
      const stream = { [Symbol.asyncIterator]: () => iterator };
      pids = fakePids(await firstEvent(stream, isFakePids));
      agentRun.abort();
      const events = await collect(stream);
      const result = assertDoneLast(events);
      assert.equal(result.error?.kind, 'aborted');
      assert.ok(await waitForDeath(pids.grandchild), 'grandchild still alive');
    } finally {
      reap(pids?.grandchild);
    }
  });

  it('an abort of spec.signal stops a running child', async () => {
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      const controller = new AbortController();
      const agentRun = run(fakeSpec({ FAKE_MODE: 'hang' }, { signal: controller.signal }));
      pids = fakePids(await firstEvent(agentRun, isFakePids));
      controller.abort();
      assert.equal((await agentRun.result).error?.kind, 'aborted');
      assert.ok(await waitForDeath(pids.grandchild));
    } finally {
      reap(pids?.grandchild);
    }
  });

  for (const [label, stop] of [
    ['timeout', { timeoutMs: 400 }],
    ['abort', {}],
  ] as const) {
    it(`${label} also kills a descendant that moved to its own process group`, async () => {
      let pids: { leader: number; grandchild: number } | undefined;
      try {
        const agentRun = run(fakeSpec({ FAKE_MODE: 'hang', FAKE_GRANDCHILD: 'own-group' }, stop));
        pids = fakePids(await firstEvent(agentRun, isFakePids));
        if (label === 'abort') agentRun.abort();
        await agentRun.result;
        assert.ok(await waitForDeath(pids.grandchild, 2000), 'own-group descendant survived');
      } finally {
        reap(pids?.grandchild);
      }
    });
  }

  for (const ending of ['abort', 'normal exit'] as const) {
    it(`${ending} kills a background job that was reparented to init after its shell exited`, async () => {
      let pids: { leader: number; grandchild: number } | undefined;
      try {
        const agentRun = run(
          fakeSpec({ FAKE_MODE: 'orphan', ...(ending === 'normal exit' && { FAKE_ORPHAN_EXIT: '1' }) }),
        );
        pids = fakePids(await firstEvent(agentRun, isFakePids));
        if (ending === 'abort') {
          await new Promise((resolve) => setTimeout(resolve, 3000));
          agentRun.abort();
        }
        const result = await agentRun.result;
        assert.equal(result.error?.kind, ending === 'abort' ? 'aborted' : undefined);
        assert.ok(await waitForDeath(pids.grandchild, 2000), 'reparented background job survived');
      } finally {
        reap(pids?.grandchild);
      }
    });
  }

  it('a timeout firing while a finished run drains its output does not turn success into a timeout', async () => {
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      // An own-group grandchild keeps the pipes open after the leader exits, so the run sits in its drain grace.
      const agentRun = run(fakeSpec({ FAKE_MODE: 'linger', FAKE_GRANDCHILD: 'own-group' }, { timeoutMs: 300 }));
      pids = fakePids(await firstEvent(agentRun, isFakePids));
      const result = await agentRun.result;
      assert.equal(result.ok, true, result.error?.message ?? 'run failed');
      assert.equal(result.text, 'OK');
    } finally {
      reap(pids?.grandchild);
    }
  });

  it('SIGKILLs a grandchild that ignores SIGTERM as soon as the leader is gone', async () => {
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      const agentRun = run(fakeSpec({ FAKE_MODE: 'hang', FAKE_GRANDCHILD: 'stubborn' }, { timeoutMs: 300 }));
      pids = fakePids(await firstEvent(agentRun, isFakePids));
      const result = await agentRun.result;
      assert.equal(result.error?.kind, 'timeout');
      assert.ok(await waitForDeath(pids.grandchild, 1000), 'SIGTERM-ignoring grandchild survived the leader');
    } finally {
      reap(pids?.grandchild);
    }
  });

  it('escalates to SIGKILL when the leader ignores SIGTERM', async () => {
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      const agentRun = run(fakeSpec({ FAKE_MODE: 'hang', FAKE_IGNORE_TERM: '1' }, { timeoutMs: 200 }));
      pids = fakePids(await firstEvent(agentRun, isFakePids));
      const result = await agentRun.result;
      assert.equal(result.error?.kind, 'timeout');
      assert.equal(result.signal, 'SIGKILL');
      assert.ok(await waitForDeath(pids.grandchild));
    } finally {
      reap(pids?.leader);
      reap(pids?.grandchild);
    }
  });

  it('does not wait forever on a grandchild that keeps stdout open after the leader exits', async () => {
    let pids: { leader: number; grandchild: number } | undefined;
    try {
      const agentRun = run(fakeSpec({ FAKE_MODE: 'linger' }, { timeoutMs: 20_000 }));
      pids = fakePids(await firstEvent(agentRun, isFakePids));
      const result = await agentRun.result;
      assert.equal(result.ok, true, result.error?.message ?? '');
      assert.equal(result.text, 'OK');
      assert.ok(result.durationMs < 5000, `took ${result.durationMs} ms`);
      assert.ok(await waitForDeath(pids.grandchild), 'leftover grandchild still alive');
    } finally {
      reap(pids?.grandchild);
    }
  });

  it('spawns nothing when the signal is already aborted', async () => {
    await withTempDir(async (dir) => {
      const dump = join(dir, 'dump.json');
      const result = await runToCompletion(fakeSpec({ FAKE_DUMP: dump }, { signal: AbortSignal.abort() }));
      assert.equal(result.error?.kind, 'aborted');
      assert.equal(existsSync(dump), false, 'the harness was started');
    });
  });

  it('abort() right after run() spawns nothing', async () => {
    await withTempDir(async (dir) => {
      const dump = join(dir, 'dump.json');
      const agentRun = run(fakeSpec({ FAKE_DUMP: dump }));
      agentRun.abort();
      assert.equal((await agentRun.result).error?.kind, 'aborted');
      assert.equal(existsSync(dump), false, 'the harness was started');
    });
  });

  it('never loses an abort that lands while the run is still being prepared', async () => {
    await withTempDir(async (cwd) => {
      for (let ticks = 0; ticks < 12; ticks++) {
        const agentRun = run(fakeSpec({}, { cwd }));
        for (let i = 0; i < ticks; i++) await new Promise((resolve) => setImmediate(resolve));
        agentRun.abort();
        const result = await agentRun.result;
        assert.equal(result.error?.kind, 'aborted', `abort after ${ticks} ticks gave ${result.error?.kind ?? 'ok'}`);
      }
    });
  });
});

describe('run: billing guard', () => {
  it('kills a run that reveals API-key billing with kind billing', async () => {
    const agentRun = run(fakeSpec({ FAKE_MODE: 'api-key' }, { timeoutMs: 10_000 }));
    const events = await collect(agentRun);
    const result = assertDoneLast(events);
    assert.equal(result.error?.kind, 'billing');
    assert.ok(result.durationMs < 5000);
    const start = events.find((event) => event.type === 'start');
    assert.equal(start?.type === 'start' && start.auth, 'api-key');
  });

  it('is off when allowApiKeys is set', async () => {
    const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'api-key' }, { allowApiKeys: true, timeoutMs: 400 }));
    assert.equal(result.error?.kind, 'timeout');
  });

  it('requireSubscription overrides allowApiKeys', async () => {
    const result = await runToCompletion(
      fakeSpec({ FAKE_MODE: 'api-key' }, { allowApiKeys: true, requireSubscription: true, timeoutMs: 10_000 }),
    );
    assert.equal(result.error?.kind, 'billing');
  });
});

describe('run: subscription check before spawning', () => {
  const blocked: [string, Harness, Record<string, string>, ErrorKind, RegExp][] = [
    ['a claude API-key login', 'claude', { FAKE_AUTH_METHOD: 'api_key' }, 'billing', /would bill api_key/],
    [
      'a claude auth token that is not a subscription token',
      'claude',
      { FAKE_AUTH_METHOD: 'oauth_token', FAKE_TOKEN_IN_SETTINGS: '1' },
      'billing',
      /oauth_token/,
    ],
    ['a third-party claude provider', 'claude', { FAKE_AUTH_METHOD: 'third_party' }, 'billing', /third_party/],
    ['a logged-out claude', 'claude', { FAKE_AUTH_LOGGED_IN: '0' }, 'auth', /claude auth login/],
    [
      'a codex API-key login',
      'codex',
      { FAKE_LOGIN_STATUS: 'Logged in using an API key - sk-***' },
      'billing',
      /API key/,
    ],
    ['a logged-out codex', 'codex', { FAKE_LOGIN_STATUS: 'Not logged in' }, 'auth', /codex login/],
  ];
  for (const [name, harness, fake, kind, message] of blocked) {
    it(`refuses ${name} as ${kind} without starting the run`, async () => {
      await withTempDir(async (dir) => {
        const dump = join(dir, 'dump.json');
        const result = await runToCompletion(fakeSpec({ ...fake, FAKE_FORMAT: harness, FAKE_DUMP: dump }, { harness }));
        assert.equal(result.error?.kind, kind);
        assert.match(result.error?.message ?? '', message);
        assert.equal(existsSync(dump), false, 'the harness was started');
      });
    });
  }

  it('accepts a claude.ai login and a ChatGPT login', async () => {
    assert.equal((await runToCompletion(fakeSpec({ FAKE_AUTH_METHOD: 'claude.ai' }))).ok, true);
    assert.equal((await runToCompletion(fakeSpec({ FAKE_FORMAT: 'codex' }, { harness: 'codex' }))).ok, true);
  });

  it('accepts a claude oauth token when it is the setup-token subscription token', async () => {
    const result = await runToCompletion(
      fakeSpec({ FAKE_AUTH_METHOD: 'oauth_token', CLAUDE_CODE_OAUTH_TOKEN: 'sub-token' }),
    );
    assert.equal(result.ok, true, result.error?.message ?? 'run failed');
  });

  it('refuses a claude auth token from settings even alongside a setup-token', async () => {
    const result = await runToCompletion(
      fakeSpec({ FAKE_AUTH_METHOD: 'oauth_token', FAKE_TOKEN_IN_SETTINGS: '1', CLAUDE_CODE_OAUTH_TOKEN: 'sub-token' }),
    );
    assert.equal(result.error?.kind, 'billing');
  });

  it('refuses codex when an API key would override its ChatGPT login, even with requireSubscription forced on', async () => {
    const result = await runToCompletion(
      fakeSpec(
        { FAKE_FORMAT: 'codex', CODEX_API_KEY: 'sk-x' },
        { harness: 'codex', allowApiKeys: true, requireSubscription: true },
      ),
    );
    assert.equal(result.error?.kind, 'billing');
    assert.match(result.error?.message ?? '', /CODEX_API_KEY/);
  });

  it('fails closed when the login check cannot run the binary', async () => {
    const result = await runToCompletion(fakeSpec({}, { bin: '/nonexistent/llmb-claude' }));
    assert.equal(result.error?.kind, 'spawn');
    assert.match(result.error?.message ?? '', /check the login/);
  });

  it('checks and runs the same binary when bin is relative', async () => {
    await withTempDir(async (dir) => {
      const dump = join(dir, 'dump.json');
      const relativeBin = relative(process.cwd(), FAKE_BIN);
      const result = await runToCompletion(
        fakeSpec({ FAKE_DUMP: dump, FAKE_AUTH_METHOD: 'api_key' }, { bin: relativeBin, cwd: dir }),
      );
      assert.equal(result.error?.kind, 'billing', 'the check must ask the binary the run would execute');
      assert.equal(existsSync(dump), false);
    });
  });

  it('is skipped when API keys are allowed', async () => {
    const result = await runToCompletion(fakeSpec({ FAKE_AUTH_METHOD: 'api_key' }, { allowApiKeys: true }));
    assert.equal(result.ok, true, result.error?.message ?? 'run failed');
  });
});

describe('run: spec validation', () => {
  const cases: [string, Partial<RunSpec>, RegExp][] = [
    ['a resume id that is not a UUID', { resume: 'my-card-42' }, /UUID/],
    ['an empty resume id', { resume: '' }, /UUID/],
    ['a flag-like resume id', { resume: '--last' }, /UUID/],
    ['a sandbox of another kind', { sandbox: { kind: 'vm' } as unknown as RunSpec['sandbox'] }, /kind: "docker"/],
    ['a sandbox home docker cannot name', { sandbox: { kind: 'docker', home: '../etc' } }, /invalid docker home name/],
    [
      'a sandbox mount that does not exist',
      { sandbox: { kind: 'docker', mounts: ['/nonexistent/llmb-mount'] } },
      /does not exist/,
    ],
    ['a NUL byte in the system prompt', { systemPrompt: 'a\0b' }, /NUL/],
    ['a NUL byte in a sandbox field', { sandbox: { kind: 'docker', image: 'img\0' } }, /NUL/],
    [
      'a system prompt too large for one argument',
      { systemPrompt: 'x'.repeat(110 * 1024) },
      /single command-line argument/,
    ],
    [
      'allowApiKeys given as a string',
      { allowApiKeys: 'false' as unknown as boolean },
      /allowApiKeys must be a boolean/,
    ],
    [
      'requireSubscription given as a number',
      { requireSubscription: 0 as unknown as boolean },
      /requireSubscription must be a boolean/,
    ],
    ['a signal that is not an AbortSignal', { signal: {} as AbortSignal }, /signal/],
    [
      'an unknown sandbox key',
      { sandbox: { kind: 'docker', hom: 'x' } as unknown as RunSpec['sandbox'] },
      /unknown sandbox key "hom"/,
    ],
    ['non-finite sandbox cpus', { sandbox: { kind: 'docker', cpus: Number.POSITIVE_INFINITY } }, /cpus/],
    ['empty prompt', { prompt: '   ' }, /prompt is empty/],
    ['unknown harness', { harness: 'gemini' as RunSpec['harness'] }, /unknown harness/],
    ['bad permission', { permission: 'root' as RunSpec['permission'] }, /unknown permission/],
    ['bad effort', { effort: 'extreme' as RunSpec['effort'] }, /unknown effort/],
    ['missing cwd', { cwd: '/nonexistent/llmb-cwd' }, /not a directory/],
    ['missing addDir', { addDirs: ['/nonexistent/llmb-dir'] }, /not a directory/],
    ['resume with ephemeral', { resume: 'abc', ephemeral: true }, /mutually exclusive/],
    ['zero timeout', { timeoutMs: 0 }, /timeoutMs/],
    ['timeout setTimeout cannot hold', { timeoutMs: 30 * 24 * 3600 * 1000 }, /timeoutMs/],
    ['addDirs as a string', { addDirs: 'dir' as unknown as string[] }, /addDirs/],
    ['extraArgs as a string', { extraArgs: '--foo' as unknown as string[] }, /extraArgs/],
    ['non-string env value', { env: { FAKE_MODE: 'ok', N: 1 as unknown as string } }, /env/],
    ['empty bin', { bin: '' }, /bin/],
  ];
  for (const [name, overrides, message] of cases) {
    it(`rejects ${name} as invalid_spec without spawning`, async () => {
      await withTempDir(async (dir) => {
        const dump = join(dir, 'dump.json');
        const spec = fakeSpec({ FAKE_DUMP: dump }, overrides);
        if (overrides.env) spec.env = { ...overrides.env, FAKE_DUMP: dump };
        const events = await collect(run(spec));
        const result = assertDoneLast(events);
        assert.equal(result.error?.kind, 'invalid_spec');
        assert.match(result.error?.message ?? '', message);
        assert.equal(existsSync(dump), false, 'the harness was started');
      });
    });
  }
});

describe('run: what the harness receives', () => {
  for (const harness of ['claude', 'codex'] as const) {
    it(`hands ${harness} absolute cwd and addDirs when the caller gave relative ones`, async () => {
      await withTempDir(async (dir) => {
        const work = join(dir, 'work');
        const extra = join(dir, 'extra');
        await mkdir(work);
        await mkdir(extra);
        const dump = join(dir, 'dump.json');
        const fake: Record<string, string> =
          harness === 'codex' ? { FAKE_DUMP: dump, FAKE_FORMAT: 'codex' } : { FAKE_DUMP: dump };
        const result = await runToCompletion(
          fakeSpec(fake, { harness, cwd: relative(process.cwd(), work), addDirs: [relative(process.cwd(), extra)] }),
        );
        assert.equal(result.ok, true, result.error?.message ?? '');
        const seen = JSON.parse(await readFile(dump, 'utf8')) as { cwd: string; argv: string[] };
        assert.equal(await realpath(seen.cwd), await realpath(work));
        // Whatever flag spelling the adapter uses, each path must arrive as the exact absolute path.
        const pathArgs = seen.argv.map((arg) => arg.replace(/^--?[\w-]+=/, ''));
        assert.ok(pathArgs.includes(extra), `absolute add-dir missing from ${seen.argv.join(' ')}`);
        if (harness === 'codex') assert.ok(pathArgs.includes(work), `absolute -C missing from ${seen.argv.join(' ')}`);
        assert.ok(!pathArgs.some((arg) => arg.startsWith('..')), `relative path leaked into ${seen.argv.join(' ')}`);
      });
    });
  }

  it('gives the harness a sanitized env with spec.env merged over it', async () => {
    await withTempDir(async (dir) => {
      const dump = join(dir, 'dump.json');
      const saved = { CLAUDECODE: process.env.CLAUDECODE, ANTHROPIC_API_KEY: process.env.ANTHROPIC_API_KEY };
      process.env.CLAUDECODE = '1';
      process.env.ANTHROPIC_API_KEY = 'sk-ant-fake-000';
      try {
        const result = await runToCompletion(fakeSpec({ FAKE_DUMP: dump, EXTRA_FROM_SPEC: 'yes' }));
        assert.equal(result.ok, true, result.error?.message ?? '');
      } finally {
        restoreEnv(saved);
      }
      const seen = JSON.parse(await readFile(dump, 'utf8')) as { env: Record<string, string> };
      assert.equal(seen.env.CLAUDECODE, undefined);
      assert.equal(seen.env.ANTHROPIC_API_KEY, undefined);
      assert.equal(seen.env.EXTRA_FROM_SPEC, 'yes');
    });
  });

  it('treats an empty LLMB_CLAUDE_BIN as unset and looks the harness name up on PATH', async () => {
    await withTempDir(async (dir) => {
      await symlink(FAKE_BIN, join(dir, 'claude'));
      // Only the fake's dir, node's dir (for the shebang) and the system dirs: a real claude cannot be reached.
      const saved = { PATH: process.env.PATH, LLMB_CLAUDE_BIN: process.env.LLMB_CLAUDE_BIN };
      process.env.PATH = [dir, dirname(process.execPath), '/usr/bin', '/bin'].join(delimiter);
      process.env.LLMB_CLAUDE_BIN = '';
      try {
        const result = await runToCompletion(fakeSpec({ FAKE_TEXT: 'via PATH' }, { bin: undefined }));
        assert.equal(result.ok, true, result.error?.message ?? '');
        assert.equal(result.text, 'via PATH');
      } finally {
        restoreEnv(saved);
      }
    });
  });

  it('removes its private tmp dir once the run is over', async () => {
    await withTempDir(async (dir) => {
      const saved = { TMPDIR: process.env.TMPDIR };
      process.env.TMPDIR = dir;
      let pids: { leader: number; grandchild: number } | undefined;
      try {
        const agentRun = run(fakeSpec({ FAKE_MODE: 'hang' }));
        pids = fakePids(await firstEvent(agentRun, isFakePids));
        const during = (await readdir(dir)).filter((name) => name.startsWith('llmb-'));
        assert.equal(during.length, 1, 'expected one llmb- tmp dir while running');
        agentRun.abort();
        await agentRun.result;
        assert.deepEqual(await readdir(dir), []);
      } finally {
        restoreEnv(saved);
        reap(pids?.grandchild);
      }
    });
  });

  it('removes the tmp dir after a failed run too', async () => {
    await withTempDir(async (dir) => {
      const saved = { TMPDIR: process.env.TMPDIR };
      process.env.TMPDIR = dir;
      try {
        const result = await runToCompletion(fakeSpec({ FAKE_MODE: 'fail' }));
        assert.equal(result.ok, false);
        assert.deepEqual(await readdir(dir), []);
      } finally {
        restoreEnv(saved);
      }
    });
  });

  it('leaves a running process nothing to find once every run is over', async () => {
    const runs = Array.from({ length: 4 }, () => run(fakeSpec({ FAKE_MODE: 'hang' }, { timeoutMs: 300 })));
    const pids = await Promise.all(runs.map(async (agentRun) => fakePids(await firstEvent(agentRun, isFakePids))));
    try {
      await Promise.all(runs.map((agentRun) => agentRun.result));
      for (const { leader, grandchild } of pids) {
        assert.ok(await waitForDeath(leader));
        assert.ok(await waitForDeath(grandchild));
      }
    } finally {
      for (const { grandchild } of pids) reap(grandchild);
    }
  });
});

function restoreEnv(saved: Record<string, string | undefined>): void {
  for (const [key, value] of Object.entries(saved)) {
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
}
