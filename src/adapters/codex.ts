import { protocolFailure, type ParserState } from './outcome.ts';
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import type { Adapter, AgentEvent, ParsedOutcome, RunError, StreamParser, Usage } from '../types.ts';
import { asNumber, asRecord, asString, classifyMessage, parseJsonLine, stringifyContent } from './util.ts';

// approval_policy=never: exec has no one to answer approvals, so the sandbox alone decides what runs.
// read-only also blocks writes inside --add-dir directories, even though codex documents those as writable.
// edit drops /tmp and $TMPDIR from the writable roots, which workspace-write otherwise adds; a per-run TMPDIR replaces them.
const PERMISSION_ARGS = {
  'read-only': ['-s', 'read-only', '-c', 'approval_policy="never"'],
  edit: [
    '-s',
    'workspace-write',
    '-c',
    'approval_policy="never"',
    '-c',
    'sandbox_workspace_write.exclude_slash_tmp=true',
    '-c',
    'sandbox_workspace_write.exclude_tmpdir_env_var=true',
  ],
  full: ['--dangerously-bypass-approvals-and-sandbox'],
} as const;

// Codex's own sandbox (bubblewrap) cannot create namespaces inside an unprivileged container, so there the container
// is the boundary and read-only is enforced by mounting the workspace read-only.
const SANDBOXED_ARGS = ['--dangerously-bypass-approvals-and-sandbox'] as const;

// No current ChatGPT-login model accepts "minimal"; the API rejects it with a 400 before the turn starts.
const EFFORT_VALUE = {
  minimal: 'low',
  low: 'low',
  medium: 'medium',
  high: 'high',
  xhigh: 'xhigh',
  max: 'max',
} as const;

const TOOL_ITEM_TYPES = new Set(['command_execution', 'file_change', 'mcp_tool_call', 'web_search']);

const STRICT_SCHEMA_HINT =
  'codex only accepts strict JSON schemas: every object needs "additionalProperties": false and must list all of its properties in "required"';

/** TOML basic strings accept every escape JSON.stringify produces. */
const tomlString = (value: string) => JSON.stringify(value);

export const codexAdapter: Adapter = {
  harness: 'codex',

  buildInvocation(spec, tmpDir) {
    // `exec resume` rejects -s, -C, --add-dir and --color after the session id. Placed before the subcommand they
    // parse, and -s, -C, -m and -c were seen to take effect on the resumed thread, so every option goes first.
    const args = ['exec', '--json', '--skip-git-repo-check', '--color', 'never'];
    // extraArgs come before the permission flags: codex rejects a repeated -s and the later -c wins, so they cannot
    // quietly widen the requested level.
    args.push(...(spec.extraArgs ?? []));
    args.push(...(spec.sandbox ? SANDBOXED_ARGS : PERMISSION_ARGS[spec.permission]));
    // A model_provider from config.toml or extraArgs sends requests elsewhere while `codex login status` still says
    // ChatGPT; the later -c wins, so this pins the built-in provider that uses the ChatGPT login.
    if (spec.requireSubscription) args.push('-c', 'model_provider="openai"');
    let env: Record<string, string> | undefined;
    if (spec.permission === 'edit' && !spec.sandbox) {
      const scratch = join(tmpDir, 'tmp');
      mkdirSync(scratch, { recursive: true });
      args.push('--add-dir', scratch);
      env = { TMPDIR: scratch };
    }
    if (spec.model) args.push('-m', spec.model);
    if (spec.effort) args.push('-c', `model_reasoning_effort=${tomlString(EFFORT_VALUE[spec.effort])}`);
    if (spec.cwd) args.push('-C', spec.cwd);
    for (const dir of spec.addDirs ?? []) args.push('--add-dir', dir);
    if (spec.systemPrompt) args.push('-c', `developer_instructions=${tomlString(spec.systemPrompt)}`);
    if (spec.ephemeral) args.push('--ephemeral');
    if (spec.schema) {
      const schemaPath = join(tmpDir, 'output-schema.json');
      writeFileSync(schemaPath, JSON.stringify(spec.schema));
      args.push('--output-schema', schemaPath);
    }
    if (spec.resume) args.push('resume', spec.resume);
    // "-" makes codex read the prompt from stdin.
    args.push('-');
    return { args, stdin: spec.prompt, env };
  },

  createParser(spec) {
    return createCodexParser({ model: spec.model, structuredOutput: !!spec.schema });
  },

  classifyFailure({ stderr }) {
    return classifyCodexStderr(stderr);
  },
};

export function createCodexParser(context: { model?: string; structuredOutput: boolean }): StreamParser {
  return new CodexStreamParser(context);
}

class CodexStreamParser implements StreamParser {
  #context: { model?: string; structuredOutput: boolean };
  #text = '';
  #sessionId: string | undefined;
  #usage: Usage | undefined;
  #lastStreamError: RunError | undefined;
  #lastStreamErrorMessage: string | undefined;
  #state: ParserState = { status: 'incomplete' };
  #announcedCalls = new Set<string>();

