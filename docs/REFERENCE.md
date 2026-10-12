# Harness Bridge — reference

[← Back to README](../README.md)

This reference covers CLI flags, events, subscription checks, permissions, Docker, worktrees, and library behavior.

- [Requirements](#requirements)
- [CLI and events](#cli)
- [Subscription policy and API opt-in](#subscription-policy-and-api-opt-in)
- [Permission levels](#permission-levels)
- [Docker sandbox](#docker-sandbox)
- [Worktrees](#worktrees)
- [Library](#library)
- [Configuration](#configuration)
- [Limitations](#limitations)
- [Development](#development)

One interface for running **Claude Code** (`claude`) and **Codex** (`codex`) headlessly from other programs, billed to
your own **subscriptions** (claude.ai, ChatGPT) by default, with API-key execution available as an explicit opt-in.

- A CLI that prints one normalized JSON event per line, so any language can drive it.
- A TypeScript library with the same runs as async iterables, plus a concurrency pool.
- Docker execution by default, with explicit local execution when wanted, and git worktrees that keep parallel
  agents off each other's files.

## Requirements

- Node.js ≥ 22.18 (runs TypeScript natively; no runtime dependencies)
- A POSIX system such as macOS or Linux; Windows is unsupported
- A running Docker daemon for default execution
- An agent image built with `hbridge docker build` and a subscription login inside its Docker home

```bash
npm ci && npm link            # from the cloned repository; builds dist/ and puts `hbridge` on PATH
hbridge docker build         # includes claude and codex; no host provider installation required
hbridge docker login codex   # or: hbridge docker login claude
hbridge doctor               # Docker/image checks, provider versions, and subscription login status
```

Default runs need no host provider installation or login. The image build uses the Dockerfile's pinned provider
versions without probing host provider CLIs. Build and login happen explicitly before running agents; a missing
image or unavailable Docker fails without falling back to the host. The default image is built locally, never
pulled during a run.

For optional host execution, install and log in to `claude` and/or `codex` on the host (`claude auth login`,
`codex login`), then use `hbridge doctor --local` and `hbridge run --local ...`.
The library's `doctor()` also defaults to Docker diagnostics. Pass `false` as its second argument for host
diagnostics: `doctor(undefined, false)` or `doctor(['claude'], false)`. A Docker sandbox object as the second
argument selects its home/image; `doctorDocker()` remains available as an explicit Docker utility.
The CLI's `hbridge doctor` defaults to Docker diagnostics, with `--home` and `--image` selecting its environment.
Docker diagnostics inspect the image's providers without probing host provider binaries.

Host and Docker diagnostics use the same provider status interpretation and required-flag
checks. Diagnostics always read fresh login status rather than the run cache. A stored
API login can report `loggedIn: true` while a problem explains why it is ineligible for
subscription execution. Failed help probes appear in `unverifiedCapabilities` and
`problems`; `missingFlags` lists only flags absent from successfully read help.

## CLI

```bash
hbridge run -a claude -m haiku "Summarise README.md"            # JSONL events on stdout
echo "Fix the failing test" | hbridge run -a codex -p edit -C ~/proj -f text
hbridge run -a claude -r "$SESSION_ID" "Now add a test for it"     # continue a session
hbridge run -a codex --schema schema.json -f json "Extract the TODOs"
hbridge profiles                                                 # profiles from the config file
```

| Option | Meaning |
|---|---|
| `-a, --harness claude\|codex` | which CLI to drive |
| `-P, --profile <name>` | preset from the config file |
| `-m, --model` | model id or alias |
| `-e, --effort` | `minimal\|low\|medium\|high\|xhigh\|max`; `minimal` is sent as `low`, the lowest both harnesses accept |
| `-p, --permission` | `read-only` (default) \| `edit` \| `full`, see below |
| `-C, --cwd`, `--add-dir` | working directory, extra directories |
| `-s, --system` | appended to the harness system prompt (at most 100 KiB) |
| `-r, --resume <id>` | session id (a UUID) from an earlier result |
| `--schema <file\|json>` | JSON Schema for a structured final answer (`result.structured`) |
| `--ephemeral` | do not persist the session |
| `-t, --timeout` | `90s`, `10m`, `1h`; covers the login check and container start too |
| `--env KEY=VALUE` | extra child variable; provider API keys are dropped unless `--allow-api-keys` |
| `--allow-api-keys` | let API keys through and skip the subscription checks |
| `-f, --format jsonl\|json\|text` | event stream, final result object, or final answer only |
| `--raw` | include each harness line as `raw` in JSONL events |
| `--config <file>` | config file layered over `~/.config/llm-bridge/config.json` |
| `--local` | explicitly run on the host; conflicts with `--docker`, `--home`, and `--image` |
| `--docker`, `--home`, `--image` | explicitly select Docker (the default), its persistent home, or its image; override a local profile |
| `-- <args>` | passed to the harness unchanged, see below |

Runs use Docker unless `--local` or a profile's `"sandbox": false` explicitly selects host execution.
There is no automatic host fallback. Explicit `--docker`, `--home`, or `--image` selects Docker even when a profile
sets `sandbox: false`.

The prompt comes from the arguments or from stdin. A prompt starting with `-` has to come from stdin.

Arguments after `--` are **trusted**: harness flags can widen permissions (claude `--dangerously-skip-permissions`,
codex `-c sandbox_workspace_write.writable_roots=...`), so never forward untrusted input there. While a subscription
is required, claude flags that load settings (`--settings`, `--setting-sources`, `--bare`) are refused, and codex's
`model_provider` is pinned after them.

Exit codes: `0` ok, `1` agent/harness failure, `2` bad usage or spec, `3` auth or billing, `4` rate limited,
`124` timeout, `130` aborted. Usage and config errors print to stderr only; once a run starts, JSONL output always
ends with `done`.

### Events

Every line is one `AgentEvent`:

```jsonc
{"type":"start","harness":"claude","sessionId":"…","model":"example-model","auth":"subscription"}
{"type":"text","text":"…"}
{"type":"reasoning","text":"…"}
{"type":"tool_call","id":"…","name":"Bash","input":{"command":"ls"}}
{"type":"tool_result","id":"…","output":"…","isError":false}
{"type":"usage","usage":{"inputTokens":27503,"outputTokens":5,"costUsd":0.003}}
{"type":"rate_limit","info":{"status":"allowed","resetsAt":1791725400,"utilization":{"five_hour":0.09}}}
{"type":"error","error":{"kind":"rate_limit","message":"…"}}
{"type":"unknown","raw":{…}}
{"type":"done","result":{"ok":true,"text":"…","sessionId":"…","usage":{…},"exitCode":0,"durationMs":4177,…}}
```

- `done` is always last and appears exactly once, after required cleanup attempts. Awaiting `result` returns
  that same outcome; `durationMs` includes cleanup. Container removal retries share a bounded 20-second budget.
- The execution deadline starts before preparation and excludes pool queue time. Expiry stops further launch
  work; a leader that has already exited keeps its outcome while output drains. It is a stop deadline:
  final publication can follow by up to **87 seconds of bounded phase waits** (60 seconds for an in-flight
  container create to settle, one 20-second container removal/retry/probe budget, and 5 seconds for scratch
  cleanup, plus up to 1 second each for create/removal CLI pipe draining). Each host filesystem
  preparation operation has a 30-second limit. Process cancellation uses
  3 seconds of termination grace, up to three 5-second inspection calls, and 1 second of output drain;
  that path plus cleanup is smaller than the 87-second create path. These limits assume a responsive
  event loop and OS; synchronous host/Git/adapter work and scheduling stalls can delay deadline delivery.
  Elapsed-time checks still prevent launching after delayed preparation. An unresolved scratch allocation
  is reported in cleanup diagnostics, with late removal attempted if it eventually completes.
- Execution errors remain in `error`. Required cleanup failures add `cleanupIssues`, an array of
  `{resource: "container" | "scratch", name, message}`, and make `ok` false even when execution succeeded.
  CLI success requires both successful execution and cleanup; existing execution error exit codes retain precedence.
  Successful cleanup leaves `cleanupIssues` absent. Failed containers stay eligible for later cleanup.
- Events parsed from harness output carry its original JSON in `raw` (library: always; CLI: with `--raw`). Errors the
  bridge raises itself (timeout, aborted, billing, invalid_spec, spawn) have none.
- Tool names and inputs are the harness's own: claude `Bash`, `Read`, `Write`…; codex `shell`, `apply_patch`,
  `<server>.<tool>`, `web_search`.
- claude only: `start.auth`, `usage.costUsd` (an API-price estimate; a subscription run is not billed it) and
  `rate_limit` (subscription quota). codex's `start.model` echoes the requested model, and its `usage` on a resumed
  session counts the whole session.

## Subscription policy and API opt-in

While a subscription is required (the default):

- Before spawning, every run asks the harness how it is logged in (`claude auth status`, `codex login status`; inside
  the sandbox, in the run's home volume). It refuses with kind `billing` for an API key or a third-party provider, with
  `auth` when the harness is not logged in or the check fails, and with `spawn` when the check cannot run at all.
  Accepted: a claude.ai or ChatGPT login, or a `claude setup-token` token in `CLAUDE_CODE_OAUTH_TOKEN`. Successful
  checks are cached for a minute, with at most 256 invocation identities retained per process.
  Expired entries are removed on access; capacity evicts the oldest successful check first.
  Stored login changes are observed after expiry or eviction; failed checks are never cached.
- Provider keys and endpoints (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `OPENAI_API_KEY`,
  `OPENAI_BASE_URL`, `CODEX_API_KEY`) are removed from the child environment, including ones passed through `env`,
  and unset inside containers whatever the image sets.
- claude loads only the user's own settings (`--setting-sources user`), so a repository's `.claude/settings*.json`
  cannot switch the provider, add a token or run hooks. codex runs with `model_provider="openai"`, the provider that
  uses the ChatGPT login.
- claude's `init` line is checked too. It is a last resort: when it shows an API key, the run is stopped after at most
  one request.

`allowApiKeys: true` (`--allow-api-keys`) turns all of this off; `requireSubscription: true` turns it back on.

Never pass `-c forced_login_method="chatgpt"` to codex while an API key is in its environment: codex deletes its stored
login when it sees the conflict.

## Permission levels

| Level | claude on the host | codex on the host | claude in Docker | codex in Docker |
|---|---|---|---|---|
| `read-only` | `dontAsk`; tools limited to `Read, Bash, WebFetch, WebSearch`; writers denied; no MCP servers | `-s read-only` | as on the host, and the workspace is mounted read-only | no codex sandbox; the workspace is mounted read-only |
| `edit` | `acceptEdits`: file edits and simple file commands (`touch`, `mkdir`, `rm`) in the workspace; other commands and writes outside it are denied | `-s workspace-write`; writable roots are the workspace and a per-run `TMPDIR` | `bypassPermissions`; the workspace is mounted read-write | no codex sandbox; the workspace is mounted read-write |
| `full` | `bypassPermissions` | no sandbox, no approvals | `bypassPermissions` | no codex sandbox |

- Explicit local runs (`--local` / `sandbox: false`) are not isolated: an agent with `edit` or `full` can change anything the workspace's files can reach,
  including the repository's `.git` (hooks run on your next git command).
- On the host, `read-only` claude still runs Bash commands your own settings allow-list, and `read-only` codex still
  starts the MCP servers from your codex config. Use the Docker sandbox to enforce workspace access through mounts.
- codex's own sandbox cannot start inside an unprivileged container, so in Docker the mounts are the only boundary
  and the agent can run any command inside the container.

## Docker sandbox

Docker is the default for CLI and library runs. Build the image and sign in before the first run.
`--docker` remains an explicit selector; `--home` and `--image` also select Docker. Docker failures and missing
images never trigger host execution.

```bash
hbridge docker build                 # builds llmb-agent with the Dockerfile's pinned provider versions
hbridge docker login claude          # one-time, interactive; stored in the "default" home volume
hbridge docker login codex           # device-code login
hbridge doctor
hbridge run -a codex -p edit -C ~/proj "Make the tests pass"
```

- Each run is a fresh container, created and then started attached, removed when it ends. Aborts and timeouts remove
  it too. If the bridge itself is SIGKILLed, `hbridge docker gc` removes containers whose owning process is gone.
- Host paths (`cwd`, `--add-dir`, the run's scratch dir, and the main repository's `.git` for a linked worktree) are
  mounted at the **same absolute paths**, so session files and harness arguments need no translation.
- Generated bind mounts preserve nested access rules: a child is omitted only when its nearest effective ancestor
  has the same permissions. Ordinary requests for the same normalized target use the more permissive mode, so
  `sandbox.mounts` can make an identical read-only workspace target writable. Mandatory read-only Git mounts reject
  writable requests at the protected target or inside it; writable ancestors remain allowed.
- For repositories discovered at supplied workspace paths, Git reports the common/private metadata and effective
  hooks location. Ordinary and linked worktrees support default hooks and relative/absolute `core.hooksPath`.
  Config files (`config`, `config.worktree`), linked metadata redirect files, the linked `.git` pointer and the
  effective hooks directory receive read-only overlays wherever exposed by writable mounts. Missing exposed hooks
  directories and empty worktree config files are prepared on the host before launch. Git indexes/objects and
  ordinary workspace files remain writable. Linked worktrees expose their shared Git metadata for Git operations.
  Hooks outside the supplied mounts are neither created nor exposed just for protection.
- This is a narrow Git paths guarantee, not protection for every file the host might execute. Nested repositories
  and submodules are not automatically discovered; supply their workspace paths separately. Config includes,
  symlinked repository/metadata/config/hooks paths (including symlinks inside hooks), exposed additional config
  sources and conflicting writable overrides are rejected. Raw `dockerArgs` mount, device, capability and privilege
  overrides are rejected when protective overlays are needed. Concurrent host path/config replacement is outside
  the guarantee. Existing hook programs remain executable; other files such as `.gitattributes` and tool-specific
  project configuration remain writable. Do not treat this as a general defense against host code execution.
- A **home** (`--home <name>`, Docker volume `llmb-home-<name>`) holds the container user's logins, settings and
  sessions, and is writable at every permission level. Runs sharing a home can resume each other's sessions; separate
  homes are separate identities.
- Only named variables enter the container (`env` keys, `CLAUDE_CODE_OAUTH_TOKEN`, and API keys when allowed), passed
  by name so values never appear in `docker` arguments.
- Without `cwd` the agent works in an empty per-run scratch directory.
- The network is Docker's default; the agent needs it to reach its model API.
- The image is never pulled from a registry. Project toolchains go in an image built `FROM llmb-agent`, selected with
  `--image` or a profile's `sandbox.image`.

Docker isolates agents from the host, not from each other: two containers writing the same directory still collide.
Give each parallel task its own worktree.

## Worktrees

```bash
hbridge worktree add ~/proj --name card-42        # → {"path": "...", "branch": "llmb/card-42/<timestamp>", ...}
hbridge worktree add ~/proj --branch feature/x    # reuses the Harness Bridge-managed worktree if the branch already has one
hbridge worktree ls ~/proj
hbridge worktree rm ~/proj "$WORKTREE_PATH" --delete-branch # refuses uncommitted changes or unmerged commits without --force
hbridge worktree prune ~/proj
```

Worktrees live outside the repository, under `$XDG_DATA_HOME/llm-bridge/worktrees/<repo>-<hash>/` (default
`~/.local/share`), one directory per branch. The hash uses the canonical shared Git directory, so main,
linked and symlinked checkouts share one managed root. Listing preserves spaces and newlines in checkout paths.
A branch already checked out somewhere Harness Bridge does not manage is refused. Bare repositories are unsupported;
these operations require a working checkout.

Existing roots hashed from checkout paths remain recognized while their source checkout is still registered.
Registered legacy worktrees are reused and removed in place; new worktrees use the canonical root. No automatic
migration moves worktrees. Legacy roots whose source checkout vanished or moved cannot be proven owned and
remain unmanaged and untouched; recover them explicitly with Git. A recognized root containing a checkout
from another repository or an unreadable Git ownership marker causes an ambiguous-ownership error before
managed reuse, creation, removal or filesystem pruning.

Pruning removes unregistered direct entries under the canonical and recognized legacy managed roots, including ordinary stale directories and
symlinks. It unlinks a symlink itself without deleting its target and preserves registered worktrees. A missing
root produces no removals; permission and other filesystem errors are reported, and a symlinked root is refused.
This cleanup assumes the managed directory is trusted: it does not use ownership manifests or protect against
concurrent hostile replacement of the root, its ancestors, or entries during deletion.

## Library

`run()`, `runToCompletion()`, and `pool.run()` use `{ kind: 'docker' }` when `sandbox` is omitted.
Customize Docker with `sandbox: { kind: 'docker', home: 'coder', image: 'my-agent' }`.
Use `sandbox: false` to explicitly execute the installed host CLI.
Prepare the image and its login first with the CLI's Docker commands. There is no automatic host fallback.

**Migration:** omitting `sandbox` previously selected host execution. Existing applications that intentionally
need the host must now pass `sandbox: false`; otherwise, build the image and log in inside Docker.
CLI callers make the equivalent choice with `--local`.

```ts
import { run, createPool, createWorktree } from 'harness-bridge';

const agentRun = run({ harness: 'claude', prompt: 'List the TODOs', cwd: '/repo', model: 'haiku' });
for await (const event of agentRun) console.log(event.type);
const result = await agentRun.result; // never rejects; result.ok / result.error.kind

const pool = createPool({ concurrency: 4, perHarness: { claude: 2 } });
const tree = await createWorktree('/repo', { name: 'card-42' });
const card = pool.run({
  harness: 'codex',
  prompt: 'Implement card 42',
  cwd: tree.path,
  permission: 'edit',
  sandbox: { kind: 'docker', home: 'default' },
  timeoutMs: 30 * 60_000,
});
card.abort(); // requests cancellation and resource cleanup
```

Since **0.2.0**, `run()` retains unread events within a finite **8 MiB** default replay budget,
including when awaiting only `result`. Set `eventBufferBytes` to another positive safe integer in
bytes (also supported in profiles). Accounting uses the UTF-8 size of each event's JSON, including
`raw`; reading an event releases its budget. Late iteration replays every retained event in order.
If an unread event would exceed the budget, execution is stopped with `event_overflow`, followed
by bounded cleanup. Events already queued remain available, followed by one overflow diagnostic
and the final `done` event. Those two control events are reserved outside the replay budget, so
`result` always remains available. Existing primary errors and cleanup diagnostics are preserved.
This is a behavior change from 0.1's unlimited replay; raise the finite budget for large transcripts
or consume events promptly. The final answer and other result fields can independently be large.

Protocol records also have a finite **4 MiB** UTF-8 limit, excluding line delimiters, enforced
before an unterminated line can grow beyond that limit. Set `maxRecordBytes` to another positive
safe integer (also supported in profiles). Oversized output stops the child and returns an
`agent` error naming the limit, including in result-only execution. The default covers captured
fixtures, substantial multibyte payloads, and an echoed 1 MiB prompt. This is another 0.2.0
behavior change from unlimited line buffering.

CLI JSONL streaming waits for stdout to drain after each write. A slow reader can fill the finite
replay budget and cause `event_overflow`; it cannot create an unlimited secondary write queue.
Closing the output pipe cancels the run. Interrupting while output is blocked releases the wait
and completes resource cleanup before exit; pending output may be discarded in that case.

Each run permits one event iterator, with one pending `next()` at a time. Breaking out of
`for await` or calling the iterator's `return()` releases queued events and disables further
retention; execution, parsing, billing checks and result tracking continue. Call `abort()` to stop
the agent. A second iterator is rejected, including after the first iterator closes.

Use `runToCompletion(spec)`
when you only need the result: it parses all protocol output and enforces the same billing, cancellation,
and cleanup policies without retaining intermediate events. The final answer and usage are still retained.
A long-lived host should handle `SIGINT`/`SIGTERM`
itself (abort its runs, then exit): the cleanup hook runs on `process.exit`, not when the process dies from an
unhandled signal.

The supported ESM import is the package root, `harness-bridge`; source/subpath imports are internal. Existing root
exports are retained for compatibility. Exported parser/adapter interfaces describe implementation contracts;
there is no public adapter registration API. The public TypeScript definitions are available in [src/types.ts](../src/types.ts).

Version 0.2.0 adds `SuccessfulRunResult`, `FailedRunResult`, and `isSuccessfulResult(result)`
for narrowing while preserving the existing assignable `RunResult` interface and Adapter signatures:

```ts
import { isSuccessfulResult, type RunResult } from 'harness-bridge';
function display(result: RunResult) {
  if (isSuccessfulResult(result)) return result.text; // ok: true; error and cleanupIssues absent
  return result.error?.message ?? result.cleanupIssues?.[0]?.message ?? 'Run failed';
}
```

Provider `error` events can describe recovered retries. Final success/failure comes from `done.result`,
which follows bounded cleanup attempts; execution can succeed but cleanup fail with `ok: false` and
only `cleanupIssues`. Usage is optional, provider-reported accounting: Claude reports run totals,
while Codex resumed totals include earlier turns. Missing usage does not turn a valid completion into
failure. Successful empty text is supported (a requested schema still needs valid structured output).

Protocol hardening in 0.2.0 validates Claude terminal `is_error` as a boolean and `subtype` as a
nonempty string, and any provided `result` as text. Claude's captured `subtype: "success"` with
`is_error: true` is a valid failure; the boolean controls status. Codex `turn.failed` requires an
error object with a string message; `turn.completed` needs no accounting fields. Unknown optional
extensions remain accepted, and unknown records remain `unknown` events. Unexpected parser exceptions
produce useful `agent` diagnostics and preserve raw records/partial outcomes where available.

## Configuration

Profiles are read from `~/.config/llm-bridge/config.json` (`$XDG_CONFIG_HOME`) and from a file named with `--config`
or `LLMB_CONFIG`. Nothing is read from the working directory, so a repository cannot change how agents run.

```json
{
  "defaults": { "timeoutMs": 1800000 },
  "profiles": {
    "reviewer": { "harness": "claude", "model": "opus", "permission": "read-only", "systemPrompt": "Review only; do not edit." },
    "coder": { "harness": "codex", "effort": "high", "permission": "edit", "sandbox": { "kind": "docker", "home": "coder" } },
    "local-reviewer": { "harness": "codex", "permission": "read-only", "sandbox": false }
  }
}
```

An omitted `sandbox` uses Docker. `"sandbox": false` explicitly opts a profile into host execution;
`--local` selects the host, while `--docker`, `--home`, or `--image` selects Docker over a local profile.

`cwd`, `addDirs`, `sandbox.mounts`, a `schema` path and a path-like `bin` resolve against the config file's directory.
Unknown keys (including inside `sandbox`) and wrong types are errors.

## Limitations

- claude prints reasoning text only with `-- --thinking-display=summarized`.
- `structured` is the harness's parsed answer: claude validates it against the schema, codex enforces strict schemas
  server-side (every object needs `"additionalProperties": false` and all properties `required`).
- When a run ends, the processes it started are killed, including background jobs that left its process group. They
  are found by polling `ps` every second, so on the host a job started and orphaned within that second can survive.
  If inspection is denied or fails, process-group termination still works but escaped descendants may survive.
  `RunResult.stderr` includes deduplicated `[llmb] Descendant tracking degraded` diagnostics and a recovery message
  if inspection becomes available again; these share the bounded stderr tail budget with the child's output.
  In Docker the container takes everything with it. POSIX only; Windows is not supported.
- On the host that includes shared helpers an agent happens to start, such as a `gpg-agent` for a signed commit or an
  ssh ControlMaster; your other shells lose them when the run ends.
- Host claude still loads `CLAUDE.md` files and your own hooks from `~/.claude/settings.json`.

## Development

```bash
npm test            # unit tests: fixture-driven parsers, a fake harness for the runner, pool, config, CLI
npm run test:live   # small live suites against the real CLIs (uses subscription quota)
npm run verify      # lint, formatting, types, build, all unit tests and packed consumers
npm run format      # apply mechanical formatting separately from behavioral changes
npm run typecheck
npm run test:package # packed ESM/declaration consumer and CLI smoke check; no provider calls
```

CI runs lint, formatting, typecheck, build, ordinary tests, and the packed consumer check on Node 22.18.0 and 24.x. Live suites are
invoked separately and require subscription logins. Process-lifecycle tests need host process inspection (`ps`);
a restricted execution environment can expose inspection failures even when the suite passes outside it.

Fixtures under `test/fixtures/` are sanitized captures from claude 2.1.296 and codex 0.162.0.
See the [fixture notes](../test/fixtures/README.md) for provenance and sanitization details.

Docker Git enforcement fixtures run separately with `npm run test:docker`. They default to the local `llmb-agent`
image. For a provider-free base, run `docker build -t llmb-ci-base:latest -f test/docker-fixture/base.Dockerfile .`,
then `LLMB_DOCKER_FIXTURE_BASE=llmb-ci-base:latest npm run test:docker`; CI provisions this base in a separate
Docker job. Base provisioning downloads Node/Git, while the enforcement tests derive a local shell-only image
without provider calls or image pulls. The checks cover
ordinary and linked worktrees with default, relative and absolute hooks paths, denied protected writes, allowed
workspace edits and Git metadata reads, plus running-container cleanup, confirmed absence and orphan collection.

### Container cleanup API

`collectOrphanContainers()` returns only container names whose removal Docker confirmed. Containers already
absent are successful cleanup but are omitted from this list. On partial failure it throws `DockerCleanupError`
(exported from the package) with `removed`, `alreadyAbsent`, and `failures` arrays; each failure contains
`name`, `status: "failed"`, and `message`. A daemon/listing failure is never treated as absence. `hbridge docker gc`
exits unsuccessfully on cleanup failure. Cleanup retries share a 20-second budget per container and allow up to
three removal attempts; concurrent requests for the same name share that operation. Failed resources remain
tracked for another bounded cleanup attempt when the process exits; garbage collection can retry them later.

### Input validation

Input validation is shared by configuration profiles and library runs. Profiles may omit fields
that later layers provide, but their enum values, types, sandbox options, and timeout ranges must
be valid. Complete runs additionally require a harness and nonempty prompt and reject incompatible
resume/ephemeral settings. Library relative paths (including path-like binaries) use the caller's
working directory captured at submission; config paths use their config file's directory. Path
existence is checked during run preparation. `allowApiKeys` controls credential forwarding;
`requireSubscription` independently controls login/billing checks and defaults to `!allowApiKeys`.

Captured fixtures establish parser behavior for the recorded provider versions; run the opt-in live suites to verify your installed CLIs against real providers.
