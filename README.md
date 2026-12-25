<div align="center">

<img src="docs/assets/banner.svg" alt="Local Harness Bridge: Claude Code and Codex for your local apps" width="100%">

[![CI](https://github.com/yarikleto/local-harness-bridge/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/yarikleto/local-harness-bridge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-b7410e.svg)
![Node.js 22.18+](https://img.shields.io/badge/node-22.18%2B-3c873a.svg)
![macOS and Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)

[Install](#install) · [Quick start](#quick-start) · [Node.js](#nodejs) · [Other languages](#other-languages) · [Documentation](#documentation)

</div>

Local Harness Bridge gives the scripts and applications on your own machine access to Claude Code and Codex, through the
subscription you already pay for. The agents run isolated from the rest of your machine, and both take the same request
and return the same events and result.

It is a single native executable, `hbridge`, with a typed Node.js SDK and a JSONL protocol for every other language.

## Why it exists

You are building something for yourself: a notes app that summarizes your day, a script that reviews your changes, a
small dashboard that sorts your issues. It needs an LLM, and you already pay for Claude or ChatGPT. But your app cannot
simply use that subscription:

- **The API is billed separately.** A subscription works through Claude Code and Codex, which are command-line agents, not
  an API that your code can call.
- **Starting them yourself is more work than it looks.** Each has its own options, output format, and errors, and they
  change between versions. Your app also has to handle timeouts, cancellation, and processes that keep running.
- **An agent on your machine runs as you.** A wrong command or a malicious instruction in a file can reach your other
  projects, SSH keys, and local services.
- **A forgotten API key can cost money.** If one is set in your environment, an agent may bill it instead of your
  subscription.

Local Harness Bridge solves this once for all your apps. Your app sends a prompt and gets an answer. The bridge starts the
agent in a container that sees only the directories you choose, checks that your subscription pays, and cleans up
afterwards.

## What you get

- **Made for local apps.** Call an agent from a script, a local web app, or a desktop app, in any language.
- **One interface.** The same options, events, and result shape for both providers.
- **Your subscription.** API keys are removed from the agent's environment, and API billing needs explicit opt-in.
- **Isolated by default.** Every run gets a fresh, unprivileged Docker container without access to your host's services
  or private network. If Docker is unavailable the run fails; it never moves to your host.
- **Read-only by default.** Agents can edit files only when you ask for `edit` or `full`.
- **Bounded by default.** A run stops after 60 minutes, and its container gets 4 GB of memory and 2 CPUs. You can
  change or remove [each limit](docs/REFERENCE.md#time-memory-and-cpu).
- **Cleans up after itself.** Cancellation and timeouts stop the agent and remove its container before the result arrives.
- **More than a prompt.** Structured output, session resume, parallel runs, and Git worktrees.

## What it does not do, and why

Local Harness Bridge is for one person who uses their own subscription on their own machine. Some features are missing on
purpose, because they lead to breaking the providers' rules, and **we do not want you to lose your account**:

- **No server or VPS mode.** A subscription is for your own use. Anthropic does not permit sending other people's requests
  through it and may enforce that without notice. OpenAI warns against running Codex in public environments and
  recommends API keys for automation. If your app serves other people, use the providers' APIs.
- **No rotation between subscriptions.** Switching to another account when one reaches its limit is a way around the
  limit. OpenAI's terms forbid circumventing rate limits, and it can suspend accounts for that. When you reach a limit,
  wait for the reset, buy credits or a larger plan, or allow an API key with `--allow-api-keys`.

See [acceptable use](docs/REFERENCE.md#acceptable-use) for links to the rules.

If you only want to talk to an agent in the terminal, you do not need this project: use Claude Code or Codex directly.

## Install

You need macOS or Linux, a running Docker daemon, and a Claude or ChatGPT subscription.

There are no published releases yet, so build `hbridge` from a checkout. You need access to the repository and a
[Rust toolchain](https://rustup.rs) (1.85 or newer):

```bash
git clone https://github.com/yarikleto/local-harness-bridge
cd local-harness-bridge
cargo install --path core --locked
```

This installs `hbridge` into `~/.cargo/bin`. It needs neither Rust nor Node.js at runtime.

To call agents from a Node.js application, follow [Connect a local application](docs/LOCAL_APPS.md) instead. It covers
this step too.

## Quick start

Build the agent image, then sign in from your project's directory:

```bash
hbridge docker build
hbridge docker login claude   # or: codex
hbridge doctor
```

Each project has its own login and sessions, so sign in once per project. To share one login between projects instead,
add `--home default` to `docker login`, `doctor`, and `run`; [the reference](docs/REFERENCE.md#homes) has the details.

`doctor` checks both providers, so it reports a problem for one you have not signed in to.

Then run an agent in the current directory. Without `-C`, an agent in Docker gets an empty directory instead, and files it
creates there are lost:

```bash
hbridge run -a claude -C "$PWD" -f text "Summarize this repository"
```

More things to try:

```bash
# Let the agent edit the workspace, with a deadline.
hbridge run -a codex -p edit -t 10m -C "$PWD" -f text "Fix the failing tests"

# Get an answer that matches a JSON Schema.
hbridge run -a codex -C "$PWD" --schema schema.json -f json "Extract the TODOs"

# Continue an earlier session.
hbridge run -a claude -C "$PWD" --resume "$SESSION_ID" -f text "Explain your findings"

# Give a task its own Git checkout, then pass the returned path as -C.
hbridge worktree add "$PWD" --name task-42
```

In Docker, `.git` is read-only even for `edit` and `full`. Add `--allow-commits` to let the agent commit: it works on a
private copy of the Git directory, and hbridge checks and imports the new commits after the run. The
[reference](docs/REFERENCE.md#commits) explains what is imported.

Without `-f`, `run` streams one JSON event per line. The last event, `done`, carries the result that decides success.

## Permissions

| Level | Workspace in Docker | Use it for |
| --- | --- | --- |
| `read-only` (default) | Mounted read-only | Reviews, questions, analysis |
| `edit` | Mounted read-write | Code changes |
| `full` | Same as `edit` | Host runs without the provider's approval prompts and sandbox |

`--local` runs the agent directly on your machine instead. The provider's own controls are then the only protection,
so read [how permissions differ on the host](docs/REFERENCE.md#permission-levels) first.

## Node.js

> [!NOTE]
> The SDK is not on npm yet, so `npm install local-harness-bridge` fails. The
> [local application guide](docs/LOCAL_APPS.md) shows how to build and install it, with a complete app to copy.

The SDK starts the `hbridge` program, which must be installed on the same machine. It finds it through
`createClient({ bin })`, then `HBRIDGE_BIN`, then your `PATH`.

```ts
import { createClient, isSuccessfulResult } from 'local-harness-bridge';

const bridge = createClient();
const job = bridge.run({
  harness: 'codex',
  prompt: 'Review this repository and suggest improvements',
  cwd: process.cwd(),
  permission: 'read-only',
  timeoutMs: 5 * 60_000,
});

for await (const event of job) {
  if (event.type === 'text') process.stdout.write(event.text);
}

const result = await job.result;
if (!isSuccessfulResult(result)) console.error(result.error ?? result.cleanupIssues);
```

Use `runToCompletion()` when you only need the final result, `createPool()` to limit concurrency, and `job.abort()` or
an `AbortSignal` to cancel. The [examples](examples/node) include a streaming script and a local Express app.

## Other languages

Start `hbridge rpc` as a subprocess and exchange one JSON object per line:

```json
{"version":1,"id":"review","method":"run","params":{"stream":true,"spec":{"harness":"codex","prompt":"Review this repository","cwd":"/workspace"}}}
```

The [protocol](docs/PROTOCOL.md) documents every message and includes a complete Python client that uses only the
standard library. `hbridge protocol schema` prints a [JSON Schema](docs/protocol/v1.schema.json) of the messages, for
example to generate types.

## How it works

```mermaid
flowchart LR
  cli[Command line] --> core
  node[Your Node.js app] -- SDK --> core
  other[Your app in any language] -- JSONL --> core
  core["hbridge<br/>validation, permissions,<br/>billing checks, cleanup"] --> docker
  subgraph docker [Fresh Docker container]
    claude[Claude Code]
    codex[Codex]
  end
```

All execution policy lives in the Rust core, so every integration gets the same rules.

## Documentation

| Guide | What it covers |
| --- | --- |
| [Connect a local application](docs/LOCAL_APPS.md) | From an empty project to a working local app, step by step |
| [Reference](docs/REFERENCE.md) | Every option, exit codes, events, acceptable use, configuration profiles |
| [Protocol](docs/PROTOCOL.md) | The JSONL contract for SDK authors |
| [Node.js SDK](packages/node/README.md) | Client options, pools, errors |
| [Changelog](CHANGELOG.md) | What changed in each version |

## Limitations

- Windows is not supported.
- Agents in Docker cannot call your app or other services on your machine, unless you lift
  [all network restrictions](docs/REFERENCE.md#network).
- Provider CLIs change independently. Local Harness Bridge is tested against recordings from Claude Code 2.1.296 and
  Codex 0.162.0, and the Docker image pins those versions.
- The project is pre-1.0, so minor versions may contain breaking changes.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup and checks, and [SECURITY.md](SECURITY.md) to report a vulnerability.

Licensed under the [MIT License](LICENSE). Local Harness Bridge is an independent project, not affiliated with or
endorsed by Anthropic or OpenAI. Your use of each provider remains subject to its terms.
