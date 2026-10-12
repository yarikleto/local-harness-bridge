import assert from 'node:assert/strict';
import { test } from 'node:test';
import { mkdtempSync, writeFileSync, rmSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { dockerOutput } from '../src/sandbox/docker.ts';
import { ExecutionResources } from '../src/execution-resources.ts';
import type { CleanupIssue } from '../src/types.ts';
import type { ChildOptions } from '../src/process.ts';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}
const pause = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

test('abort during filesystem preparation prevents every subsequent acquisition', async () => {
  const operation = deferred<boolean>();
  const signal = new AbortController();
  const owner = new ExecutionResources([]);
  owner.listen([signal.signal]);
  const prepared = owner.prepare(() => operation.promise);
  signal.abort();
  operation.resolve(true);
  await assert.rejects(prepared, /stopped/);
  await assert.rejects(owner.scratch(), /stopped/);
  await assert.rejects(owner.createContainer('unused', [], {}), /stopped/);
  await owner.dispose();
});

test('abort during scratch acquisition still releases the acquired directory exactly once', async () => {
  const allocation = deferred<string>();
  const removed: string[] = [];
  const owner = new ExecutionResources([], {
    scratch: () => allocation.promise,
    removeScratch: async (path) => {
      removed.push(path);
    },
  });
  const pending = owner.scratch();
  owner.stop('aborted');
  allocation.resolve('/scratch');
  await assert.rejects(pending, /stopped/);
  const disposal = owner.dispose();
  assert.equal(owner.dispose(), disposal);
  await disposal;
  assert.deepEqual(removed, ['/scratch']);
});

test('deadline during create waits for settlement, removes once, and never launches', async () => {
  const created = deferred<string>();
  const calls: string[] = [];
  const owner = new ExecutionResources([], {
    track: (name) => calls.push(`track ${name}`),
    create: () => {
      calls.push('create');
      return created.promise;
    },
    remove: async (name) => {
      calls.push(`remove ${name}`);
      return { name, status: 'removed' };
    },
    start: () => {
      throw new Error('must not launch');
    },
  });
  owner.listen([], 10);
  const creation = owner.createContainer('container', [], {});
  await pause(20);
  owner.stop('aborted');
  assert.equal(owner.reason, 'timeout');
  const disposal = owner.dispose();
  await pause(5);
  assert.deepEqual(calls, ['track container', 'create']);
  created.resolve('container');
  await assert.rejects(creation, /stopped/);
  await disposal;
  assert.deepEqual(calls, ['track container', 'create', 'remove container']);
});

test('create failure still confirms removal and preserves failed-cleanup diagnostics', async () => {
  const issues: CleanupIssue[] = [];
  const owner = new ExecutionResources(issues, {
    track() {},
    create: async () => {
      throw new Error('allocation failed');
    },
    remove: async (name) => ({ name, status: 'failed', message: 'daemon down' }),
  });
  await assert.rejects(owner.createContainer('retained', [], {}), /allocation failed/);
  await owner.dispose();
  await owner.dispose();
  assert.deepEqual(issues, [{ resource: 'container', name: 'retained', message: 'daemon down' }]);
});

test('bounded filesystem acquisition releases late scratch and bounded scratch cleanup reports failure', async () => {
  const late = deferred<string>();
  const removed: string[] = [];
  const owner = new ExecutionResources([], {
    scratch: () => late.promise,
    preparationMs: 10,
    removeScratch: async (path) => {
      removed.push(path);
    },
  });
  await assert.rejects(owner.scratch(), /scratch acquisition exceeded 10/);
  await owner.dispose();
  late.resolve('/late');
  await pause(5);
  assert.deepEqual(removed, ['/late']);
  const issues: CleanupIssue[] = [];
  const other = new ExecutionResources(issues, {
    scratch: async () => '/slow-cleanup',
    removeScratch: () => new Promise(() => {}),
    scratchCleanupMs: 10,
  });
  await other.scratch();
  const started = performance.now();
  await other.dispose();
  assert.ok(performance.now() - started < 200);
  assert.match(issues[0]!.message, /scratch cleanup exceeded 10/);
});

test('bounded preparation failure settles and a synchronous phase past deadline cannot launch', async () => {
  const owner = new ExecutionResources([], { preparationMs: 10 });
  await assert.rejects(
    owner.prepare(() => new Promise(() => {})),
    /preparation exceeded 10/,
  );
  await owner.dispose();
  const expired = new ExecutionResources([]);
  expired.listen([], 1, performance.now() - 10);
  assert.throws(() => expired.assertActive(), /stopped/);
  assert.equal(expired.reason, 'timeout');
  await expired.dispose();
});

