#!/usr/bin/env node
import { execFile, spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { ConfigError, configPaths, loadConfig, loadSchema, resolveSpec } from './config.ts';
import { doctor, doctorDocker, type HarnessReport } from './doctor.ts';
import { writeOutput } from './output.ts';
import { run, type AgentRun } from './runner.ts';
import {
  collectOrphanContainers,
  CONTAINER_HOME,
  DEFAULT_HOME,
  DEFAULT_IMAGE,
  describeSandboxProblem,
  volumeName,
} from './sandbox/docker.ts';
import {
  HARNESSES,
  type AgentEvent,
  type DockerSandbox,
  type Effort,
  type Harness,
  type Permission,
  type RunResult,
  type RunSpec,
} from './types.ts';
import { createWorktree, listWorktrees, pruneWorktrees, removeWorktree, WorktreeError } from './worktree.ts';

const USAGE = `hbridge — run Claude Code / Codex through your own subscription

Usage:
  hbridge run [options] [prompt...] [-- harness-args...]
  hbridge doctor [--json] [--docker [--home <name>] [--image <name>]]
  hbridge profiles [--json] [--config <file>]
  hbridge docker build [--image <name>]
  hbridge docker login <claude|codex> [--home <name>] [--image <name>]
  hbridge docker gc
  hbridge worktree add <repo> [--branch <name>] [--base <ref>] [--name <label>]
  hbridge worktree ls <repo>
  hbridge worktree rm <repo> <path> [--delete-branch] [--force]
  hbridge worktree prune <repo>

The prompt is read from stdin when no prompt argument is given (or it is "-").
A prompt that starts with "-" has to come from stdin.

Run options:
  -a, --harness <claude|codex>   which CLI to drive (or set it in a profile)
  -P, --profile <name>           preset from the config file
  -m, --model <name>             model id or alias
  -e, --effort <level>           minimal | low | medium | high | xhigh | max
  -p, --permission <level>       read-only (default) | edit | full
  -C, --cwd <dir>                working directory for the agent
      --add-dir <dir>            extra accessible directory (repeatable)
  -s, --system <text>            appended to the harness system prompt
  -r, --resume <session-id>      continue an earlier session
      --schema <file|json>       JSON Schema for a structured final answer
      --ephemeral                do not persist the session
  -t, --timeout <duration>       e.g. 90s, 10m, 1h (bare number = seconds)
      --env <KEY=VALUE>          extra child env var (repeatable)
      --allow-api-keys           let the child see provider API keys (bills the API)
  -f, --format <jsonl|json|text> jsonl: one event per line (default)
                                 json:  the final result object only
                                 text:  the final answer only
      --raw                      include each harness line as "raw" in jsonl events
      --config <file>            extra config file layered on top of ~/.config/llm-bridge/config.json
      --docker                   run inside a container (see "hbridge docker build")
      --home <name>              docker home volume: logins, settings, sessions (default: default)
      --image <name>             docker image (default: llmb-agent)

Arguments after "--" go to the harness unchanged. They are trusted: harness flags can widen permissions, so never
forward untrusted input there. While a subscription is required, claude flags that load settings (--settings,
--setting-sources, --bare) are refused and codex's model_provider is pinned.

Exit codes: 0 ok, 1 agent/harness failure, 2 bad usage, 3 auth or billing, 4 rate limited, 124 timeout, 130 aborted.
`;

const EXIT = { ok: 0, failure: 1, usage: 2, auth: 3, rateLimit: 4, timeout: 124, aborted: 130 } as const;

async function main(argv: string[]): Promise<number> {
  const [command, ...rest] = argv;
  switch (command) {
    case 'run':
      return runCommand(rest);
    case 'doctor':
      return doctorCommand(rest);
    case 'profiles':
      return profilesCommand(rest);
    case 'docker':
      return dockerCommand(rest);
    case 'worktree':
      return worktreeCommand(rest);
    case undefined:
    case '-h':
    case '--help':
    case 'help':
      process.stdout.write(USAGE);
      return command === undefined ? EXIT.usage : EXIT.ok;
    default:
      process.stderr.write(`hbridge: unknown command "${command}"\n\n${USAGE}`);
      return EXIT.usage;
  }
}

async function runCommand(argv: string[]): Promise<number> {
  const separator = argv.indexOf('--');
  const ownArgs = separator === -1 ? argv : argv.slice(0, separator);
  const passthrough = separator === -1 ? undefined : argv.slice(separator + 1);

  const { values, positionals } = parseRunArgs(ownArgs);
  if (values.help) {
    process.stdout.write(USAGE);
    return EXIT.ok;
  }
  const format = values.format;
  if (format !== 'jsonl' && format !== 'json' && format !== 'text')
    throw new UsageError(`unknown --format "${format}"`);
  if (values.harness !== undefined && !HARNESSES.includes(values.harness as Harness)) {
    throw new UsageError(`unknown --harness "${values.harness}"; expected ${HARNESSES.join(', ')}`);
  }

  const promptArg = positionals.join(' ');
  const prompt = promptArg === '' || promptArg === '-' ? await readStdin() : promptArg;

  const { config } = await loadConfigFor(values.config);
  const wantsDocker = values.docker || values.home !== undefined || values.image !== undefined;
  const spec = await resolveSpec(config, values.profile, {
    prompt,
    harness: values.harness as Harness | undefined,
    model: values.model,
    effort: values.effort as Effort | undefined,
    permission: values.permission as Permission | undefined,
    cwd: values.cwd,
    addDirs: values['add-dir'],
    systemPrompt: values.system,
    resume: values.resume,
    schema: values.schema === undefined ? undefined : await loadSchema(values.schema),
    ephemeral: values.ephemeral,
    timeoutMs: values.timeout === undefined ? undefined : parseDuration(values.timeout),
    env: values.env === undefined ? undefined : parseEnvPairs(values.env),
    allowApiKeys: values['allow-api-keys'],
    extraArgs: passthrough,
  });
  if (wantsDocker) {
    const fromProfile: DockerSandbox = spec.sandbox ?? { kind: 'docker' };
    spec.sandbox = {
      ...fromProfile,
      ...(values.home !== undefined && { home: values.home }),
      ...(values.image !== undefined && { image: values.image }),
    };
  }

  return execute(spec, format, values.raw === true);
}

function parseRunArgs(args: string[]) {
  try {
    return parseArgs({ args, allowPositionals: true, options: RUN_OPTIONS });
  } catch (error) {
    // parseArgs suggests '--' for dash-leading positionals, but here '--' hands arguments to the harness.
    if ((error as { code?: string }).code === 'ERR_PARSE_ARGS_UNKNOWN_OPTION') {
      const token = /Unknown option '([^']+)'/.exec((error as Error).message)?.[1] ?? '';
      if (token.startsWith('--')) throw new UsageError(`unknown option ${token}; see hbridge run --help`);
      throw new UsageError(
        `unknown option ${token}. A prompt starting with "-" must be piped on stdin, e.g. echo "-x ..." | hbridge run -a claude`,
      );
    }
    throw error;
  }
}

