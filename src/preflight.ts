import { getProvider, type ProviderLogin } from './providers.ts';
import { createHash } from 'node:crypto';
import { planDockerCommand } from './sandbox/docker.ts';
import { ExecutionResources } from './execution-resources.ts';
import type { CleanupIssue, DockerSandbox, Harness, RunError } from './types.ts';

const CHECK_TIMEOUT_MS = 30_000;
const SUCCESS_TTL_MS = 60_000;
export const LOGIN_CACHE_MAX_ENTRIES = 256;
const CODEX_KEY_VARS = ['CODEX_API_KEY', 'OPENAI_API_KEY'];

export interface LoginTarget {
  harness: Harness;
  /** Absolute host binary; unused inside a sandbox, where the image's CLI is asked. */
  bin: string;
  /** The environment the run's child process gets, minus per-run additions such as TMPDIR. */
  env: Record<string, string>;
  sandbox?: DockerSandbox;
  /** Variables forwarded into the container by name. */
  forwardEnv: string[];
}

type LoginCheck = (
  target: LoginTarget,
  signal: AbortSignal | undefined,
  cleanupIssues: CleanupIssue[],
) => Promise<RunError | undefined>;

/** Internal test boundary; production checks continue using ExecutionResources. */
export function createSubscriptionLoginVerifier({
  now = Date.now,
  check = checkLogin,
}: {
  now?: () => number;
  check?: LoginCheck;
} = {}) {
  const verified = new Map<string, number>();
  const prune = (time: number) => {
    for (const [key, expires] of verified) if (expires <= time) verified.delete(key);
  };
  return async function verify(
    target: LoginTarget,
    signal?: AbortSignal,
    cleanupIssues: CleanupIssue[] = [],
  ): Promise<RunError | undefined> {
    const time = now();
    prune(time);
    if (signal?.aborted) return undefined;
    const key = cacheKey(target);
    if (verified.has(key)) return undefined;

    const problem = await check(target, signal, cleanupIssues);
    if (signal?.aborted) return undefined;
    if (!problem && cleanupIssues.length === 0) {
      const completedAt = now();
      prune(completedAt);
      // FIFO by successful verification completion; reuse never refreshes expiry or eviction order.
      verified.delete(key);
      while (verified.size >= LOGIN_CACHE_MAX_ENTRIES) verified.delete(verified.keys().next().value!);
      verified.set(key, completedAt + SUCCESS_TTL_MS);
    }
    return problem;
  };
}

async function checkLogin(
  target: LoginTarget,
  signal: AbortSignal | undefined,
  cleanupIssues: CleanupIssue[],
): Promise<RunError | undefined> {
  // Refuse an explicit API override before launching a status process, as before.
  if (target.harness === 'codex') {
    const keyVar = apiKeyOverride(target);
    if (keyVar)
      return { kind: 'billing', message: `${keyVar} is set, so codex would bill the API instead of the ChatGPT login` };
  }
  return (await inspectSubscriptionLogin(target, signal, cleanupIssues)).problem;
}

/**
 * Asks the harness, before the run spawns, whether it would bill a subscription. Watching the stream instead is too
 * late: claude reveals an API key only in its init line, after the first request is already on its way, and codex
 * never reveals it at all. Only successes are cached, so a fixed login is picked up on the next run. Resolves to
 * undefined when `signal` aborts; the caller reports its own stop reason.
 */
export const verifySubscriptionLogin = createSubscriptionLoginVerifier();

/** Fresh diagnostics use the same interpretation as cached run eligibility; execution stays here. */
export async function inspectSubscriptionLogin(
  target: LoginTarget,
  signal?: AbortSignal,
  cleanupIssues: CleanupIssue[] = [],
): Promise<ProviderLogin & { problem?: RunError }> {
  const context = describeContext(target);
  const provider = getProvider(target.harness);
  const status = await askLoginStatus(target, signal, cleanupIssues);
  const login = provider.interpretLogin(status);
  if (status.failure) return { ...login, problem: status.failure };
  if (target.harness === 'codex') {
    // Stored-login status cannot reveal an environment API-key override.
    const keyVar = apiKeyOverride(target);
    if (keyVar)
      return {
        ...login,
        subscription: false,
        problem: {
          kind: 'billing',
          message: `${keyVar} is set, so codex would bill the API instead of the ChatGPT login`,
        },
      };
    if (login.subscription) return login;
    if (login.loggedIn)
      return {
        ...login,
        problem: {
          kind: 'billing',
          message: `codex${context.where} is logged in with an API key, which bills the API; ${context.loginHint} with ChatGPT or set allowApiKeys`,
        },
      };
    return {
      ...login,
      problem: {
        kind: 'auth',
        message: `codex is not logged in${context.where} (${status.text || 'no status output'}); ${context.loginHint}`,
      },
    };
  }
  if (login.unreadable)
    return {
      ...login,
      problem: {
        kind: 'auth',
        message: `could not read \`claude auth status\`${context.where}: ${status.text || 'no output'}`,
      },
    };
  if (!login.loggedIn)
    return {
      ...login,
      problem: { kind: 'auth', message: `claude is not logged in${context.where}; ${context.loginHint}` },
    };
  if (login.subscription) return login;
  if (login.oauthToken && hasSubscriptionToken(target)) {
    // Only a token from elsewhere still reports oauth_token after removing the setup-token.
    const without = await askLoginStatus(withoutSubscriptionToken(target), signal, cleanupIssues);
    if (without.failure) return { ...login, problem: without.failure };
    const fallback = provider.interpretLogin(without);
    if ((without.code === 0 || fallback.loggedOut) && !fallback.unreadable && !fallback.oauthToken)
      return { ...login, subscription: true };
  }
  return {
    ...login,
    problem: {
      kind: 'billing',
      message: `claude${context.where} would bill ${login.detail} via ${login.apiProvider}, not a claude.ai subscription; ${context.loginHint} or set allowApiKeys`,
    },
  };
}

