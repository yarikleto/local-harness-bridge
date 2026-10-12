import { protocolFailure, type ParserState } from './outcome.ts';
import type { Adapter, AgentEvent, AuthSource, ParsedOutcome, RunError, StreamParser, Usage } from '../types.ts';
import { asNumber, asRecord, asString, classifyMessage, parseJsonLine, stringifyContent } from './util.ts';

// `--permission-prompts none` everywhere: with no SDK host attached, anything that would prompt is denied instead of hanging.
// read-only is an allowlist (`--tools`) because a denylist misses write-capable tools such as EnterWorktree; the deny
// rule stays because it beats `permissions.allow` entries in the user's settings. MCP servers are dropped since their
// tools run outside claude's permission checks. Bash commands the user's settings allow-list still run: ignoring
// those takes `--setting-sources`, which also drops their hooks and defaults. Use the docker sandbox for a hard guarantee.
const PERMISSION_ARGS = {
  'read-only': [
    '--permission-mode',
    'dontAsk',
    '--permission-prompts',
    'none',
    '--tools=Read,Bash,WebFetch,WebSearch',
    '--disallowedTools=Write,Edit,NotebookEdit',
    '--strict-mcp-config',
  ],
  edit: ['--permission-mode', 'acceptEdits', '--permission-prompts', 'none'],
  full: ['--permission-mode', 'bypassPermissions', '--permission-prompts', 'none'],
} as const;

// claude ignores unknown effort values with only a stderr warning, so `minimal` must be mapped rather than passed through.
// In a container the mounts are the boundary, so edit and full let claude run commands; with acceptEdits it could
// change files but never run the tests or git it needs to finish a task.
const SANDBOXED_WRITE_ARGS = ['--permission-mode', 'bypassPermissions', '--permission-prompts', 'none'] as const;

// A repository's .claude/settings*.json can switch the provider (Bedrock, a custom base URL), add an auth token or run
// hooks; none of it shows in `claude auth status`. Only the user's own settings are loaded while billing must stay
// on the subscription.
const SUBSCRIPTION_ONLY_ARGS = ['--setting-sources=user'] as const;
// Flags that load settings or credentials the pre-run login check cannot see.
const BILLING_SWITCH_FLAGS = /^--(?:settings|setting-sources|bare)(?:=|$)/;

const EFFORT_ARG = { minimal: 'low', low: 'low', medium: 'medium', high: 'high', xhigh: 'xhigh', max: 'max' } as const;

// Lines claude emits on every run that carry nothing a consumer needs; anything else unrecognised stays `unknown`.
// `permission_denied` is always followed by an is_error tool_result for the same call, which is what gets surfaced.
const NOISE_SYSTEM_SUBTYPES = new Set([
  'hook_started',
  'hook_response',
  'commands_changed',
  'thinking_tokens',
  'permission_denied',
]);

// Commander's own usage errors: the argv (usually extraArgs) was rejected before any session started.
const USAGE_ERROR_PATTERN = /^error: (?:unknown option|option '[^']*' argument|too many arguments)/m;
const MISSING_SESSION_PATTERN = /^No conversation found with session ID/;

export const claudeAdapter: Adapter = {
  harness: 'claude',

  // Valued options use the `--flag=value` form so a value starting with "-" is never read as a flag and the
  // variadic `--add-dir` cannot swallow the arguments that follow it.
  buildInvocation(spec) {
    const args = ['-p', '--output-format', 'stream-json', '--verbose', '--input-format', 'text'];
    // extraArgs precede the permission flags: claude keeps the last value of a repeated option, so the requested level wins.
    args.push(...(spec.extraArgs ?? []));
    args.push(
      ...(spec.sandbox && spec.permission !== 'read-only' ? SANDBOXED_WRITE_ARGS : PERMISSION_ARGS[spec.permission]),
    );
    if (spec.requireSubscription) args.push(...SUBSCRIPTION_ONLY_ARGS);
    if (spec.model) args.push(`--model=${spec.model}`);
    if (spec.effort) args.push(`--effort=${EFFORT_ARG[spec.effort]}`);
    for (const dir of spec.addDirs ?? []) args.push(`--add-dir=${dir}`);
    if (spec.systemPrompt) args.push(`--append-system-prompt=${spec.systemPrompt}`);
    if (spec.resume) args.push(`--resume=${spec.resume}`);
    if (spec.ephemeral) args.push('--no-session-persistence');
    if (spec.schema) args.push(`--json-schema=${JSON.stringify(spec.schema)}`);
    return { args, stdin: spec.prompt };
  },

  createParser() {
    return createClaudeParser();
  },

  checkSpec(spec) {
    const flag = spec.requireSubscription ? spec.extraArgs?.find((arg) => BILLING_SWITCH_FLAGS.test(arg)) : undefined;
    return (
      flag &&
      `extraArgs "${flag}" can make claude bill something other than the subscription; set allowApiKeys to pass it`
    );
  },

  classifyFailure({ stderr }) {
    const usage = USAGE_ERROR_PATTERN.exec(stderr);
    if (usage) return { kind: 'invalid_spec', message: stderr.slice(usage.index).split('\n')[0]!.trim() };
    return classifyMessage(stderr);
  },
};

