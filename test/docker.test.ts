import { execFileSync } from 'node:child_process';
import { prepareDockerLaunchInput } from '../src/sandbox/git-protection.ts';
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, test } from 'node:test';
import { API_KEY_VARS } from '../src/env.ts';
import {
  planDockerCommand,
  planDockerLaunch as purePlanDockerLaunch,
  volumeName,
  type DockerLaunchInput,
} from '../src/sandbox/docker.ts';

const planDockerLaunch = (value: DockerLaunchInput) => purePlanDockerLaunch(prepareDockerLaunchInput(value));
let base: string;

before(() => {
  base = realpathSync(mkdtempSync(join(tmpdir(), 'llmb-docker-test-')));
  for (const dir of ['work', 'extra', 'tmp']) mkdirSync(join(base, dir));
});

after(() => rmSync(base, { recursive: true, force: true }));

function input(overrides: Partial<DockerLaunchInput> = {}): DockerLaunchInput {
  return {
    harness: 'claude',
    harnessArgs: ['-p', '--output-format', 'stream-json'],
    permission: 'edit',
    cwd: join(base, 'work'),
    addDirs: [],
    tmpDir: join(base, 'tmp'),
    forwardEnv: [],
    stripApiKeys: false,
    sandbox: { kind: 'docker' },
    ...overrides,
  };
}

function mountsOf(args: string[]): string[] {
  return args.flatMap((arg, i) => (args[i - 1] === '--mount' ? [arg] : []));
}

const bind = (path: string, readonly = false) =>
  `type=bind,source=${path},target=${path}${readonly ? ',readonly' : ''}`;

test('creates the container first and starts it attached, so it exists before anything can stop it', () => {
  const plan = planDockerLaunch(input());
  assert.deepEqual(plan.createArgs.slice(0, 3), ['create', '--rm', '-i']);
  assert.deepEqual(plan.startArgs, ['start', '-ai', plan.containerName]);
  assert.match(plan.containerName, /^llmb-claude-[0-9a-f]{8}$/);
  for (const flag of ['-t', '-it', '--tty']) assert.equal(plan.createArgs.includes(flag), false, flag);
  for (const flag of ['--init', '--pull=never', 'llmb=1', `llmb.pid=${process.pid}`])
    assert.ok(plan.createArgs.includes(flag), flag);
  const imageAt = plan.createArgs.indexOf('llmb-agent');
  assert.deepEqual(plan.createArgs.slice(imageAt), ['llmb-agent', 'claude', '-p', '--output-format', 'stream-json']);
});

test('mounts host paths at identical container paths and works in cwd', () => {
  const plan = planDockerLaunch(input({ addDirs: [join(base, 'extra')] }));
  const mounts = mountsOf(plan.createArgs);
  for (const dir of ['work', 'extra', 'tmp']) assert.ok(mounts.includes(bind(join(base, dir))), dir);
  assert.ok(mounts.includes('type=volume,source=llmb-home-default,target=/home/node'));
  assert.equal(plan.createArgs[plan.createArgs.indexOf('-w') + 1], join(base, 'work'));
});

test('read-only permission mounts the workspace read-only but keeps the scratch dir writable', () => {
  const mounts = mountsOf(
    planDockerLaunch(input({ permission: 'read-only', addDirs: [join(base, 'extra')] })).createArgs,
  );
  assert.ok(mounts.includes(bind(join(base, 'work'), true)));
  assert.ok(mounts.includes(bind(join(base, 'extra'), true)));
  assert.ok(mounts.includes(bind(join(base, 'tmp'))));
});

test('without a cwd the agent works in the empty per-run scratch dir', () => {
  const plan = planDockerLaunch(input({ cwd: undefined }));
  assert.equal(plan.createArgs[plan.createArgs.indexOf('-w') + 1], join(base, 'tmp'));
});

test('a directory nested in an equally-writable mount is not mounted twice', () => {
  const mounts = mountsOf(
    planDockerLaunch(input({ addDirs: [join(base, 'work', 'sub'), join(base, 'work')] })).createArgs,
  );
  assert.equal(mounts.filter((m) => m.includes(`source=${join(base, 'work')}`)).length, 1);
});

test('paths with colons and commas survive the mount syntax', () => {
  const odd = join(base, 'co:lon,comma');
  const mounts = mountsOf(planDockerLaunch(input({ cwd: odd })).createArgs);
  assert.ok(mounts.includes(`type=bind,"source=${odd}","target=${odd}"`), mounts.join('\n'));
});