function apiKeyOverride(target: LoginTarget): string | undefined {
  return CODEX_KEY_VARS.find((name) => target.env[name] !== undefined || target.forwardEnv.includes(name));
}

function describeContext(target: LoginTarget): { where: string; loginHint: string } {
  if (!target.sandbox) {
    return { where: '', loginHint: `run \`${target.harness === 'claude' ? 'claude auth login' : 'codex login'}\`` };
  }
  const home = target.sandbox.home;
  return {
    where: ` in docker home "${home ?? 'default'}"`,
    loginHint: `run \`hbridge docker login ${target.harness}${home ? ` --home ${home}` : ''}\``,
  };
}

function hasSubscriptionToken(target: LoginTarget): boolean {
  return target.env.CLAUDE_CODE_OAUTH_TOKEN !== undefined || target.forwardEnv.includes('CLAUDE_CODE_OAUTH_TOKEN');
}

function withoutSubscriptionToken(target: LoginTarget): LoginTarget {
  const { CLAUDE_CODE_OAUTH_TOKEN: _token, ...env } = target.env;
  return { ...target, env, forwardEnv: target.forwardEnv.filter((name) => name !== 'CLAUDE_CODE_OAUTH_TOKEN') };
}

interface StatusOutput {
  code: number | null;
  stdout: string;
  /** stdout and stderr together, trimmed. */
  text: string;
  /** Set when the status could not be obtained at all; the run must not start on a check that never ran. */
  failure?: RunError;
}

async function askLoginStatus(
  target: LoginTarget,
  signal?: AbortSignal,
  cleanupIssues: CleanupIssue[] = [],
): Promise<StatusOutput> {
  const statusArgs = getProvider(target.harness).statusArgs;
  if (!target.sandbox)
    return execStatus(target.bin, statusArgs, target.env, signal, `${target.bin} ${statusArgs.join(' ')}`);

  const plan = planDockerCommand({
    harness: target.harness,
    harnessArgs: statusArgs,
    sandbox: target.sandbox,
    forwardEnv: target.forwardEnv,
    stripApiKeys: true,
  });
  const resources = new ExecutionResources(cleanupIssues);
  resources.listen([signal]);
  try {
    try {
      await resources.createContainer(plan.containerName, plan.createArgs, target.env);
    } catch (error) {
      if (resources.reason)
        return { code: null, stdout: '', text: '', failure: { kind: 'aborted', message: 'login check aborted' } };
      return {
        code: null,
        stdout: '',
        text: '',
        failure: { kind: 'spawn', message: `could not create the login-check container: ${(error as Error).message}` },
      };
    }
    return await execStatus(
      'docker',
      plan.startArgs,
      target.env,
      resources.signal,
      `${target.harness} ${statusArgs.join(' ')} in docker`,
    );
  } finally {
    await resources.dispose();
  }
}

async function execStatus(
  bin: string,
  args: string[],
  env: Record<string, string>,
  signal: AbortSignal | undefined,
  label: string,
): Promise<StatusOutput> {
  const resources = new ExecutionResources([]);
  resources.listen([signal], CHECK_TIMEOUT_MS);
  let stdout = '';
  try {
    if (resources.reason)
      return { code: null, stdout, text: '', failure: { kind: 'aborted', message: 'login check aborted' } };
    const child = resources.start({
      bin,
      args,
      env,
      stdin: '',
      onLine: (line) => {
        stdout = (stdout + line + '\n').slice(-1024 * 1024);
      },
    });
    const exit = await child.exited;
    const text = `${stdout}\n${exit.stderr}`.trim();
    if (resources.reason === 'aborted')
      return { code: null, stdout, text, failure: { kind: 'aborted', message: 'login check aborted' } };
    if (resources.reason === 'timeout')
      return {
        code: null,
        stdout,
        text,
        failure: { kind: 'auth', message: `could not verify the login: ${label} timed out` },
      };
    if (exit.spawnError)
      return {
        code: null,
        stdout,
        text,
        failure: { kind: 'spawn', message: `could not run ${label} to check the login: ${exit.spawnError.message}` },
      };
    if (exit.outputError)
      return {
        code: null,
        stdout,
        text,
        failure: { kind: 'auth', message: `could not verify the login: ${exit.outputError.message}` },
      };
    return { code: exit.exitCode, stdout, text };
  } finally {
    await resources.dispose();
  }
}

// Invocation identity only: stored login files and image contents can change without changing this key.
// Such changes are observed after the 60-second success TTL (or earlier capacity eviction).
function cacheKey(target: LoginTarget): string {
  const env = Object.entries(target.env).sort(([a], [b]) => (a < b ? -1 : 1));
  return createHash('sha256')
    .update(JSON.stringify([target.harness, target.bin, target.sandbox ?? null, target.forwardEnv, env]))
    .digest('hex');
}