const RUN_OPTIONS = {
  harness: { type: 'string', short: 'a' },
  profile: { type: 'string', short: 'P' },
  model: { type: 'string', short: 'm' },
  effort: { type: 'string', short: 'e' },
  permission: { type: 'string', short: 'p' },
  cwd: { type: 'string', short: 'C' },
  'add-dir': { type: 'string', multiple: true },
  system: { type: 'string', short: 's' },
  resume: { type: 'string', short: 'r' },
  schema: { type: 'string' },
  ephemeral: { type: 'boolean' },
  timeout: { type: 'string', short: 't' },
  env: { type: 'string', multiple: true },
  'allow-api-keys': { type: 'boolean' },
  format: { type: 'string', short: 'f', default: 'jsonl' },
  raw: { type: 'boolean' },
  config: { type: 'string' },
  docker: { type: 'boolean' },
  home: { type: 'string' },
  image: { type: 'string' },
  help: { type: 'boolean', short: 'h' },
} as const;

let stdoutClosed = false;
let discardPendingOutput = false;
let activeRun: AgentRun | undefined;

// A reader that goes away (`| head -1`) must stop the agent rather than crash any command with EPIPE.
process.stdout.on('error', (error: NodeJS.ErrnoException) => {
  stdoutClosed = true;
  activeRun?.abort();
  if (error.code !== 'EPIPE') process.stderr.write(`hbridge: stdout: ${error.message}\n`);
});
process.stdout.on('close', () => {
  stdoutClosed = true;
  activeRun?.abort();
});