export function createClaudeParser(): StreamParser {
  return new ClaudeStreamParser();
}

class ClaudeStreamParser implements StreamParser {
  #text: string | undefined;
  #lastAssistantText = '';
  #sessionId: string | undefined;
  #structured: unknown;
  #usage: Usage | undefined;
  #error: RunError | undefined;
  #state: ParserState = { status: 'incomplete' };

  parseLine(line: string): AgentEvent[] {
    const raw = parseJsonLine(line);
    if (!raw) return [{ type: 'unknown', raw: line }];
    this.#sessionId ??= asString(raw.session_id);

    switch (raw.type) {
      case 'system':
        return this.#onSystem(raw);
      case 'assistant':
        return this.#onAssistant(raw);
      case 'user':
        return this.#onUser(raw);
      case 'rate_limit_event':
        return this.#onRateLimit(raw);
      case 'result':
        return this.#onResult(raw);
      default:
        return [{ type: 'unknown', raw }];
    }
  }

  finish(): ParsedOutcome {
    return {
      text: this.#text ?? this.#lastAssistantText,
      sessionId: this.#sessionId,
      structured: this.#structured,
      usage: this.#usage,
      error:
        this.#state.status === 'failure'
          ? this.#state.error
          : this.#state.status === 'success'
            ? undefined
            : this.#error,
      sawTerminalEvent: this.#state.status !== 'incomplete',
    };
  }

