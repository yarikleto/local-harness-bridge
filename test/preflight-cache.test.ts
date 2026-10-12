import assert from 'node:assert/strict';
import { test } from 'node:test';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createSubscriptionLoginVerifier, LOGIN_CACHE_MAX_ENTRIES, type LoginTarget } from '../src/preflight.ts';
import type { RunError } from '../src/types.ts';

const target = (identity = '0'): LoginTarget => ({
  harness: 'claude',
  bin: '/fake/claude',
  env: { ID: identity },
  forwardEnv: [],
});

test('stored login changes remain cached during TTL and are rechecked at exact expiry', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'llmb-login-cache-'));
  const bin = join(dir, 'claude');
  const login = join(dir, 'login.json');
  writeFileSync(
    bin,
    `#!${process.execPath}\nconst fs = require('node:fs'); process.stdout.write(fs.readFileSync(${JSON.stringify(login)}, 'utf8'));\n`,
    { mode: 0o755 },
  );
  const input = { ...target(), bin };
  let time = 0;
  const verify = createSubscriptionLoginVerifier({ now: () => time });
  try {
    writeFileSync(login, JSON.stringify({ loggedIn: true, authMethod: 'claude.ai' }));
    assert.equal(await verify(input), undefined);
    writeFileSync(login, JSON.stringify({ loggedIn: false }));
    time = 59_999;
    assert.equal(await verify(input), undefined);
    time = 60_000;
    assert.equal((await verify(input))?.kind, 'auth');
    // A failed check must not delay discovery of a repaired login.
    writeFileSync(login, JSON.stringify({ loggedIn: true, authMethod: 'claude.ai' }));
    assert.equal(await verify(input), undefined);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('high-cardinality environments evict the oldest success; hits do not change FIFO order', async () => {
  const checked: string[] = [];
  const verify = createSubscriptionLoginVerifier({
    now: () => 0,
    check: async (input) => {
      checked.push(input.env.ID!);
      return undefined;
    },
  });
  for (let i = 0; i < LOGIN_CACHE_MAX_ENTRIES; i++) await verify(target(String(i)));
  for (let i = 0; i < LOGIN_CACHE_MAX_ENTRIES; i++) await verify(target(String(i)));
  assert.equal(checked.length, LOGIN_CACHE_MAX_ENTRIES);
  await verify(target(String(LOGIN_CACHE_MAX_ENTRIES)));
  await verify(target('1'));
  assert.equal(checked.length, LOGIN_CACHE_MAX_ENTRIES + 1);
  await verify(target('0'));
  await verify(target('1'));
  assert.deepEqual(checked.slice(-3), [String(LOGIN_CACHE_MAX_ENTRIES), '0', '1']);
  // Continued unique identities never leave earlier live entries retained indefinitely.
  for (let i = LOGIN_CACHE_MAX_ENTRIES + 1; i < LOGIN_CACHE_MAX_ENTRIES * 4; i++) await verify(target(String(i)));
  const before = checked.length;
  await verify(target(String(LOGIN_CACHE_MAX_ENTRIES)));
  assert.equal(checked.length, before + 1);
});

test('expiry prunes before insertion so expired entries cannot evict newer live successes', async () => {
  let time = 0;
  const checked: string[] = [];
  const verify = createSubscriptionLoginVerifier({
    now: () => time,
    check: async (input) => {
      checked.push(input.env.ID!);
    },
  });
  await verify(target('expired'));
  time = 30_000;
  for (let i = 0; i < LOGIN_CACHE_MAX_ENTRIES - 1; i++) await verify(target(String(i)));
  time = 60_000;
  await verify(target('new'));
  const before = checked.length;
  for (let i = 0; i < LOGIN_CACHE_MAX_ENTRIES - 1; i++) await verify(target(String(i)));
  assert.equal(checked.length, before);
  await verify(target('expired'));
  assert.equal(checked.length, before + 1);
});

test('TTL begins at successful completion rather than check start', async () => {
  let time = 0;
  let count = 0;
  const verify = createSubscriptionLoginVerifier({
    now: () => time,
    check: async () => {
      count++;
      time += 10_000;
    },
  });
  await verify(target());
  time = 69_999;
  await verify(target());
  assert.equal(count, 1);
  time = 70_000;
  await verify(target());
  assert.equal(count, 2);
});

test('authentication, billing, spawn failures and failed cleanup are never successful cache entries', async () => {
  for (const kind of ['auth', 'billing', 'spawn'] as const) {
    let count = 0;
    let problem: RunError | undefined = { kind, message: 'failed check' };
    const verify = createSubscriptionLoginVerifier({
      now: () => 0,
      check: async () => {
        count++;
        return problem;
      },
    });
    assert.equal((await verify(target()))?.kind, kind);
    assert.equal((await verify(target()))?.kind, kind);
    problem = undefined;
    await verify(target());
    await verify(target());
    assert.equal(count, 3);
  }
  let count = 0;
  const verify = createSubscriptionLoginVerifier({
    now: () => 0,
    check: async (_input, _signal, issues) => {
      if (++count === 1) issues.push({ resource: 'container', name: 'check', message: 'removal failed' });
    },
  });
  await verify(target());
  await verify(target());
  await verify(target());
  assert.equal(count, 2);
});

test('pre-aborted and cancelled successful checks cannot populate the cache', async () => {
  let count = 0;
  let finish!: () => void;
  const verify = createSubscriptionLoginVerifier({
    now: () => 0,
    check: async () => {
      count++;
      if (count === 1)
        await new Promise<void>((resolve) => {
          finish = resolve;
        });
    },
  });
  const before = new AbortController();
  before.abort();
  assert.equal(await verify(target(), before.signal), undefined);
  assert.equal(count, 0);
  const controller = new AbortController();
  const pending = verify(target(), controller.signal);
  controller.abort();
  finish();
  assert.equal(await pending, undefined);
  await verify(target());
  await verify(target());
  assert.equal(count, 2);
});
