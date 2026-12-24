# Harness Bridge reference

[Back to README](../README.md) · [Process protocol](PROTOCOL.md) · [Node.js SDK](../packages/node/README.md)

## Requirements

The native `hbridge` core supports macOS and Linux and does not require Node.js or Rust at runtime.
Building it requires Rust/Cargo. The Node.js SDK requires Node 22.18+; Yarn manages the JavaScript workspaces.
Docker runs require a running Docker daemon and an agent image built with `hbridge docker build`.
Explicit host runs require installed, authenticated Claude Code or Codex CLIs.

```bash
cargo install --path core --locked
hbridge docker build
hbridge docker login codex
hbridge doctor
```

Docker is the default. Missing images or unavailable Docker fail without host fallback.
Provider versions in [the embedded Dockerfile](../core/docker/Dockerfile) match the captured fixture versions.

## CLI

| Option | Meaning |
| --- | --- |
| `-a, --harness` | `claude` or `codex` |
| `-P, --profile` | Named configuration profile |
| `-m, --model` | Provider model ID or alias |
| `-e, --effort` | `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; minimal maps to low |
| `-p, --permission` | `read-only` (default), `edit`, or `full` |
| `-C, --cwd`, `--add-dir` | Workspace and extra accessible directories |
| `--attach-image` | Image attached to the prompt (repeatable, at most 10); `--image` selects the Docker image instead |
| `-s, --system` | Appended instructions, at most 100 KiB |
| `-r, --resume` | Earlier session UUID |
| `--schema` | JSON Schema filename or inline object |
| `--ephemeral` | Disable session persistence; conflicts with resume |
| `-t, --timeout` | `90s`, `10m`, `1h`, or milliseconds with `ms`; bare numbers mean seconds |
| `--env KEY=VALUE` | Extra provider environment variable (repeatable) |
| `--allow-api-keys` | Enable API credentials and disable default subscription requirement |
| `-f, --format` | `jsonl` events (default), `json` final result, or `text` final answer |
| `--raw` | Preserve original provider records in CLI JSONL events |
| `--config` | Explicit config layered over the user config |
| `--spec` | Complete RunSpec JSON filename or `-` for stdin; conflicts with run/profile overrides |
| `--local` | Explicit host execution; conflicts with Docker/home/image selectors |
| `--docker`, `--home`, `--image` | Select/customize Docker; override a local profile |
| `-- <args>` | Trusted provider arguments |

The prompt comes from positional arguments or stdin; pipe prompts starting with `-`.
Run `hbridge run --help` for all flags and `hbridge rpc` for language-neutral integration.

Exit codes: 0 success, 1 execution/cleanup failure, 2 usage/spec/config error, 3 auth/billing,
4 rate limited, 124 timeout, 130 aborted. JSONL runs emit exactly one final `done` while the output channel
is usable. Broken or blocked output may be discarded during cancellation so cleanup can complete.

## Events

Normalized types are `start`, `text`, `reasoning`, `tool_call`, `tool_result`, `usage`, `rate_limit`,
`error`, `unknown`, and `done`. Only `done.result` is authoritative: provider error events may be recovered retries.
Raw provider records are preserved by the SDK and RPC; the CLI includes them with `--raw`.

Final results contain `harness`, `ok`, `text`, `exitCode`, `signal`, `durationMs`, and a bounded `stderr` tail;
optional fields include `sessionId`, `structured`, `usage`, `error`, and `cleanupIssues`.
An execution error and required cleanup issues are independent. Cleanup failure makes `ok` false even if
execution succeeded. `isSuccessfulResult()` narrows a clean successful result in Node.js.
Usage is provider-reported: Claude run totals and Codex resumed-session totals have different scopes.
Missing usage and successful empty text are supported.

Provider records have a 4 MiB UTF-8 byte limit (`maxRecordBytes`). Final accumulated results may be larger.
Streaming delivery and Node replay use finite byte budgets; consume events promptly or use `runToCompletion()`.
That method parses the entire provider stream with no retained progress events.

## Subscription policy and API opt-in

`allowApiKeys` defaults to false. `requireSubscription` independently defaults to `!allowApiKeys`.
Before launching an agent, the core asks Claude `auth status --json` or Codex `login status` in the selected
environment. Subscription execution requires a Claude.ai/ChatGPT login or a verified Claude setup token.
Successful login checks are cached for 60 seconds, up to 256 invocation identities per core process.

The child environment removes these provider credentials/endpoints unless API keys are explicitly allowed:
`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, `CODEX_API_KEY`.
Provider keys in explicit `env` are also removed, and required subscription runs unset them inside containers.
Git redirection and inherited parent-agent variables are sanitized.