test('forwards env vars by name only, so values never appear in argv', () => {
  const plan = planDockerLaunch(input({ forwardEnv: ['CLAUDE_CODE_OAUTH_TOKEN'] }));
  const at = plan.createArgs.indexOf('CLAUDE_CODE_OAUTH_TOKEN');
  assert.equal(plan.createArgs[at - 1], '-e');
  assert.equal(
    plan.createArgs.some((arg) => arg.startsWith('CLAUDE_CODE_OAUTH_TOKEN=')),
    false,
  );
});

test('unsets provider keys inside the container when billing must stay on the subscription', () => {
  const stripped = planDockerLaunch(input({ stripApiKeys: true })).createArgs;
  const command = stripped.slice(stripped.indexOf('llmb-agent') + 1);
  assert.equal(command[0], 'env');
  for (const name of ['ANTHROPIC_API_KEY', 'CODEX_API_KEY', 'OPENAI_API_KEY']) assert.ok(command.includes(name), name);
  assert.equal(command[command.indexOf('claude') - 1], API_KEY_VARS.at(-1));
  const kept = planDockerLaunch(input({ stripApiKeys: false })).createArgs;
  assert.equal(kept[kept.indexOf('llmb-agent') + 1], 'claude');
});

test('passes image, home, network and resource options through', () => {
  const plan = planDockerLaunch(
    input({
      sandbox: {
        kind: 'docker',
        image: 'my/img:1',
        home: 'reviewer',
        network: 'none',
        cpus: 2,
        memory: '4g',
        dockerArgs: ['--shm-size=1g'],
      },
    }),
  );
  const args = plan.createArgs;
  assert.ok(mountsOf(args).includes('type=volume,source=llmb-home-reviewer,target=/home/node'));
  assert.equal(args[args.indexOf('--network') + 1], 'none');
  assert.equal(args[args.indexOf('--cpus') + 1], '2');
  assert.equal(args[args.indexOf('--memory') + 1], '4g');
  assert.equal(args[args.indexOf('my/img:1') - 1], '--shm-size=1g');
});

test('a one-off command uses the same home and image, created then started attached', () => {
  const plan = planDockerCommand({
    harness: 'codex',
    harnessArgs: ['login', 'status'],
    sandbox: { kind: 'docker', home: 'x' },
    forwardEnv: [],
    stripApiKeys: true,
  });
  assert.deepEqual(plan.startArgs, ['start', '-a', plan.containerName]);
  assert.ok(mountsOf(plan.createArgs).includes('type=volume,source=llmb-home-x,target=/home/node'));
  assert.deepEqual(plan.createArgs.slice(-3), ['codex', 'login', 'status']);
  assert.ok(plan.createArgs.includes('--init'));
});

test('rejects home names docker would not accept as volume names', () => {
  assert.throws(() => volumeName('../etc'), /invalid docker home name/);
  assert.equal(volumeName('card_42.v1'), 'llmb-home-card_42.v1');
});