async function execute(spec: RunSpec, format: 'jsonl' | 'json' | 'text', includeRaw: boolean): Promise<number> {
  const agentRun: AgentRun = run(spec);
  activeRun = agentRun;
  let interrupts = 0;
  const outputAborter = new AbortController();
  const publish = async (text: string): Promise<boolean> => {
    const written = !stdoutClosed && (await writeOutput(process.stdout, text, outputAborter.signal));
    if (!written && outputAborter.signal.aborted) {
      stdoutClosed = true;
      discardPendingOutput = true;
      process.stdout.destroy();
    }
    return written;
  };
  const onSignal = () => {
    interrupts++;
    // A second Ctrl-C means "now": exit, and the process exit hook SIGKILLs the agent's group.
    if (interrupts > 1) process.exit(EXIT.aborted);
    outputAborter.abort();
    agentRun.abort();
  };
  // The agent runs in its own session, so a closed terminal's SIGHUP reaches only us and would orphan it.
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP'] as const) process.on(signal, onSignal);

  try {
    let result: RunResult | undefined;
    for await (const event of agentRun) {
      if (event.type === 'done') result = event.result;
      if (format === 'jsonl' && !(await publish(`${JSON.stringify(includeRaw ? event : withoutRaw(event))}\n`))) {
        agentRun.abort();
        break;
      }
    }
    result ??= await agentRun.result;

    if (format === 'json') await publish(`${JSON.stringify(result)}\n`);
    if (format === 'text' && result.ok) {
      await publish(result.text.endsWith('\n') ? result.text : `${result.text}\n`);
    }
    if (format !== 'jsonl') {
      if (result.error) process.stderr.write(`hbridge: ${result.error.kind}: ${result.error.message}\n`);
      for (const issue of result.cleanupIssues ?? [])
        process.stderr.write(`hbridge: cleanup ${issue.resource} ${issue.name}: ${issue.message}\n`);
    }
    if (discardPendingOutput && interrupts > 0) return EXIT.aborted;
    return stdoutClosed && result.ok ? EXIT.failure : exitCodeFor(result);
  } finally {
    activeRun = undefined;
    for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP'] as const) process.off(signal, onSignal);
  }
}

function exitCodeFor(result: RunResult): number {
  switch (result.error?.kind) {
    case undefined:
      return result.ok && !result.cleanupIssues?.length ? EXIT.ok : EXIT.failure;
    case 'invalid_spec':
      return EXIT.usage;
    case 'auth':
    case 'billing':
      return EXIT.auth;
    case 'rate_limit':
      return EXIT.rateLimit;
    case 'timeout':
      return EXIT.timeout;
    case 'aborted':
      return EXIT.aborted;
    default:
      return EXIT.failure;
  }
}

async function doctorCommand(argv: string[]): Promise<number> {
  const { values } = parseArgs({
    args: argv,
    options: {
      json: { type: 'boolean' },
      docker: { type: 'boolean' },
      home: { type: 'string' },
      image: { type: 'string' },
    },
  });
  const sandbox: DockerSandbox | undefined =
    values.docker || values.home !== undefined || values.image !== undefined
      ? {
          kind: 'docker',
          ...(values.home !== undefined && { home: values.home }),
          ...(values.image !== undefined && { image: values.image }),
        }
      : undefined;
  const sandboxProblem = sandbox && describeSandboxProblem(sandbox);
  if (sandboxProblem) throw new UsageError(sandboxProblem);
  const reports: HarnessReport[] = sandbox ? await doctorDocker(sandbox) : await doctor();
  if (values.json) {
    await writeLine(reports);
  } else {
    for (const report of reports) {
      const status = report.problems.length === 0 ? 'ok' : 'PROBLEM';
      process.stdout.write(`${report.harness}: ${status}\n`);
      process.stdout.write(`  bin:     ${report.bin}${report.version ? ` (${report.version})` : ''}\n`);
      if (report.installed)
        process.stdout.write(`  auth:    ${report.loggedIn ? 'logged in' : 'NOT logged in'} — ${report.authDetail}\n`);
      for (const flag of report.missingFlags) process.stdout.write(`  missing: ${flag}\n`);
      for (const problem of report.problems) process.stdout.write(`  ! ${problem}\n`);
    }
  }
  return reports.every((report) => report.problems.length === 0) ? EXIT.ok : EXIT.failure;
}

