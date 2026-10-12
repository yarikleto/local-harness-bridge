import type { Adapter, Harness, StreamParser } from './types.ts';
import { claudeAdapter, createClaudeParser } from './adapters/claude.ts';
import { codexAdapter, createCodexParser } from './adapters/codex.ts';

export interface LoginStatus {
  code: number | null;
  stdout: string;
  text: string;
}

export interface ProviderLogin {
  loggedIn: boolean;
  detail: string;
  subscription: boolean;
  oauthToken?: boolean;
  apiProvider?: string;
  unreadable?: boolean;
  /** Provider explicitly reports logged out (including its normal nonzero status exit). */
  loggedOut?: boolean;
}

interface Provider {
  adapter: Adapter;
  statusArgs: string[];
  versionArgs: string[];
  helpChecks: { args: string[]; flags: string[] }[];
  interpretLogin(status: LoginStatus): ProviderLogin;
  createParser(context: { model?: string; structuredOutput: boolean }): StreamParser;
}

const PROVIDERS: Record<Harness, Provider> = {
  claude: {
    adapter: claudeAdapter,
    statusArgs: ['auth', 'status', '--json'],
    versionArgs: ['--version'],
    createParser: createClaudeParser,
    interpretLogin({ code, stdout, text }) {
      try {
        const status: unknown = JSON.parse(stdout);
        if (!status || typeof status !== 'object' || Array.isArray(status)) throw new Error('invalid status');
        const value = status as Record<string, unknown>;
        if (typeof value.loggedIn !== 'boolean') throw new Error('invalid login field');
        const method = typeof value.authMethod === 'string' ? value.authMethod : 'unknown';
        const loggedIn = code === 0 && value.loggedIn;
        return {
          loggedIn,
          loggedOut: value.loggedIn === false,
          detail: method,
          subscription: loggedIn && method === 'claude.ai',
          oauthToken: loggedIn && method === 'oauth_token',
          apiProvider: String(value.apiProvider),
        };
      } catch {
        return {
          loggedIn: false,
          subscription: false,
          detail: text || 'unreadable `claude auth status` output',
          unreadable: true,
        };
      }
    },
    helpChecks: [
      {
        args: ['--help'],
        flags: [
          '--print',
          '--output-format',
          '--input-format',
          '--verbose',
          '--permission-mode',
          '--permission-prompts',
          '--tools',
          '--disallowedTools',
          '--strict-mcp-config',
          '--setting-sources',
          '--model',
          '--effort',
          '--add-dir',
          '--append-system-prompt',
          '--resume',
          '--no-session-persistence',
          '--json-schema',
        ],
      },
    ],
  },
  codex: {
    adapter: codexAdapter,
    statusArgs: ['login', 'status'],
    versionArgs: ['--version'],
    createParser: createCodexParser,
    interpretLogin({ code, text }) {
      const lines = text.split('\n').map((line) => line.trim());
      const subscription = code === 0 && lines.some((line) => /^Logged in using ChatGPT/i.test(line));
      const api = code === 0 && lines.some((line) => /^Logged in using .*API key/i.test(line));
      return {
        loggedIn: subscription || api,
        subscription,
        detail: lines.find((line) => /^Logged in using/i.test(line)) ?? lines[0] ?? '',
      };
    },
    helpChecks: [
      {
        args: ['exec', '--help'],
        flags: [
          '--json',
          '--skip-git-repo-check',
          '--sandbox',
          '--model',
          '--cd',
          '--add-dir',
          '--ephemeral',
          '--output-schema',
          '--config',
          '--dangerously-bypass-approvals-and-sandbox',
        ],
      },
      { args: ['exec', 'resume', '--help'], flags: ['--json'] },
    ],
  },
};

export function getProvider(harness: Harness): Provider {
  return PROVIDERS[harness];
}