While a subscription is required, Claude loads user settings only and rejects `extraArgs` settings/credential
switches; Codex pins `model_provider="openai"`. A Claude init record indicating API billing stops the run.
Never pass untrusted data to `extraArgs`, `dockerArgs`, environment or management methods.

`doctor()` defaults to Docker; `doctor(undefined, false)` checks host providers. Diagnostics read login state
freshly, check required CLI flags, and report missing flags separately from failed help probes.
An API login may be logged in while being ineligible for subscription execution.

## Permission levels

| Level | Claude on host | Codex on host | Docker |
| --- | --- | --- | --- |
| `read-only` | Limited tool allowlist, writers denied, no MCP servers | Native read-only sandbox | Workspace mounts read-only |
| `edit` | `acceptEdits` | Workspace-write plus run scratch | Workspace mounts read-write |
| `full` | Bypass permission prompts | Bypass sandbox/approvals | Remains contained by Docker mounts |

Host execution relies on provider controls and is not an independent filesystem boundary.
Claude host read-only can still run Bash allowed by user settings; Codex can load configured MCP servers.
Docker mounts enforce filesystem access independently of those controls. Docker bypasses Codex's native
sandbox because nested namespaces are unavailable in the unprivileged container.

## Docker sandbox

Each run gets a fresh container, created first and started attached second. It is removed after completion,
abort, or timeout. A named home (`llmb-home-<name>`) stores logins and sessions at `/home/node`.
Host paths are mounted at matching absolute container paths, including schema scratch files and shared Git
metadata for linked worktrees. Runs use local images (`--pull=never`).

```bash
hbridge docker login codex --home coder
hbridge run --home coder -a codex -p edit -C "$PWD" "Make the tests pass"
hbridge docker gc
```

Workspace/addDirs modes follow the requested permission. `sandbox.mounts` are explicit writable mounts.
Attached `images` are mounted read-only at their host path.
Nested mounts retain the nearest ancestor's access mode. Read-only Git overlays protect exposed config files,
hooks and linked metadata redirects from modification while ordinary files, indexes and objects remain writable.
Config includes, exposed additional config sources, symlinked protected paths/hooks, conflicting writable mounts,
and privilege/mount overrides where Git protection is needed are rejected. Nested repositories/submodules need
separate workspace paths. Concurrent hostile host path replacement is outside the guarantee.

Docker options are `kind`, `image`, `home`, `network`, `cpus`, `memory`, `mounts`, and `dockerArgs`.
The Docker recipe is embedded in the binary, so `hbridge docker build` works outside the repository.

## Cancellation and cleanup

`job.abort()` and `RunSpec.signal` send protocol cancellation. Closing a core RPC session or sending SIGINT/SIGTERM
also cancels its owned runs. Results are published after required cleanup. Host process groups and observed
escaped descendants are terminated; failed process inspection appears in the stderr diagnostics.
A child started and orphaned between inspection samples may escape tracking; container removal terminates all
container processes.

Run timeouts are stop deadlines, not final-publication deadlines. An in-flight Docker create has up to 60 seconds
to settle before removing the reserved container name; removals/probes retry within a 20-second budget, with up to
three attempts, and scratch cleanup has a 5-second budget. A slow daemon can therefore delay the final result.
The Node SDK allows 120 seconds for cancellation/transport shutdown by default.
SIGKILL cannot run cleanup; orphan containers can be collected later with `hbridge docker gc`.

