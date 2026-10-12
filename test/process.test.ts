import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { startChild, type ChildOptions, type ProcessInspection } from '../src/process.ts';
import { reap, waitForDeath } from './helpers/fake.ts';

function startShell(script: string, extra: Partial<ChildOptions> = {}, inspection?: ProcessInspection) {
  const lines: string[] = [];
  const child = startChild(
    {
      bin: '/bin/sh',
      args: ['-c', script],
      stdin: '',
      env: { PATH: process.env.PATH ?? '/usr/bin:/bin' },
      onLine: (line) => lines.push(line),
      ...extra,
    },
    inspection,
  );
  return { child, lines };
}

describe('startChild', () => {
  it('delivers stdout lines in order, skips blank ones and keeps an unterminated last line', async () => {
    const { child, lines } = startShell(`printf 'one\\n\\n  \\ntwo\\r\\nthree'`);
    const exit = await child.exited;
    assert.deepEqual(lines, ['one', 'two', 'three']);
    assert.equal(exit.exitCode, 0);
    assert.equal(exit.signal, null);
    assert.equal(exit.spawnError, undefined);
  });

  it('writes the prompt to stdin and closes it', async () => {
    const { child, lines } = startShell('cat', { stdin: 'from stdin\nsecond' });
    await child.exited;
    assert.deepEqual(lines, ['from stdin', 'second']);
  });

  it('reports the exit code and keeps the tail of a large stderr', async () => {
    const { child } = startShell(`head -c 300000 /dev/zero | tr '\\0' x >&2; printf END >&2; exit 5`);
    const exit = await child.exited;
    assert.equal(exit.exitCode, 5);
    assert.equal(exit.stderr.length, 64 * 1024);
    assert.ok(exit.stderr.endsWith('xEND'));
  });

  it('reports a missing binary as spawnError', async () => {
    const child = startChild({ bin: '/nonexistent/llmb-bin', args: [], stdin: 'x', env: {}, onLine: () => {} });
    const exit = await child.exited;
    assert.equal((exit.spawnError as NodeJS.ErrnoException | undefined)?.code, 'ENOENT');
    assert.equal(exit.exitCode, null);
    child.kill();
  });

  it('turns a synchronous spawn() throw into spawnError instead of throwing or rejecting', async () => {
    for (const opts of [
      { bin: '', args: [] },
      { bin: '/bin/sh', args: ['-c', 'echo a\0b'] },
    ]) {
      const child = startChild({ ...opts, stdin: '', env: {}, onLine: () => {} });
      const exit = await child.exited;
      assert.ok(exit.spawnError instanceof Error);
      child.kill();
    }
  });

  it('kill() takes down the leader and its grandchildren', async () => {
    const { child, lines } = startShell('sleep 1000 & echo $!; wait');
    while (lines.length === 0) await new Promise((resolve) => setTimeout(resolve, 10));
    const grandchild = Number(lines[0]);
    try {
      child.kill();
      const exit = await child.exited;
      assert.equal(exit.signal, 'SIGTERM');
      assert.ok(await waitForDeath(grandchild), 'grandchild survived kill()');
    } finally {
      reap(grandchild);
    }
  });

  it('kill() after exit is a harmless no-op', async () => {
    const { child } = startShell('exit 0');
    await child.exited;
    child.kill();
    child.kill();
  });

  it('reaps what the leader left running in its group when it exits on its own', async () => {
    const { child, lines } = startShell('sleep 1000 >/dev/null 2>&1 & echo $!');
    const exit = await child.exited;
    const leftover = Number(lines[0]);
    try {
      assert.equal(exit.exitCode, 0);
      assert.ok(await waitForDeath(leftover), 'leftover group member survived the leader');
    } finally {
      reap(leftover);
    }
  });

  it('stops waiting for pipes held by a process that left the group once the drain grace runs out', async () => {
    const script = `const c = require('node:child_process').spawn('sleep', ['1000'], { detached: true, stdio: ['ignore', 'inherit', 'inherit'] }); console.log(c.pid); c.unref();`;
    const lines: string[] = [];
    const child = startChild({
      bin: process.execPath,
      args: ['-e', script],
      stdin: '',
      env: { PATH: process.env.PATH ?? '/usr/bin:/bin' },
      onLine: (line) => lines.push(line),
      drainGraceMs: 200,
    });
    const startedAt = Date.now();
    const exit = await child.exited;
    const escaped = Number(lines[0]);
    try {
      assert.equal(exit.exitCode, 0);
      assert.ok(Number.isInteger(escaped) && escaped > 0, `no pid in ${JSON.stringify(lines)}`);
      assert.ok(Date.now() - startedAt < 3000, 'kept waiting on a pipe held outside the group');
    } finally {
      reap(escaped);
    }
  });
});