async function profilesCommand(argv: string[]): Promise<number> {
  const { values } = parseArgs({ args: argv, options: { json: { type: 'boolean' }, config: { type: 'string' } } });
  const { config, sources } = await loadConfigFor(values.config);
  if (values.json) {
    await writeLine({ sources, ...config });
    return EXIT.ok;
  }
  process.stdout.write(sources.length ? `config: ${sources.join(', ')}\n` : 'config: none found\n');
  for (const [name, profile] of Object.entries(config.profiles)) {
    const summary = [profile.harness, profile.model, profile.permission].filter(Boolean).join(' · ');
    process.stdout.write(
      `  ${name}${summary ? `  [${summary}]` : ''}${profile.description ? `  ${profile.description}` : ''}\n`,
    );
  }
  return EXIT.ok;
}

async function dockerCommand(argv: string[]): Promise<number> {
  const { values, positionals } = parseArgs({
    args: argv,
    allowPositionals: true,
    options: { home: { type: 'string' }, image: { type: 'string' } },
  });
  const [action, harness] = positionals;
  const image = values.image ?? DEFAULT_IMAGE;
  const sandboxProblem = describeSandboxProblem({
    kind: 'docker',
    ...(values.home !== undefined && { home: values.home }),
  });
  if (sandboxProblem) throw new UsageError(sandboxProblem);
  switch (action) {
    case 'build': {
      const context = fileURLToPath(new URL('../docker/', import.meta.url));
      // The adapters follow whatever the host runs, so the image gets the same versions; the Dockerfile pins the rest.
      const buildArgs: string[] = [];
      for (const [harnessName, arg] of [
        ['claude', 'CLAUDE_CODE_VERSION'],
        ['codex', 'CODEX_VERSION'],
      ] as const) {
        const version = await hostVersion(harnessName);
        if (version) buildArgs.push('--build-arg', `${arg}=${version}`);
      }
      return passthroughCommand('docker', ['build', ...buildArgs, '-t', image, context]);
    }
    case 'login': {
      if (harness !== 'claude' && harness !== 'codex')
        throw new UsageError('usage: hbridge docker login <claude|codex> [--home <name>]');
      if (!process.stdin.isTTY) throw new UsageError('docker login is interactive; run it in a terminal');
      const volume = volumeName(values.home ?? DEFAULT_HOME);
      const login = harness === 'claude' ? ['auth', 'login'] : ['login', '--device-auth'];
      return passthroughCommand('docker', [
        'run',
        '--rm',
        '-it',
        '--pull=never',
        '-v',
        `${volume}:${CONTAINER_HOME}`,
        image,
        harness,
        ...login,
      ]);
    }
    case 'gc': {
      const removed = await collectOrphanContainers();
      process.stdout.write(
        removed.length ? `removed: ${removed.join(', ')}\n` : 'no orphaned Harness Bridge containers\n',
      );
      return EXIT.ok;
    }
    default:
      throw new UsageError('usage: hbridge docker <build|login|gc>');
  }
}

