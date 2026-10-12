export const API_KEY_VARS = [
  'ANTHROPIC_API_KEY',
  'ANTHROPIC_AUTH_TOKEN',
  'ANTHROPIC_BASE_URL',
  'OPENAI_API_KEY',
  'OPENAI_BASE_URL',
  'CODEX_API_KEY',
];

// Exported by git into hook subprocesses; an agent inheriting them runs its git commands against the wrong repo.
const GIT_REDIRECT_VARS = ['GIT_DIR', 'GIT_INDEX_FILE', 'GIT_WORK_TREE', 'GIT_OBJECT_DIRECTORY', 'GIT_PREFIX'];

// A parent Claude Code session leaks these; a child claude seeing them behaves as a nested SDK session.
const HOST_AGENT_PREFIXES = ['CLAUDE_CODE_', 'CLAUDE_AGENT_SDK_'];
const HOST_AGENT_VARS = ['CLAUDECODE', 'CLAUDE_PID', 'CLAUDE_EFFORT', 'AI_AGENT'];
// Long-lived subscription token from `claude setup-token`; it is how headless claude authenticates on a subscription.
const KEEP_VARS = new Set(['CLAUDE_CODE_OAUTH_TOKEN']);

export interface ChildEnvOptions {
  allowApiKeys?: boolean;
  extra?: Record<string, string>;
}

/** Compatibility environment helper. The native core applies its own policy to every actual provider run. */
export function buildChildEnv(
  parent: NodeJS.ProcessEnv,
  { allowApiKeys = false, extra = {} }: ChildEnvOptions = {},
): Record<string, string> {
  const blocked = new Set([...GIT_REDIRECT_VARS, ...HOST_AGENT_VARS, ...(allowApiKeys ? [] : API_KEY_VARS)]);
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(parent)) {
    if (value === undefined) continue;
    if (blocked.has(key)) continue;
    if (!KEEP_VARS.has(key) && HOST_AGENT_PREFIXES.some((prefix) => key.startsWith(prefix))) continue;
    env[key] = value;
  }
  // Explicit extras win over the parent, except provider keys: a profile's env must not quietly switch billing to the API.
  for (const [key, value] of Object.entries(extra)) {
    if (!allowApiKeys && API_KEY_VARS.includes(key)) continue;
    env[key] = value;
  }
  return env;
}
