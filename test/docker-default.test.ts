import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';
import { getProvider } from '../src/providers.ts';
import { CLI_PATH } from './helpers/fake.ts';

const execute = promisify(execFile);
const runnerUrl = new URL('../src/runner.ts', import.meta.url).href;
const poolUrl = new URL('../src/pool.ts', import.meta.url).href;
const flags = ['claude', 'codex']
  .flatMap((harness) => getProvider(harness as 'claude' | 'codex').helpChecks.flatMap((check) => check.flags))
  .join(' ');
const stream = `console.log(JSON.stringify({type:'thread.started',thread_id:'fake-session'})); console.log(JSON.stringify({type:'item.completed',item:{type:'agent_message',text:'container answer'}})); console.log(JSON.stringify({type:'turn.completed',usage:{input_tokens:0,output_tokens:0}}));`;
const docker = `#!${process.execPath}
const fs=require('node:fs');
const args=process.argv.slice(2);
fs.appendFileSync(process.env.FAKE_STATE,JSON.stringify(args)+'\\n');
if(args[0]==='create' && process.env.FAKE_MISSING_IMAGE==='1') { console.error('No such image: llmb-agent'); process.exit(1); }
if(args[0]==='create') fs.writeFileSync(process.env.FAKE_STATE+'-'+args[args.indexOf('--name')+1],JSON.stringify(args));
if(args[0]==='image') console.log('fake-image-id');
else if(args[0]==='run') { if(args.includes('--version')) console.log('fake 1.0'); else if(args.includes('--help')) console.log(${JSON.stringify(flags)}); }
else if(args[0]==='create') console.log(args[args.indexOf('--name')+1]);
else if(args[0]==='start') {
 const command=JSON.parse(fs.readFileSync(process.env.FAKE_STATE+'-'+args.at(-1),'utf8'));
 if(command.includes('--version')) console.log('fake 1.0');
 else if(command.includes('--help')) console.log(${JSON.stringify(flags)});
 else if(command.includes('status')) {
  if(command.includes('claude')) console.log(JSON.stringify({loggedIn:true,authMethod:'claude.ai'}));
  else console.log('Logged in using ChatGPT');
 } else { ${stream} }
} else if(args[0]==='rm') console.log(args.at(-1));
`;