## Worktrees

Managed worktrees live under `$XDG_DATA_HOME/llm-bridge/worktrees` (default `~/.local/share/...`), keyed by shared
repository identity. Existing managed branches can be reused. Removal refuses unmanaged worktrees, uncommitted
changes, and requested deletion of unmerged branches unless force is explicit. Pruning unlinks symlinks rather
than following them and refuses ambiguous ownership or symlinked managed roots.

## Library

Install the SDK from `packages/node` and the native core separately. Use `createClient({bin})`, `HBRIDGE_BIN`, or
`hbridge` on PATH. The npm package no longer installs the CLI.
`RunSpec.bin` selects a local provider executable; client `bin` selects the bridge core.

Public APIs include `run`, `runToCompletion`, `createPool`, `createClient`, result/event types,
`doctor`/`doctorDocker`, configuration helpers, worktree helpers, and Docker orphan collection.
Internal provider adapter/parser types from the former TypeScript core are no longer exported.
The [SDK definitions](../packages/node/src/types.ts) and [protocol](PROTOCOL.md) document the two boundaries.

An AgentRun supports one event iterator. Iterator return discards replay storage without aborting execution.
Late iteration replays stored events within the 8 MiB default `eventBufferBytes` budget. Overflow cancels the run
and reserves final control events so the result remains available. Pools limit total and per-provider concurrency,
snapshot queued inputs, and cancel queued jobs before spawning a core process. Relative paths use the caller's
submission directory; config-file paths use that file's directory.

`ClientOptions.corePool` enables reusable native workers with bounded concurrency and waiting count/bytes.
`client.close()` cancels owned native operations and awaits process exit. `pool.runToCompletion()` schedules
result-only execution without progress retention. See [production services](PRODUCTION.md) for ownership,
timeouts, limits, Kubernetes shutdown, and a repeatable benchmark.

## Configuration

Profiles come from `~/.config/llm-bridge/config.json` (`$XDG_CONFIG_HOME`) and an optional explicit `--config` or
`LLMB_CONFIG` file. Repository-local files are never loaded automatically. Explicit files must exist.
Defaults, selected profile, and caller overrides layer in that order; `env` maps merge by key.

```json
{
  "defaults": { "timeoutMs": 1800000 },
  "profiles": {
    "reviewer": { "harness": "claude", "permission": "read-only" },
    "coder": { "harness": "codex", "effort": "high", "permission": "edit", "sandbox": { "kind": "docker", "home": "coder" } },
    "local-reviewer": { "harness": "codex", "sandbox": false }
  }
}
```

Path-like bin, cwd, addDirs, images, sandbox mounts and schema filenames resolve relative to their config file.
Unknown profile/sandbox keys and wrong field types are errors; partial profiles may omit fields filled later.
Complete runs require a provider and nonempty prompt and reject simultaneous resume/ephemeral settings.

## Development

```bash
cargo test --manifest-path core/Cargo.toml --locked  # independent core

yarn install --immutable
yarn verify                                       # entire monorepo
yarn test:docker                                  # optional Docker fixture image
```

Recorded fixtures under `core/tests/fixtures/providers` cover Claude 2.1.296 and Codex 0.162.0.
Read [their sanitization notes](../core/tests/fixtures/providers/README.md) before adding recordings.
Tests use local fixtures and consume no provider quota. Native process lifecycle checks require process inspection;
Express tests require a localhost listener. Docker tests require the credential-free fixture image described
in `core/tests/docker-fixture/Dockerfile`. CI checks macOS/Linux Rust builds and Node 22.18/24 SDK consumers.

## Limitations

Provider behavior can change independently of the protocol. Recorded fixtures establish known behavior;
`doctor` checks installed capabilities. Codex structured output requires strict JSON schemas server-side.
Claude reasoning needs `--thinking-display=summarized` via trusted extraArgs. Windows is currently unsupported.
EOF and SIGINT/SIGTERM permit cleanup; an unhandled host application SIGKILL does not.