test('completed leader stays successful while drain waits; duplicate stop and dispose release listeners', async () => {
  const drained = deferred<{ exitCode: number; signal: null; stderr: string }>();
  let options!: ChildOptions;
  let killed = 0;
  let added = 0;
  let removed = 0;
  const signal = new AbortController().signal;
  const add = signal.addEventListener.bind(signal);
  const remove = signal.removeEventListener.bind(signal);
  signal.addEventListener = (...args: Parameters<AbortSignal['addEventListener']>) => {
    added++;
    add(...args);
  };
  signal.removeEventListener = (...args: Parameters<AbortSignal['removeEventListener']>) => {
    removed++;
    remove(...args);
  };
  const owner = new ExecutionResources([], {
    start: (opts) => {
      options = opts;
      return {
        exited: drained.promise,
        kill() {
          killed++;
        },
      };
    },
  });
  owner.listen([signal], 10);
  owner.start({ bin: 'fake', args: [], env: {}, stdin: '', onLine() {} });
  options.onExit!();
  await pause(20);
  owner.stop('timeout');
  owner.stop('aborted');
  assert.equal(owner.reason, undefined);
  const disposal = owner.dispose();
  assert.equal(owner.dispose(), disposal);
  drained.resolve({ exitCode: 0, signal: null, stderr: '' });
  await disposal;
  assert.equal(killed, 0);
  assert.equal(added, 1);
  assert.equal(removed, 1);
});

test('repeated cancellation signals the active process once and disposal awaits it', async () => {
  const exited = deferred<{ exitCode: null; signal: string; stderr: string }>();
  let requests = 0;
  const owner = new ExecutionResources([], {
    start: () => ({
      exited: exited.promise,
      kill() {
        requests++;
      },
    }),
  });
  owner.start({ bin: 'fake', args: [], env: {}, stdin: '', onLine() {} });
  owner.stop('aborted');
  owner.stop('timeout');
  assert.equal(requests, 1);
  const disposal = owner.dispose();
  exited.resolve({ exitCode: null, signal: 'SIGTERM', stderr: '' });
  await disposal;
  assert.equal(owner.reason, 'aborted');
  assert.equal(requests, 1);
});

test('container cleanup exceptions and scratch failures do not reject disposal', async () => {
  const issues: CleanupIssue[] = [];
  const owner = new ExecutionResources(issues, {
    scratch: async () => '/scratch',
    removeScratch: async () => {
      throw new Error('disk denied');
    },
    track() {},
    create: async () => 'container',
    remove: async () => {
      throw new Error('socket denied');
    },
  });
  await owner.scratch();
  await owner.createContainer('container', [], {});
  await owner.dispose();
  assert.deepEqual(
    issues.map((issue) => issue.resource),
    ['container', 'scratch'],
  );
  assert.match(issues[0]!.message, /socket denied/);
  assert.match(issues[1]!.message, /disk denied/);
});

test('Docker creation phase timeout kills a CLI that ignores SIGTERM within its one budget', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'llmb-phase-timeout-'));
  writeFileSync(
    join(dir, 'docker'),
    `#!${process.execPath}\nprocess.on('SIGTERM', () => {}); setInterval(() => {}, 1000);`,
    { mode: 0o755 },
  );
  try {
    const started = performance.now();
    await assert.rejects(
      dockerOutput(['create'], { env: { ...process.env, PATH: `${dir}:${process.env.PATH}` }, timeoutMs: 100 }),
      /docker create failed/,
    );
    assert.ok(performance.now() - started < 2000, 'phase timeout must not await a SIGTERM-resistant CLI indefinitely');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('Docker create settlement is bounded when an exited CLI leaves inherited pipes open', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'llmb-phase-drain-'));
  writeFileSync(
    join(dir, 'docker'),
    `#!${process.execPath}\nconst {spawn} = require('node:child_process'); const child = spawn(process.execPath, ['-e', 'setTimeout(() => {}, 10000)'], {stdio: ['ignore', 1, 2], detached: true}); require('node:fs').writeFileSync(process.env.FAKE_PID, String(child.pid)); child.unref(); require('node:fs').writeSync(1, 'created\\n'); process.exit(0);`,
    { mode: 0o755 },
  );
  try {
    const started = performance.now();
    assert.equal(
      (
        await dockerOutput(['create'], {
          env: { ...process.env, PATH: `${dir}:${process.env.PATH}`, FAKE_PID: join(dir, 'pid') },
          timeoutMs: 4000,
        })
      ).trim(),
      'created',
    );
    assert.ok(
      performance.now() - started < 3500,
      'settlement must stop waiting for inherited pipes at the drain limit',
    );
  } finally {
    try {
      process.kill(Number(readFileSync(join(dir, 'pid'), 'utf8')), 'SIGKILL');
    } catch {}
    rmSync(dir, { recursive: true, force: true });
  }
});