async function fixture(body: (dir: string, env: NodeJS.ProcessEnv) => Promise<void>, withDocker = true) {
  const dir = mkdtempSync(join(tmpdir(), 'hbridge-default-'));
  writeFileSync(join(dir, 'state.json'), '');
  if (withDocker) writeFileSync(join(dir, 'docker'), docker, { mode: 0o755 });
  writeFileSync(
    join(dir, 'host'),
    `#!${process.execPath}\nrequire('node:fs').writeFileSync(process.env.FAKE_HOST_MARK,'called'); ${stream}`,
    { mode: 0o755 },
  );
  try {
    await body(dir, {
      ...process.env,
      PATH: dir,
      XDG_CONFIG_HOME: dir,
      LLMB_CONFIG: undefined,
      LLMB_CLAUDE_BIN: join(dir, 'host'),
      LLMB_CODEX_BIN: join(dir, 'host'),
      FAKE_HOST_MARK: join(dir, 'host-called'),
      FAKE_STATE: join(dir, 'state.json'),
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function calls(dir: string): string[][] {
  return readFileSync(join(dir, 'state.json'), 'utf8')
    .trim()
    .split('\n')
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

async function library(env: NodeJS.ProcessEnv, expression: string) {
  const code = `import {run,runToCompletion} from ${JSON.stringify(runnerUrl)}; import {createPool} from ${JSON.stringify(poolUrl)}; const spec={harness:'codex',prompt:'hello',bin:process.env.LLMB_CODEX_BIN}; const result=await (${expression}); console.log(JSON.stringify(result));`;
  const output = await execute(process.execPath, ['--input-type=module', '-e', code], { env });
  return JSON.parse(output.stdout);
}

for (const [name, expression] of [
  ['run', 'run(spec).result'],
  ['runToCompletion', 'runToCompletion(spec)'],
  ['pool.run', 'createPool({concurrency:1}).run(spec).result'],
]) {
  test(`${name} defaults to Docker for both subscription login and execution`, async () => {
    await fixture(async (dir, env) => {
      const result = await library(env, expression!);
      assert.equal(result.ok, true);
      assert.equal(result.text, 'container answer');
      assert.equal(existsSync(join(dir, 'host-called')), false);
      const creates = calls(dir).filter((args) => args[0] === 'create');
      assert.equal(creates.length, 2);
      assert.ok(creates[0]!.includes('login') && creates[0]!.includes('status'));
      assert.ok(creates[1]!.includes('exec'));
    });
  });
}

test('missing Docker fails without falling back to the host harness', async () => {
  await fixture(async (dir, env) => {
    const result = await library(env, 'runToCompletion(spec)');
    assert.equal(result.ok, false);
    assert.equal(result.error.kind, 'spawn');
    assert.match(result.error.message, /docker/i);
    assert.equal(existsSync(join(dir, 'host-called')), false);
  }, false);
});

for (const requireSubscription of [true, false]) {
  test(`missing image fails without host fallback (subscription check ${requireSubscription})`, async () => {
    await fixture(async (dir, env) => {
      const result = await library(
        { ...env, FAKE_MISSING_IMAGE: '1' },
        `runToCompletion({...spec,requireSubscription:${requireSubscription}})`,
      );
      assert.equal(result.ok, false);
      assert.equal(result.error.kind, 'spawn');
      assert.match(result.error.message, /No such image/);
      assert.equal(existsSync(join(dir, 'host-called')), false);
      assert.equal(calls(dir).filter((args) => args[0] === 'create').length, 1);
      assert.equal(
        calls(dir).some((args) => args[0] === 'start'),
        false,
      );
    });
  });
}

test('sandbox:false explicitly runs the host harness', async () => {
  await fixture(async (dir, env) => {
    const result = await library(env, 'runToCompletion({...spec,sandbox:false,requireSubscription:false})');
    assert.equal(result.ok, true);
    assert.equal(existsSync(join(dir, 'host-called')), true);
    assert.deepEqual(calls(dir), []);
  });
});

test('custom Docker options reach both subscription preflight and the agent', async () => {
  await fixture(async (dir, env) => {
    const result = await library(
      env,
      "runToCompletion({...spec,sandbox:{kind:'docker',image:'custom:1',home:'reviewer',network:'none',cpus:2,memory:'1g'}})",
    );
    assert.equal(result.ok, true);
    for (const args of calls(dir).filter((args) => args[0] === 'create')) {
      assert.ok(args.includes('custom:1'));
      assert.ok(args.includes('type=volume,source=llmb-home-reviewer,target=/home/node'));
      assert.equal(args[args.indexOf('--network') + 1], 'none');
      if (args.includes('exec')) {
        assert.equal(args[args.indexOf('--cpus') + 1], '2');
        assert.equal(args[args.indexOf('--memory') + 1], '1g');
      }
    }
  });
});

test('CLI run defaults to Docker and doctor inspects the image', async () => {
  await fixture(async (dir, env) => {
    const run = await execute(process.execPath, [CLI_PATH, 'run', '-a', 'codex', '-f', 'text', 'hello'], {
      env,
      cwd: dir,
    });
    assert.match(run.stdout, /container answer/);
    const report = await execute(process.execPath, [CLI_PATH, 'doctor', '--json'], { env, cwd: dir });
    assert.ok(JSON.parse(report.stdout).every((item: { installed: boolean }) => item.installed));
    assert.ok(calls(dir).some((args) => args.includes('--version')));
    assert.equal(existsSync(join(dir, 'host-called')), false);
  });
});

test('library doctor defaults to Docker without probing host CLIs', async () => {
  await fixture(async (dir, env) => {
    const doctorUrl = new URL('../src/doctor.ts', import.meta.url).href;
    const code = `import {doctor} from ${JSON.stringify(doctorUrl)}; console.log(JSON.stringify(await doctor()));`;
    const output = await execute(process.execPath, ['--input-type=module', '-e', code], { env });
    const reports = JSON.parse(output.stdout);
    assert.equal(reports.length, 2);
    assert.ok(
      reports.every((item: { installed: boolean; bin: string }) => item.installed && item.bin.startsWith('docker:')),
    );
    assert.equal(existsSync(join(dir, 'host-called')), false);
    assert.ok(calls(dir).some((args) => args.includes('--version')));
  });
});

for (const option of [
  ['--home', 'reviewer'],
  ['--image', 'custom:1'],
]) {
  test(`CLI ${option[0]} selects Docker even when the profile is local`, async () => {
    await fixture(async (dir, env) => {
      const config = join(dir, 'config.json');
      writeFileSync(
        config,
        JSON.stringify({ profiles: { local: { harness: 'codex', sandbox: false, requireSubscription: false } } }),
      );
      await execute(
        process.execPath,
        [CLI_PATH, 'run', '--config', config, '-P', 'local', ...option, '-f', 'text', 'hello'],
        { env, cwd: dir },
      );
      const creates = calls(dir).filter((args) => args[0] === 'create');
      assert.equal(creates.length, 1);
      assert.ok(
        creates[0]!.includes(
          option[0] === '--image' ? 'custom:1' : 'type=volume,source=llmb-home-reviewer,target=/home/node',
        ),
      );
      assert.equal(existsSync(join(dir, 'host-called')), false);
    });
  });
}

test('CLI Docker selection overrides a local profile and --local overrides a Docker profile', async () => {
  await fixture(async (dir, env) => {
    const config = join(dir, 'config.json');
    writeFileSync(
      config,
      JSON.stringify({
        profiles: {
          local: { harness: 'codex', sandbox: false, requireSubscription: false },
          container: {
            harness: 'codex',
            sandbox: { kind: 'docker', home: 'profile-home', image: 'profile:1' },
            requireSubscription: false,
          },
        },
      }),
    );
    await execute(
      process.execPath,
      [CLI_PATH, 'run', '--config', config, '-P', 'local', '--docker', '-f', 'text', 'hello'],
      { env, cwd: dir },
    );
    assert.equal(calls(dir).filter((args) => args[0] === 'create').length, 1);
    assert.equal(existsSync(join(dir, 'host-called')), false);
    await execute(
      process.execPath,
      [CLI_PATH, 'run', '--config', config, '-P', 'container', '--local', '-f', 'text', 'hello'],
      { env, cwd: dir },
    );
    assert.equal(calls(dir).filter((args) => args[0] === 'create').length, 1);
    assert.equal(existsSync(join(dir, 'host-called')), true);
  });
});

for (const command of ['run', 'doctor']) {
  for (const option of [['--docker'], ['--home', 'reviewer'], ['--image', 'custom:1']]) {
    test(`${command} rejects --local combined with ${option[0]}`, async () => {
      await fixture(async (dir, env) => {
        await assert.rejects(
          execute(
            process.execPath,
            [CLI_PATH, command, '--local', ...option, ...(command === 'run' ? ['-a', 'codex', 'hello'] : [])],
            { env, cwd: dir },
          ),
          (error: Error & { code?: number; stderr?: string }) => error.code === 2 && /local/i.test(error.stderr ?? ''),
        );
        assert.deepEqual(calls(dir), []);
        assert.equal(existsSync(join(dir, 'host-called')), false);
      });
    });
  }
}

test('Docker build never probes provider binaries on the host', async () => {
  await fixture(async (dir, env) => {
    await execute(process.execPath, [CLI_PATH, 'docker', 'build', '--image', 'custom:1'], { env, cwd: dir });
    assert.equal(existsSync(join(dir, 'host-called')), false);
    const build = calls(dir).find((args) => args[0] === 'build');
    assert.deepEqual(build?.slice(0, 3), ['build', '-t', 'custom:1']);
  });
});