test('creates an ordinary and linked repository fixture', () => {
  const repo = join(base, 'repo');
  execFileSync('git', ['init', repo]);
  execFileSync('git', [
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
  execFileSync('git', ['-C', repo, 'worktree', 'add', join(base, 'wt1'), '-b', 'fixture']);
});

test('read-only mounts the main repo .git of a linked worktree read-only', () => {
  const mounts = mountsOf(planDockerLaunch(input({ cwd: join(base, 'wt1'), permission: 'read-only' })).createArgs);
  assert.ok(mounts.includes(bind(join(base, 'repo', '.git'), true)));
});

test('plans read-only hooks and config mounts within a writable git dir', () => {
  const linked = mountsOf(planDockerLaunch(input({ cwd: join(base, 'wt1'), permission: 'edit' })).createArgs);
  const main = join(base, 'repo', '.git');
  assert.ok(linked.includes(bind(main)));
  assert.ok(linked.includes(bind(join(main, 'hooks'), true)));
  assert.ok(linked.includes(bind(join(main, 'config'), true)));
  assert.ok(existsSync(join(main, 'hooks')), 'the hooks dir must exist before it is mounted');

  const plainRepo = join(base, 'plain');
  execFileSync('git', ['init', plainRepo]);
  const plain = mountsOf(planDockerLaunch(input({ cwd: plainRepo, permission: 'full' })).createArgs);
  assert.ok(plain.includes(bind(join(plainRepo, '.git', 'hooks'), true)));
  assert.ok(plain.includes(bind(join(plainRepo, '.git', 'config'), true)));
});

test('rejects extra writable mounts that conflict with planned Git protection', () => {
  const repo = join(base, 'conflict-repo');
  execFileSync('git', ['init', repo]);
  for (const path of [
    join(repo, '.git', 'hooks'),
    join(repo, '.git', 'hooks', 'child'),
    join(repo, '.git', 'config'),
  ]) {
    assert.throws(
      () => planDockerLaunch(input({ cwd: repo, sandbox: { kind: 'docker', mounts: [path] } })),
      /conflicts with mandatory read-only mount/,
    );
  }
});

test('prepares effective relative and absolute hooks without mounting unrelated paths', () => {
  const repo = join(base, 'configured');
  execFileSync('git', ['init', repo]);
  for (const hooks of ['.githooks', join(repo, 'absolute-hooks'), join(base, 'unexposed-hooks')]) {
    execFileSync('git', ['-C', repo, 'config', 'core.hooksPath', hooks]);
    const prepared = prepareDockerLaunchInput(input({ cwd: repo }));
    const expected = hooks.startsWith('/') ? hooks : join(repo, hooks);
    assert.equal(prepared.gitMounts!.protective.includes(expected), expected.startsWith(repo));
    assert.equal(prepared.gitMounts!.metadata.includes(expected), false);
    if (!expected.startsWith(repo)) assert.equal(existsSync(expected), false);
  }
});

test('planner consumes prepared paths without creating directories', () => {
  const missing = join(base, 'pure-missing');
  purePlanDockerLaunch(input({ gitMounts: { metadata: [], protective: [missing] } }));
  assert.equal(existsSync(missing), false);
});

test('rejects config includes, symlink hooks, and unsafe Docker overrides', () => {
  const repo = join(base, 'unsupported');
  execFileSync('git', ['init', repo]);
  execFileSync('git', ['-C', repo, 'config', 'include.path', '../extra-config']);
  assert.throws(() => prepareDockerLaunchInput(input({ cwd: repo })), /unsupported Git config includes/);
  execFileSync('git', ['-C', repo, 'config', '--unset', 'include.path']);
  const target = join(base, 'symlink-target');
  mkdirSync(target);
  symlinkSync(target, join(repo, '.githooks'));
  execFileSync('git', ['-C', repo, 'config', 'core.hooksPath', '.githooks']);
  assert.throws(() => prepareDockerLaunchInput(input({ cwd: repo })), /unsupported Git protection symlink/);
  execFileSync('git', ['-C', repo, 'config', '--unset', 'core.hooksPath']);
  for (const arg of ['--mount=x', '-v/a:/b', '--privileged', '--cap-add=SYS_ADMIN']) {
    assert.throws(
      () => planDockerLaunch(input({ cwd: repo, sandbox: { kind: 'docker', dockerArgs: [arg] } })),
      /unsupported with Git protection/,
    );
  }
});

test('protects exposed external hooks and effective worktree-specific configuration', () => {
  const repo = join(base, 'worktree-config');
  const tree = join(base, 'worktree-config-linked');
  execFileSync('git', ['init', repo]);
  execFileSync('git', [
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
  execFileSync('git', ['-C', repo, 'worktree', 'add', tree, '-b', 'worktree-config']);
  execFileSync('git', ['-C', repo, 'config', 'extensions.worktreeConfig', 'true']);
  execFileSync('git', ['-C', tree, 'config', '--worktree', 'core.hooksPath', '.githooks']);
  const prepared = prepareDockerLaunchInput(input({ cwd: tree }));
  assert.ok(prepared.gitMounts!.protective.includes(join(tree, '.githooks')));
  assert.ok(prepared.gitMounts!.protective.includes(join(repo, '.git', 'config.worktree')));
  assert.ok(
    prepared.gitMounts!.protective.includes(join(repo, '.git', 'worktrees', 'worktree-config-linked', 'commondir')),
  );
  const external = join(base, 'exposed-hooks');
  mkdirSync(external);
  execFileSync('git', ['-C', tree, 'config', '--worktree', 'core.hooksPath', external]);
  const exposed = prepareDockerLaunchInput(input({ cwd: tree, sandbox: { kind: 'docker', mounts: [base] } }));
  assert.ok(exposed.gitMounts!.protective.includes(external));
  assert.equal(exposed.gitMounts!.metadata.includes(external), false);
});

test('rejects symlinks inside hook directories and bare repository layouts', () => {
  const repo = join(base, 'hook-links');
  execFileSync('git', ['init', repo]);
  symlinkSync(join(base, 'outside-hook'), join(repo, '.git', 'hooks', 'pre-commit'));
  assert.throws(() => prepareDockerLaunchInput(input({ cwd: repo })), /unsupported Git hooks symlink/);
  const bare = join(base, 'bare');
  execFileSync('git', ['init', '--bare', bare]);
  assert.throws(() => prepareDockerLaunchInput(input({ cwd: bare })), /cannot discover Git protection/);
});
