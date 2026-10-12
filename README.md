<div align="center">

# Harness Bridge

**Claude Code and Codex. One interface. Your own subscriptions.**

A native Rust core for running coding agents from any application, with a separate Node.js SDK.

[Quickstart](#native-core) · [Node.js](#nodejs-library) · [Examples](examples/node) · [Protocol](docs/PROTOCOL.md) · [Reference](docs/REFERENCE.md)

</div>

The `hbridge` executable owns provider execution, subscription checks, permissions, Docker isolation,
event normalization, timeouts, and cleanup. It has no Node.js runtime dependency.
Language integrations communicate with it through a versioned JSONL protocol over standard input/output.

| Directory | Responsibility |
| --- | --- |
| `core/` | Rust library and standalone `hbridge` binary; Cargo dependencies and tests |
| `packages/node/` | Published `harness-bridge` Node.js library; process transport and JavaScript API |
| `examples/node/` | Runnable basic and Express examples that import `harness-bridge` |
| `docs/PROTOCOL.md` | Language-neutral contract for future Python, Java, and other SDKs |

Yarn workspaces manage the JavaScript packages. Cargo builds the core independently.
The Node.js SDK does not import core source files or parse provider output.

## Native core

Build/install from this repository with a Rust toolchain:

```bash
cargo install --path core --locked
hbridge --help
```

Or build a portable release executable for the current platform:

```bash
cargo build --release --manifest-path core/Cargo.toml --locked
./core/target/release/hbridge --version
```

Copy `core/target/release/hbridge` to the target machine's `PATH`. The target needs neither Rust nor Node.js.
Build separately for each operating system/architecture. macOS and Linux are supported.
Windows execution and process cleanup are currently unsupported.

Docker is the default execution environment. The provider image has its own toolchains and provider CLIs;
these are independent of the native core and the caller's programming language.

```bash
hbridge docker build
hbridge docker login codex
# hbridge docker login claude
hbridge doctor
hbridge run -a codex -C "$PWD" -f text "Summarize this repository"
```

A running Docker daemon is required for Docker runs. They never fall back to host execution.
Provider credentials and sessions persist in named Docker homes.

## CLI

```bash
# Normalized JSONL events (default).
hbridge run -a claude -C "$PWD" "Find the TODOs"

# Allow workspace edits and return the final answer.
printf '%s\n' "Fix the failing tests" | hbridge run -a codex -p edit -C "$PWD" -f text

# Structured output and session resume.
hbridge run -a codex --schema schema.json -f json "Extract the TODOs"
hbridge run -a claude --resume "$SESSION_ID" -f text "Explain your findings"

# All options as a JSON RunSpec, without language-specific flag translation.
hbridge run --spec request.json -f json

# Explicit host execution; install/sign in to the provider CLI on the host first.
hbridge run --local -a codex -C "$PWD" -f text "Summarize this repository"
```

Permissions default to `read-only`. `edit` and `full` require explicit selection.
The final `done.result` decides success; intermediate error events can describe recovered retries.
Cancellation waits for required cleanup before publishing the final result.

## Node.js library

For development, install Yarn (via [Corepack](https://yarnpkg.com/corepack)), then:

```bash
yarn install --immutable
yarn build
```

In another project, build this checkout and install the SDK directory:

```bash
npm install /absolute/path/to/harness-bridge/packages/node
```

Set `HBRIDGE_BIN` to the native executable, or pass its path to `createClient()`:

```ts
import { createClient, isSuccessfulResult } from 'harness-bridge';

const bridge = createClient({ bin: '/absolute/path/to/hbridge' });
const job = bridge.run({
  harness: 'codex',
  prompt: 'Review this repository and suggest improvements',
  cwd: process.cwd(),
  permission: 'read-only',
  timeoutMs: 5 * 60_000,
});

for await (const event of job) console.log(event.type);
const result = await job.result;
if (isSuccessfulResult(result)) console.log(result.text);
else console.error(result.error?.message ?? result.cleanupIssues?.[0]?.message);
```

`run()`, `runToCompletion()`, and `createPool()` also work directly after setting `HBRIDGE_BIN`
(or installing `hbridge` on `PATH`). `job.abort()` and `RunSpec.signal` cancel through the protocol.
`runToCompletion()` parses the provider stream in the core without retaining progress events.
Node.js 22.18+ is needed only for this SDK and examples.

## Node.js examples

[examples/node](examples/node/README.md) includes a basic streaming script and an Express HTTP service.
Both import the actual `harness-bridge` workspace package.

```bash
export HBRIDGE_BIN="$PWD/core/target/debug/hbridge"
yarn workspace @harness-bridge/node-examples basic
yarn workspace @harness-bridge/node-examples express
```

The Express service listens on localhost, accepts a prompt at `POST /run`, uses a fixed server-owned
workspace with read-only permissions, limits concurrency, and cancels disconnected requests.

## Other languages

Launch `hbridge rpc` as a subprocess and exchange UTF-8 JSON lines. Each request has a protocol version,
id, method, and parameters; events carry the matching request id. See [the complete protocol](docs/PROTOCOL.md),
including a working Python standard-library example. Future language SDKs can live beside `packages/node`.
No HTTP daemon or language runtime is required by the core.

## Configuration and worktrees

Profiles live in `~/.config/llm-bridge/config.json` (or `$XDG_CONFIG_HOME/llm-bridge/config.json`), with an
optional explicit file layered on top. Repository-local config is never loaded automatically.

```bash
hbridge profiles
hbridge run --profile reviewer -f text "Review the changes"
hbridge worktree add "$PWD" --name task-42
hbridge worktree ls "$PWD"
```

Use the returned worktree path as `cwd`. See [the reference](docs/REFERENCE.md) for authentication,
Docker homes, permissions, configuration, and cleanup behavior.

## Development

Read [AGENTS.md](AGENTS.md) for architecture boundaries, clean code conventions, and required checks.

```bash
# Core only: no JavaScript tooling.
cargo test --manifest-path core/Cargo.toml --locked

# Entire monorepo.
yarn install --immutable
yarn verify

# Optional Docker mount enforcement check (no provider credentials/quota).
docker build -t hbridge-test-provider -f core/tests/docker-fixture/Dockerfile .
HBRIDGE_TEST_DOCKER_IMAGE=hbridge-test-provider yarn test:docker
```

Tests cover native execution, recorded provider protocols, language-neutral RPC, SDK transport/cancellation,
packed-package consumers, and the Express endpoint. CI builds and tests the Rust core on macOS/Linux,
and the SDK on Node 22.18/24.

**Migration from 0.2:** install/build the core separately; install the Node library from `packages/node` instead
of the repository root. The npm package name and primary `run`/pool/result API stay the same. The `hbridge`
command now comes from the native core, rather than the npm package. Internal TypeScript adapter contracts
are replaced by the documented process protocol. Custom consumers should use that protocol.

Licensed under the [MIT License](LICENSE).
