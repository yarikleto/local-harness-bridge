<div align="center">

<img src="docs/assets/banner.svg" alt="Local Harness Bridge: Claude Code and Codex for your local apps" width="100%">

[![CI](https://github.com/yarikleto/local-harness-bridge/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/yarikleto/local-harness-bridge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-b7410e.svg)
![macOS and Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)

[Requirements](#requirements) · [Install](#install) · [Quick start](#quick-start) · [Use it in your app](#use-it-in-your-app) · [Documentation](#documentation)

</div>

Local Harness Bridge gives the scripts and applications on your own machine access to Claude Code and Codex, through the
subscription you already pay for. The agents run isolated from the rest of your machine, and both take the same request
and return the same events and result.

It is a single native executable, `hbridge`. Your app starts it, sends a request as JSON, and reads the result as JSON, so
it works with every language and needs no library.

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

## Requirements

| You need | Why |
| --- | --- |
| macOS or Linux | Windows is not supported |
| [Docker](https://docs.docker.com/get-started/get-docker/), running and usable without `sudo` | Agents run in containers |
| About 1.5 GB of disk space | The Docker image with Claude Code and Codex |
| Up to 4 GB of memory and 2 CPUs for each running agent | The default limits, which you can [change](docs/REFERENCE.md#time-memory-and-cpu) |
| A Claude or ChatGPT subscription | Agents use it instead of an API key |
| [Rust](https://rustup.rs) 1.85 or newer | Only to build `hbridge`, until there are published releases |

You do not need to install Claude Code, Codex, or Node.js: the image contains everything that the agents need.

## Install

There are no published releases yet, so build `hbridge` from a checkout, for which you need access to the repository:

```bash
git clone https://github.com/yarikleto/local-harness-bridge
cd local-harness-bridge
cargo install --path core --locked
```

This installs `hbridge` into `~/.cargo/bin`.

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

## Use it in your app

Start `hbridge` from your code, write the request to its standard input, and read the result from its output. In Python:

```python
import json, subprocess

request = {"harness": "claude", "prompt": "Summarize this project", "cwd": "/path/to/project"}
output = subprocess.run(
    ["hbridge", "run", "-f", "json", "--spec", "-"],
    input=json.dumps(request), stdout=subprocess.PIPE, text=True,
).stdout
result = json.loads(output)
print(result["text"] if result["ok"] else result.get("error"))
```

[Connect a local application](docs/LOCAL_APPS.md) has complete functions for Node.js and Python, and shows how to stream
the answer, stop an agent, get structured output, and continue a conversation. The [examples](examples) are small local
servers in Node.js, Python, and Go that you can start and copy from.

An app that sends many requests can keep one `hbridge rpc` process open instead. The [protocol](docs/PROTOCOL.md) documents
every message, and `hbridge protocol schema` prints a [JSON Schema](docs/protocol/v1.schema.json) of them, for example to
generate types.

## How it works

```mermaid
flowchart LR
  cli[Command line] --> core
  app[Your app in any language] -- JSON --> core
  core["hbridge<br/>validation, permissions,<br/>billing checks, cleanup"] --> docker
  subgraph docker [Fresh Docker container]
    claude[Claude Code]
    codex[Codex]
  end
```

All execution policy lives in the Rust core, so every app gets the same rules.

## Documentation

| Guide | What it covers |
| --- | --- |
| [Connect a local application](docs/LOCAL_APPS.md) | Call an agent from your code, with examples for Node.js and Python |
| [Examples](examples/README.md) | A local server that streams answers, in Node.js, Python, and Go |
| [Reference](docs/REFERENCE.md) | Every option, exit codes, events, acceptable use, configuration profiles |
| [Protocol](docs/PROTOCOL.md) | Every field of requests, events, and results, and the `hbridge rpc` connection |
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