async function worktreeCommand(argv: string[]): Promise<number> {
  const { values, positionals } = parseArgs({
    args: argv,
    allowPositionals: true,
    options: {
      branch: { type: 'string' },
      base: { type: 'string' },
      name: { type: 'string' },
      'delete-branch': { type: 'boolean' },
      force: { type: 'boolean' },
    },
  });
  const [action, repo, path] = positionals;
  if (!repo) throw new UsageError('usage: hbridge worktree <add|ls|rm|prune> <repo> ...');
  try {
    switch (action) {
      case 'add':
        await writeLine(await createWorktree(repo, { branch: values.branch, base: values.base, name: values.name }));
        return EXIT.ok;
      case 'ls':
        await writeLine(await listWorktrees(repo));
        return EXIT.ok;
      case 'rm':
        if (!path) throw new UsageError('usage: hbridge worktree rm <repo> <path> [--delete-branch] [--force]');
        await removeWorktree(repo, path, { deleteBranch: values['delete-branch'], force: values.force });
        return EXIT.ok;
      case 'prune':
        await writeLine(await pruneWorktrees(repo));
        return EXIT.ok;
      default:
        throw new UsageError('usage: hbridge worktree <add|ls|rm|prune> <repo> ...');
    }
  } catch (error) {
    if (error instanceof WorktreeError) {
      process.stderr.write(`hbridge: ${error.message}\n`);
      return EXIT.failure;
    }
    throw error;
  }
}

function hostVersion(harness: Harness): Promise<string | undefined> {
  return new Promise((resolve) => {
    execFile(harness, ['--version'], { timeout: 20_000 }, (error, stdout) => {
      resolve(error ? undefined : /\d+\.\d+\.\d+/.exec(stdout)?.[0]);
    });
  });
}

function passthroughCommand(bin: string, args: string[]): Promise<number> {
  return new Promise((resolve) => {
    const child = spawn(bin, args, { stdio: 'inherit' });
    child.on('error', (error) => {
      process.stderr.write(`hbridge: cannot run ${bin}: ${error.message}\n`);
      resolve(EXIT.failure);
    });
    child.on('exit', (code) => resolve(code ?? EXIT.failure));
  });
}

function loadConfigFor(explicit: string | undefined): ReturnType<typeof loadConfig> {
  const paths = configPaths(process.cwd(), process.env, explicit);
  // A file the user named must exist; only the default locations are optional.
  const named = explicit ?? process.env.LLMB_CONFIG;
  return loadConfig(paths, { required: named ? paths.slice(-1) : [] });
}

function withoutRaw(event: AgentEvent): AgentEvent {
  if (!('raw' in event) || event.type === 'unknown') return event;
  const { raw: _raw, ...rest } = event;
  return rest as AgentEvent;
}

async function writeLine(value: unknown, signal?: AbortSignal): Promise<boolean> {
  return !stdoutClosed && (await writeOutput(process.stdout, `${JSON.stringify(value)}\n`, signal));
}

async function readStdin(): Promise<string> {
  if (process.stdin.isTTY) throw new UsageError('no prompt given; pass it as an argument or pipe it on stdin');
  // Pipes may be nonblocking: async stream reads wait for data rather than throwing EAGAIN.
  process.stdin.setEncoding('utf8');
  let prompt = '';
  for await (const chunk of process.stdin) prompt += chunk;
  return prompt;
}

function parseDuration(text: string): number {
  const match = /^(\d+(?:\.\d+)?)(ms|s|m|h)?$/.exec(text.trim());
  if (!match) throw new UsageError(`bad duration "${text}"; use e.g. 90s, 10m, 1h`);
  const unit = { ms: 1, s: 1000, m: 60_000, h: 3_600_000 }[(match[2] ?? 's') as 'ms' | 's' | 'm' | 'h'];
  return Math.round(Number(match[1]) * unit);
}

function parseEnvPairs(pairs: string[]): Record<string, string> {
  const env: Record<string, string> = {};
  for (const pair of pairs) {
    const eq = pair.indexOf('=');
    if (eq <= 0) throw new UsageError(`bad --env "${pair}"; expected KEY=VALUE`);
    env[pair.slice(0, eq)] = pair.slice(eq + 1);
  }
  return env;
}

class UsageError extends Error {}

main(process.argv.slice(2)).then(
  (code) => {
    process.exitCode = code;
    // Cleanup has finished; a cancelled, blocked pipe cannot be flushed without hanging forever.
    if (discardPendingOutput) process.exit(code);
  },
  (error: unknown) => {
    const known =
      error instanceof UsageError ||
      error instanceof ConfigError ||
      (error as { code?: string }).code?.startsWith('ERR_PARSE_ARGS');
    process.stderr.write(`hbridge: ${(error as Error).message}\n`);
    process.exitCode = known ? EXIT.usage : EXIT.failure;
  },
);