  #onSystem(raw: Record<string, unknown>): AgentEvent[] {
    const subtype = asString(raw.subtype);
    if (subtype === 'init') {
      return [
        {
          type: 'start',
          harness: 'claude',
          sessionId: asString(raw.session_id),
          model: asString(raw.model),
          auth: describeAuth(asString(raw.apiKeySource)),
          raw,
        },
      ];
    }
    if (subtype !== undefined && NOISE_SYSTEM_SUBTYPES.has(subtype)) return [];
    return [{ type: 'unknown', raw }];
  }

  #onAssistant(raw: Record<string, unknown>): AgentEvent[] {
    const message = asRecord(raw.message);
    const content = Array.isArray(message?.content) ? message.content : [];
    const apiError = asString(raw.error);
    if (apiError) {
      const text = content.map((block) => asString(asRecord(block)?.text) ?? '').join('');
      const error = classifyApiError(apiError, text);
      this.#error = error;
      return [{ type: 'error', error, raw }];
    }

    // Subagent output (only forwarded with --forward-subagent-text) must not become the run's final answer.
    const isMainAgent = raw.parent_tool_use_id === null || raw.parent_tool_use_id === undefined;
    const events: AgentEvent[] = [];
    let sawUnhandledBlock = false;
    for (const item of content) {
      const block = asRecord(item);
      switch (block?.type) {
        case 'text':
          if (typeof block.text !== 'string') break;
          if (isMainAgent) this.#lastAssistantText = block.text;
          events.push({ type: 'text', text: block.text, raw });
          break;
        case 'thinking':
          // Thinking text is empty (signature only) unless the run passes `--thinking-display=summarized`.
          if (typeof block.thinking === 'string' && block.thinking.trim() !== '') {
            events.push({ type: 'reasoning', text: block.thinking, raw });
          }
          break;
        case 'redacted_thinking':
          break;
        case 'tool_use':
          events.push({
            type: 'tool_call',
            id: asString(block.id) ?? '',
            name: asString(block.name) ?? '',
            input: block.input,
            raw,
          });
          break;
        default:
          sawUnhandledBlock = true;
      }
    }
    if (sawUnhandledBlock) events.push({ type: 'unknown', raw });
    return events;
  }

  // User lines echo tool results back to the model; plain text ones are synthetic nudges such as the schema reminder.
  #onUser(raw: Record<string, unknown>): AgentEvent[] {
    const content = asRecord(raw.message)?.content;
    if (typeof content === 'string') return [];
    if (!Array.isArray(content)) return [{ type: 'unknown', raw }];
    const events: AgentEvent[] = [];
    let sawUnhandledBlock = false;
    for (const item of content) {
      const block = asRecord(item);
      if (block?.type === 'tool_result') {
        events.push({
          type: 'tool_result',
          id: asString(block.tool_use_id) ?? '',
          output: stringifyContent(block.content),
          isError: block.is_error === true,
          raw,
        });
      } else if (block?.type !== 'text') {
        sawUnhandledBlock = true;
      }
    }
    if (sawUnhandledBlock) events.push({ type: 'unknown', raw });
    return events;
  }

  #onRateLimit(raw: Record<string, unknown>): AgentEvent[] {
    const info = asRecord(raw.rate_limit_info);
    if (!info) return [{ type: 'unknown', raw }];
    const utilization: Record<string, number> = {};
    for (const [window, value] of Object.entries(asRecord(info.unifiedWindows) ?? {})) {
      const used = asNumber(asRecord(value)?.utilization);
      if (used !== undefined) utilization[window] = used;
    }
    return [
      {
        type: 'rate_limit',
        info: { status: asString(info.status) ?? 'unknown', resetsAt: asNumber(info.resetsAt), utilization },
        raw,
      },
    ];
  }

  #onResult(raw: Record<string, unknown>): AgentEvent[] {
    // is_error carries status. Unknown nonempty subtypes/extensions remain compatible.
    const invalidField =
      typeof raw.is_error !== 'boolean'
        ? 'is_error'
        : typeof raw.subtype !== 'string' || raw.subtype.length === 0
          ? 'subtype'
          : raw.result !== undefined && typeof raw.result !== 'string'
            ? 'result'
            : undefined;
    if (invalidField) {
      this.#state = protocolFailure('claude', invalidField);
      return [{ type: 'error', error: this.#state.error, raw }];
    }
    this.#sessionId = asString(raw.session_id) ?? this.#sessionId;
    this.#text = asString(raw.result);
    if (raw.structured_output !== undefined && raw.structured_output !== null) this.#structured = raw.structured_output;

    const usage = asRecord(raw.usage);
    if (usage) {
      const fresh = asNumber(usage.input_tokens) ?? 0;
      const cacheWrite = asNumber(usage.cache_creation_input_tokens) ?? 0;
      const cacheRead = asNumber(usage.cache_read_input_tokens) ?? 0;
      this.#usage = {
        inputTokens: fresh + cacheWrite + cacheRead,
        cachedInputTokens: cacheRead,
        outputTokens: asNumber(usage.output_tokens),
        reasoningTokens: asNumber(asRecord(usage.output_tokens_details)?.thinking_tokens),
        costUsd: asNumber(raw.total_cost_usd),
      };
    }

    const events: AgentEvent[] = [];
    if (this.#usage) events.push({ type: 'usage', usage: this.#usage, raw });
    // claude retries some API errors and can still succeed; the result line, not an earlier error, decides the run.
    if (raw.is_error === false) this.#error = undefined;
    if (raw.is_error === true && !this.#error) {
      this.#error = classifyResultError(raw, this.#text ?? this.#lastAssistantText);
      events.push({ type: 'error', error: this.#error, raw });
    }
    this.#state = this.#error ? { status: 'failure', error: this.#error } : { status: 'success' };
    return events;
  }
}

// "none" means no API key is in play, i.e. the claude.ai login is billed; every other source is a key.
function describeAuth(apiKeySource: string | undefined): AuthSource | undefined {
  if (apiKeySource === undefined) return undefined;
  return apiKeySource === 'none' ? 'subscription' : 'api-key';
}

function classifyApiError(code: string, message: string): RunError {
  if (code === 'authentication_failed' || code === 'oauth_org_not_allowed')
    return { kind: 'auth', message: message || code };
  if (code === 'rate_limit') return { kind: 'rate_limit', message: message || code };
  if (code === 'model_not_found') return { kind: 'invalid_spec', message: message || code };
  return classifyMessage(message) ?? { kind: 'agent', message: message || code };
}

/** A failed result line that no assistant error explained, e.g. a missing resume session (no init line at all). */
function classifyResultError(raw: Record<string, unknown>, resultText: string): RunError {
  const subtype = asString(raw.subtype);
  const reported = Array.isArray(raw.errors) ? raw.errors.filter((item) => typeof item === 'string').join('\n') : '';
  const message = resultText || reported || `claude reported ${subtype ?? 'an error'}`;
  if (asNumber(raw.api_error_status) === 429) return { kind: 'rate_limit', message };
  if (MISSING_SESSION_PATTERN.test(reported)) return { kind: 'invalid_spec', message };
  if (subtype === 'error_max_structured_output_retries') return { kind: 'schema', message };
  return classifyMessage(message) ?? { kind: 'agent', message };
}