  constructor(context: { model?: string; structuredOutput: boolean }) {
    this.#context = { ...context };
  }

  parseLine(line: string): AgentEvent[] {
    const raw = parseJsonLine(line);
    if (!raw) return [{ type: 'unknown', raw: line }];

    switch (raw.type) {
      case 'thread.started':
        this.#sessionId = asString(raw.thread_id);
        // auth stays unset: nothing in the stream says whether the ChatGPT login or an API key is billed.
        return [{ type: 'start', harness: 'codex', sessionId: this.#sessionId, model: this.#context.model, raw }];
      case 'turn.started':
        return [];
      case 'item.started':
        return this.#onItemStarted(raw);
      case 'item.updated':
        return this.#onItemUpdated(raw);
      case 'item.completed':
        return this.#onItemCompleted(raw);
      case 'turn.completed':
        return this.#onTurnCompleted(raw);
      case 'turn.failed':
        return this.#onTurnFailed(raw);
      case 'error':
        return this.#onStreamError(raw);
      default:
        return [{ type: 'unknown', raw }];
    }
  }

  finish(): ParsedOutcome {
    let structured: unknown;
    let error =
      this.#state.status === 'failure'
        ? this.#state.error
        : this.#state.status === 'incomplete'
          ? this.#lastStreamError
          : undefined;
    if (this.#context.structuredOutput && !error && this.#state.status === 'success') {
      try {
        structured = JSON.parse(this.#text);
      } catch {
        error = { kind: 'schema', message: 'final answer is not valid JSON' };
      }
    }
    return {
      text: this.#text,
      sessionId: this.#sessionId,
      structured,
      usage: this.#usage,
      error,
      sawTerminalEvent: this.#state.status !== 'incomplete',
    };
  }

  #onItemStarted(raw: Record<string, unknown>): AgentEvent[] {
    const item = asRecord(raw.item);
    const call = item && describeToolCall(item);
    if (!call) return [{ type: 'unknown', raw }];
    this.#announcedCalls.add(call.id);
    return [{ type: 'tool_call', ...call, raw }];
  }

  #onItemUpdated(raw: Record<string, unknown>): AgentEvent[] {
    // A tool item's final state arrives with item.completed; other updates (todo_list progress) have no event type yet.
    const type = asString(asRecord(raw.item)?.type);
    return type !== undefined && TOOL_ITEM_TYPES.has(type) ? [] : [{ type: 'unknown', raw }];
  }

  #onItemCompleted(raw: Record<string, unknown>): AgentEvent[] {
    const item = asRecord(raw.item);
    if (!item) return [{ type: 'unknown', raw }];

    switch (item.type) {
      case 'agent_message': {
        // Codex also sends commentary messages mid-turn; the last one is the answer.
        const text = asString(item.text) ?? '';
        this.#text = text;
        return [{ type: 'text', text, raw }];
      }
      case 'reasoning':
        return [{ type: 'reasoning', text: asString(item.text) ?? '', raw }];
      case 'error': {
        // Item errors are warnings (unknown model metadata, transport fallback); they never end the turn.
        const message = asString(item.message) ?? 'error';
        return [{ type: 'error', error: classifyMessage(message) ?? { kind: 'agent', message }, raw }];
      }
    }

    const call = describeToolCall(item);
    if (!call) return [{ type: 'unknown', raw }];
    const events: AgentEvent[] = [];
    if (!this.#announcedCalls.has(call.id)) events.push({ type: 'tool_call', ...call, raw });
    events.push({ type: 'tool_result', id: call.id, ...describeToolResult(item), raw });
    return events;
  }

  #onTurnCompleted(raw: Record<string, unknown>): AgentEvent[] {
    this.#state = { status: 'success' };
    // On a resumed thread these are totals for the whole thread, earlier runs included, not for this run alone.
    const usage = asRecord(raw.usage);
    if (!usage) return [];
    this.#usage = {
      inputTokens: asNumber(usage.input_tokens),
      cachedInputTokens: asNumber(usage.cached_input_tokens),
      outputTokens: asNumber(usage.output_tokens),
      reasoningTokens: asNumber(usage.reasoning_output_tokens),
    };
    return [{ type: 'usage', usage: this.#usage, raw }];
  }

  #onTurnFailed(raw: Record<string, unknown>): AgentEvent[] {
    const message = asString(asRecord(raw.error)?.message);
    if (message === undefined) {
      this.#state = protocolFailure('codex', 'error.message');
      return [{ type: 'error', error: this.#state.error, raw }];
    }
    this.#state = { status: 'failure', error: describeCodexError(message) };
    // Codex reports the fatal error twice, as a top-level error and then as turn.failed; surface it once.
    if (message === this.#lastStreamErrorMessage) return [];
    return [{ type: 'error', error: this.#state.error, raw }];
  }

  #onStreamError(raw: Record<string, unknown>): AgentEvent[] {
    // Also used for transient "Reconnecting... n/5" retries, so only turn.failed or a missing terminal event makes it final.
    const message = asString(raw.message) ?? 'error';
    this.#lastStreamErrorMessage = message;
    this.#lastStreamError = describeCodexError(message);
    return [{ type: 'error', error: this.#lastStreamError, raw }];
  }
}

function describeToolCall(item: Record<string, unknown>): { id: string; name: string; input: unknown } | undefined {
  const id = asString(item.id) ?? '';
  switch (item.type) {
    case 'command_execution':
      return { id, name: 'shell', input: { command: item.command } };
    case 'file_change':
      return { id, name: 'apply_patch', input: { changes: item.changes } };
    case 'mcp_tool_call':
      return { id, name: `${asString(item.server) ?? 'mcp'}.${asString(item.tool) ?? 'tool'}`, input: item.arguments };
    case 'web_search':
      return { id, name: 'web_search', input: { query: item.query } };
    default:
      return undefined;
  }
}

function describeToolResult(item: Record<string, unknown>): { output: string; isError: boolean } {
  const failed = item.status === 'failed' || item.status === 'declined';
  switch (item.type) {
    case 'command_execution': {
      const exitCode = asNumber(item.exit_code);
      return {
        output: asString(item.aggregated_output) ?? '',
        isError: failed || (exitCode !== undefined && exitCode !== 0),
      };
    }
    case 'file_change':
      return { output: describeFileChanges(item.changes), isError: failed };
    case 'mcp_tool_call': {
      const error = asString(asRecord(item.error)?.message);
      const result = asRecord(item.result);
      const output =
        error ??
        (Array.isArray(result?.content) ? stringifyContent(result.content) : JSON.stringify(item.result ?? null));
      return { output, isError: failed || error !== undefined };
    }
    default:
      return { output: asString(item.status) ?? '', isError: failed };
  }
}

function describeFileChanges(changes: unknown): string {
  if (!Array.isArray(changes)) return '';
  return changes
    .map((change) => {
      const record = asRecord(change);
      return `${asString(record?.kind) ?? 'update'} ${asString(record?.path) ?? ''}`.trim();
    })
    .join('\n');
}

interface ApiError {
  message: string;
  code?: string;
  param?: string;
  status?: number;
}

/** Codex forwards OpenAI API failures as the raw JSON response body inside its message string. */
function parseApiError(message: string): ApiError | undefined {
  if (!message.trimStart().startsWith('{')) return undefined;
  const body = parseJsonLine(message);
  const error = asRecord(body?.error);
  const text = asString(error?.message);
  if (!body || !error || text === undefined) return undefined;
  return {
    message: text,
    code: asString(error.code),
    param: asString(error.param),
    status: asNumber(body.status) ?? asNumber(error.status),
  };
}

function describeCodexError(message: string): RunError {
  const api = parseApiError(message);
  if (!api) return classifyMessage(message) ?? { kind: 'agent', message };
  if (api.code === 'invalid_json_schema' || api.param?.startsWith('text.format') === true) {
    return { kind: 'schema', message: `${api.message} (${STRICT_SCHEMA_HINT})` };
  }
  if (
    api.param === 'reasoning.effort' ||
    api.param === 'model' ||
    /\bmodel\b.*\b(?:not supported|does not exist)/i.test(api.message)
  ) {
    return { kind: 'invalid_spec', message: api.message };
  }
  if (api.status === 401 || api.status === 403) return { kind: 'auth', message: api.message };
  if (api.status === 429) return { kind: 'rate_limit', message: api.message };
  return classifyMessage(api.message) ?? { kind: 'agent', message: api.message };
}

function classifyCodexStderr(stderr: string): RunError | undefined {
  const line = (pattern: RegExp) =>
    stderr
      .split('\n')
      .find((candidate) => pattern.test(candidate))
      ?.trim();

  const forcedChatgpt = line(/ChatGPT login is required, but an API key is currently being used/);
  if (forcedChatgpt) {
    return {
      kind: 'billing',
      message: `${forcedChatgpt} Codex deleted its stored login: run \`codex login\` again, and keep API keys out of the child env whenever forced_login_method="chatgpt" is passed`,
    };
  }
  const forcedApi = line(/API key login is required, but ChatGPT is currently being used/);
  if (forcedApi) return { kind: 'auth', message: forcedApi };

  const missingSession = line(/no rollout found for thread id/);
  if (missingSession) return { kind: 'invalid_spec', message: `cannot resume: ${missingSession}` };

  // clap's own usage errors, typically extraArgs repeating a flag the adapter already set.
  const usage = line(/^error: (?:the argument|unexpected argument|invalid value|unrecognized subcommand)/);
  if (usage) return { kind: 'invalid_spec', message: usage };

  return classifyMessage(stderr);
}
