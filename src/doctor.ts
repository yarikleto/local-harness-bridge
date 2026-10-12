import { execFile } from 'node:child_process';
import { buildChildEnv } from './env.ts';
import { inspectSubscriptionLogin } from './preflight.ts';
import { DEFAULT_IMAGE } from './sandbox/docker.ts';
import { getProvider } from './providers.ts';
import { HARNESSES, type CleanupIssue, type DockerSandbox, type Harness } from './types.ts';

export interface HarnessReport {
  harness: Harness;
  bin: string;
  installed: boolean;
  version?: string;
  loggedIn?: boolean;
  authDetail?: string;
  /** Flags the adapter relies on that this CLI version does not list in its help. */
  missingFlags: string[];
  /** Probes that failed to execute successfully; missingFlags only reports successfully read help. */
  unverifiedCapabilities?: string[];
  problems: string[];
}

export async function doctor(harnesses: readonly Harness[] = HARNESSES): Promise<HarnessReport[]> {
  return Promise.all(harnesses.map(inspect));
}

async function inspect(harness: Harness): Promise<HarnessReport> {
  const bin = process.env[`LLMB_${harness.toUpperCase()}_BIN`] || harness;
  const probe = getProvider(harness);
  const report: HarnessReport = { harness, bin, installed: false, missingFlags: [], problems: [] };

  const version = await exec(bin, probe.versionArgs);
  if (version.spawnError) {
    report.problems.push(`cannot run ${bin}: ${version.spawnError}`);
    return report;
  }
  report.installed = version.code === 0;
  if (!report.installed) {
    report.problems.push(`cannot read ${bin} version: ${firstLine(version.stderr) || 'version probe failed'}`);
    return report;
  }
  report.version = version.stdout.trim().split('\n')[0];

  const env = buildChildEnv(process.env);
  const cleanupIssues: CleanupIssue[] = [];
  const auth = await inspectSubscriptionLogin({ harness, bin, env, forwardEnv: [] }, undefined, cleanupIssues);
  for (const issue of cleanupIssues) report.problems.push(`login check cleanup failed: ${issue.message}`);
  report.loggedIn = auth.loggedIn;
  report.authDetail = auth.detail;
  if (auth.problem) report.problems.push(auth.problem.message);

  await checkCapabilities(report, probe.helpChecks, (args) => exec(bin, args));
  return report;
}

/** Checks the sandbox image instead of the host CLIs: docker reachable, image present, CLI versions, home logins. */
export async function doctorDocker(
  sandbox: DockerSandbox,
  harnesses: readonly Harness[] = HARNESSES,
): Promise<HarnessReport[]> {
  const image = sandbox.image ?? DEFAULT_IMAGE;
  const daemon = await exec('docker', ['version', '--format', '{{.Server.Version}}']);
  const listed =
    daemon.code === 0 ? await exec('docker', ['image', 'ls', '--quiet', '--filter', `reference=${image}`]) : undefined;
  const imagePresent = listed?.code === 0 && listed.stdout.trim() !== '';
  return Promise.all(
    harnesses.map(async (harness) => {
      const report: HarnessReport = {
        harness,
        bin: `docker:${image}`,
        installed: false,
        missingFlags: [],
        problems: [],
      };
      if (daemon.spawnError || daemon.code !== 0) {
        report.problems.push(
          `docker is not reachable: ${firstLine(daemon.stderr) || daemon.spawnError || 'unknown error'}`,
        );
        return report;
      }
      if (!imagePresent) {
        report.problems.push(`image ${image} not found; run \`hbridge docker build\``);
        return report;
      }
      const version = await exec('docker', ['run', '--rm', '--pull=never', image, harness, '--version']);
      report.installed = version.code === 0;
      report.version = firstLine(version.stdout);
      if (!report.installed)
        report.problems.push(
          `cannot read image ${harness} version: ${firstLine(version.stderr) || version.spawnError || 'version probe failed'}`,
        );
      const hostVersion = firstLine(
        (await exec(process.env[`LLMB_${harness.toUpperCase()}_BIN`] || harness, getProvider(harness).versionArgs))
          .stdout,
      );
      if (hostVersion && report.version && hostVersion !== report.version) {
        report.problems.push(
          `image runs ${report.version} but the host has ${hostVersion}; run \`hbridge docker build\` to install the host versions`,
        );
      }
      await checkCapabilities(report, getProvider(harness).helpChecks, (args) =>
        exec('docker', ['run', '--rm', '--pull=never', image, harness, ...args]),
      );
      const env = buildChildEnv(process.env);
      const forwardEnv =
        harness === 'claude' && env.CLAUDE_CODE_OAUTH_TOKEN !== undefined ? ['CLAUDE_CODE_OAUTH_TOKEN'] : [];
      const cleanupIssues: CleanupIssue[] = [];
      const login = await inspectSubscriptionLogin(
        { harness, bin: harness, env, sandbox, forwardEnv },
        undefined,
        cleanupIssues,
      );
      for (const issue of cleanupIssues) report.problems.push(`login check cleanup failed: ${issue.message}`);
      report.loggedIn = login.loggedIn;
      report.authDetail = `${login.detail} in home "${sandbox.home ?? 'default'}"`;
      if (login.problem) report.problems.push(login.problem.message);
      return report;
    }),
  );
}

/** Internal probe/report seam, shared by host and image diagnostics. */
export async function checkCapabilities(
  report: HarnessReport,
  checks: { args: string[]; flags: string[] }[],
  execute: (args: string[]) => Promise<{ code: number | null; stdout: string; stderr: string; spawnError?: string }>,
): Promise<void> {
  for (const check of checks) {
    const help = await execute(check.args);
    if (help.code !== 0 || help.spawnError) {
      const label = check.args.join(' ');
      (report.unverifiedCapabilities ??= []).push(label);
      report.problems.push(
        `capabilities unverified (${label}): ${help.spawnError || firstLine(help.stderr) || 'help probe failed'}`,
      );
      continue;
    }
    const text = help.stdout + help.stderr;
    for (const flag of check.flags) {
      if (!new RegExp(`${flag}(?![\\w-])`).test(text)) report.missingFlags.push(`${check.args.join(' ')}: ${flag}`);
    }
  }
  if (report.missingFlags.length > 0) report.problems.push('installed version lacks flags the adapter uses');
}

function firstLine(text: string): string {
  return text.trim().split('\n')[0]?.trim() ?? '';
}

function exec(
  bin: string,
  args: string[],
): Promise<{ code: number | null; stdout: string; stderr: string; spawnError?: string }> {
  return new Promise((resolve) => {
    execFile(
      bin,
      args,
      { env: buildChildEnv(process.env), timeout: 20_000, maxBuffer: 4 * 1024 * 1024 },
      (error, stdout, stderr) => {
        const err = error as (NodeJS.ErrnoException & { code?: number | string }) | null;
        if (err && typeof err.code === 'string') {
          resolve({ code: null, stdout, stderr, spawnError: err.message });
          return;
        }
        resolve({ code: err ? (typeof err.code === 'number' ? err.code : 1) : 0, stdout, stderr });
      },
    );
  });
}