async function waitUntil(predicate: () => boolean): Promise<void> {
  const deadline = Date.now() + 6000;
  while (!predicate()) {
    assert.ok(Date.now() < deadline, 'process inspection did not reach the expected state');
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}

describe('process inspection degradation', () => {
  it('contains synchronous poll spawn failures, deduplicates warnings, and still terminates the group', async () => {
    let polls = 0;
    const denied = Object.assign(new Error('spawn ps EPERM'), { code: 'EPERM' });
    const inspection: ProcessInspection = {
      async() {
        polls++;
        throw denied;
      },
      sync() {
        throw denied;
      },
    };
    const { child, lines } = startShell('sleep 1000 & echo $!; wait', {}, inspection);
    let grandchild: number | undefined;
    try {
      await waitUntil(() => lines.length > 0);
      grandchild = Number(lines[0]);
      await waitUntil(() => polls >= 2);
      child.kill();
      const exit = await child.exited;
      assert.equal(exit.signal, 'SIGTERM');
      assert.equal(exit.stderr.match(/Descendant tracking degraded/g)?.length, 1);
      assert.match(exit.stderr, /spawn ps EPERM/);
      assert.ok(await waitForDeath(grandchild), 'process-group termination failed without inspection');
    } finally {
      child.kill();
      if (grandchild !== undefined) reap(grandchild);
    }
  });

  it('recovers after callback errors and resets the single-flight guard after both failure paths', async () => {
    let polls = 0;
    let callback: ((error: Error | null, listing: string) => void) | undefined;
    const denied = new Error('inspection denied');
    let available = false;
    let listing = '';
    const inspection: ProcessInspection = {
      async(done) {
        polls++;
        if (polls === 1) throw denied;
        callback = done;
      },
      sync() {
        if (!available) throw denied;
        return listing;
      },
    };
    const lines: string[] = [];
    const child = startChild(
      {
        bin: process.execPath,
        args: [
          '-e',
          `const c = require('node:child_process').spawn('sleep', ['1000'], { detached: true, stdio: 'ignore' }); console.log(process.pid + ' ' + c.pid); setInterval(() => {}, 1000);`,
        ],
        stdin: '',
        env: { PATH: process.env.PATH ?? '/usr/bin:/bin' },
        onLine: (line) => lines.push(line),
      },
      inspection,
    );
    let escaped: number | undefined;
    try {
      await waitUntil(() => lines.length > 0);
      const [leader, descendant] = lines[0]!.split(' ').map(Number);
      escaped = descendant!;
      listing = `${leader} 1 leader-start\n${descendant} ${leader} descendant-start`;
      await waitUntil(() => polls === 2);
      await new Promise((resolve) => setTimeout(resolve, 1200));
      assert.equal(polls, 2, 'overlapping inspection was launched');
      callback!(denied, '');
      await waitUntil(() => polls === 3);
      available = true;
      callback!(null, listing);
      await waitUntil(() => polls === 4);
      callback!(null, listing);
      child.kill();
      const exit = await child.exited;
      assert.equal(exit.signal, 'SIGTERM');
      assert.equal(exit.stderr.match(/Descendant tracking degraded/g)?.length, 1);
      assert.equal(exit.stderr.match(/Descendant tracking recovered/g)?.length, 1);
      assert.ok(await waitForDeath(escaped), 'escaped descendant survived after inspection recovered');
    } finally {
      callback?.(null, listing);
      child.kill();
      if (escaped !== undefined) reap(escaped);
    }
  });

  it('retains normal exit and output when the synchronous exit snapshot is denied', async () => {
    const inspection: ProcessInspection = {
      async(done) {
        done(null, '');
      },
      sync() {
        throw new Error('snapshot denied');
      },
    };
    const { child, lines } = startShell("printf 'finished\\n'; exit 7", {}, inspection);
    const exit = await child.exited;
    assert.equal(exit.exitCode, 7);
    assert.deepEqual(lines, ['finished']);
    assert.match(exit.stderr, /Descendant tracking degraded: snapshot denied/);
  });
});
