import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { collectOrphanContainers, planDockerLaunch, removeContainer, trackContainer } from '../src/sandbox/docker.ts';
import { prepareDockerLaunchInput } from '../src/sandbox/git-protection.ts';

const command = (bin: string, args: string[]) =>
  execFileSync(bin, args, { encoding: 'utf8', timeout: 60_000, stdio: ['ignore', 'pipe', 'pipe'] });
test('real Docker rejects Git hook/config writes and allows ordinary edits in ordinary and linked repos', () => {
  command('docker', [
    'build',
    '--pull=false',
    '--build-arg',
    `BASE_IMAGE=${process.env.LLMB_DOCKER_FIXTURE_BASE ?? 'llmb-agent:latest'}`,
    '-t',
    'llmb-git-fixture',
    'test/docker-fixture',
  ]);
  const base = realpathSync(mkdtempSync(join(tmpdir(), 'llmb-git-enforcement-')));
  try {
    for (const linked of [false, true])
      for (const mode of ['default', 'relative', 'absolute']) {
        const fixture = join(base, `${linked}-${mode}`);
        const repo = join(fixture, 'repo');
        command('git', ['init', repo]);
        command('git', [
          '-C',
          repo,
          '-c',
          'user.name=Fixture',
          '-c',
          'user.email=fixture@example.test',
          'commit',
          '--allow-empty',
          '-m',
          'fixture',
        ]);
        const cwd = linked ? join(fixture, 'linked') : repo;
        if (linked) command('git', ['-C', repo, 'worktree', 'add', cwd, '-b', 'linked']);
        if (mode !== 'default')
          command('git', [
            '-C',
            cwd,
            'config',
            'core.hooksPath',
            mode === 'relative' ? '.githooks' : join(cwd, 'absolute-hooks'),
          ]);
        const scratch = join(fixture, 'scratch');
        mkdirSync(scratch);
        const prepared = prepareDockerLaunchInput({
          harness: 'claude',
          harnessArgs: [],
          cwd,
          permission: 'edit',
          addDirs: [],
          tmpDir: scratch,
          forwardEnv: [],
          stripApiKeys: false,
          sandbox: { kind: 'docker', image: 'llmb-git-fixture', home: 'git-fixture', network: 'none' },
        });
        const quote = (value: string) => "'" + value.replaceAll("'", "'\\''") + "'";
        const checks = prepared.gitMounts!.protective.map((path) => {
          const target = path.includes('hooks') ? join(path, 'planted-hook') : path;
          return `if (printf planted >> ${quote(target)}) 2>/dev/null; then echo 'unexpected write'; exit 1; fi`;
        });
        prepared.harnessArgs = [
          '-c',
          [
            'set -eu',
            ...checks,
            `printf allowed > ${quote(join(cwd, 'ordinary.txt'))}`,
            'git status --porcelain >/dev/null',
            `printf verified > ${quote(join(cwd, 'verified.txt'))}`,
            '',
          ].join('\n'),
        ];
        const plan = planDockerLaunch(prepared);
        try {
          command('docker', plan.createArgs);
          command('docker', ['start', '-a', plan.containerName]);
          assert.equal(readFileSync(join(cwd, 'verified.txt'), 'utf8'), 'verified', `${linked}/${mode}`);
          assert.equal(readFileSync(join(cwd, 'ordinary.txt'), 'utf8'), 'allowed');
        } finally {
          try {
            command('docker', ['rm', '-f', plan.containerName]);
          } catch {}
        }
      }
  } finally {
    rmSync(base, { recursive: true, force: true });
    command('docker', ['volume', 'rm', 'llmb-home-git-fixture']);
  }
});

test('real Docker cleanup removes a running container, confirms absence, and garbage-collects an orphan', async () => {
  command('docker', [
    'build',
    '--pull=false',
    '--build-arg',
    `BASE_IMAGE=${process.env.LLMB_DOCKER_FIXTURE_BASE ?? 'llmb-agent:latest'}`,
    '-t',
    'llmb-git-fixture',
    'test/docker-fixture',
  ]);
  const suffix = `${process.pid}-${Date.now()}`;
  const running = `llmb-cleanup-running-${suffix}`;
  const orphan = `llmb-cleanup-orphan-${suffix}`;
  try {
    command('docker', [
      'create',
      '--pull=never',
      '--network=none',
      '--name',
      running,
      'llmb-git-fixture',
      'sh',
      '-c',
      'sleep 120',
    ]);
    command('docker', ['start', running]);
    trackContainer(running);
    assert.deepEqual(await removeContainer(running), { name: running, status: 'removed' });
    assert.deepEqual(await removeContainer(running), { name: running, status: 'already_absent' });
    command('docker', [
      'create',
      '--pull=never',
      '--network=none',
      '--name',
      orphan,
      '--label',
      'llmb=1',
      '--label',
      'llmb.pid=0',
      'llmb-git-fixture',
      'sh',
      '-c',
      'true',
    ]);
    const removed = await collectOrphanContainers();
    assert.ok(removed.includes(orphan));
    const names = command('docker', ['ps', '-a', '--format', '{{.Names}}']).trim().split('\n');
    assert.ok(!names.includes(running) && !names.includes(orphan));
  } finally {
    for (const name of [running, orphan]) await removeContainer(name);
  }
});
