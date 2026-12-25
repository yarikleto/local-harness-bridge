<div align="center">

<img src="docs/assets/banner.svg" alt="Local Harness Bridge: your local apps call hbridge, which runs Claude Code or Codex in an isolated container" width="100%">

**Give the apps on your own machine an AI agent, with the subscription you already pay for.**

[![CI](https://github.com/yarikleto/local-harness-bridge/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/yarikleto/local-harness-bridge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-b7410e.svg)
![macOS and Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)

[Why](#why-it-exists) · [Quick start](#quick-start) · [Use it in your app](#use-it-in-your-app) · [Safety](#safe-by-default) · [FAQ](#faq) · [Documentation](#documentation)

</div>

`hbridge` is one small program that runs Claude Code or Codex for your code. Send it a prompt as JSON, and get the answer
as JSON. No API key, no library, any language:

```python
import json, subprocess

request = {"harness": "claude", "prompt": "Summarize my notes from today", "cwd": "/Users/me/notes"}
output = subprocess.run(
    ["hbridge", "run", "-f", "json", "--spec", "-"],
    input=json.dumps(request), stdout=subprocess.PIPE, text=True,
).stdout
print(json.loads(output)["text"])
```

The agent runs in a fresh Docker container. It sees only the directory you gave it, and here it can only read it.

## Why it exists

You are building something for yourself: a notes app that summarizes your day, a script that reviews your changes, a
small dashboard that sorts your issues. It needs an LLM, and you already pay for Claude or ChatGPT. But the API is billed
separately, and your subscription works through Claude Code and Codex, which are command-line agents.

Your app can start them itself. Then all of this becomes your problem:

| | Starting the agents yourself | With `hbridge` |
| --- | --- | --- |
| **Claude Code and Codex** | Two sets of options, output formats, and errors, which change between versions | One request and one result for both |
| **Your files** | The agent runs as you, next to your other projects and SSH keys | It sees only the directories you choose |
| **Your local network** | Open to the agent | Blocked, like the services on your machine |
| **Your bill** | A forgotten API key may be charged instead of your subscription | API keys are removed, and the login is checked first |
| **A run that hangs** | You have to notice it and clean up | It stops at a time limit, and its container is removed |

Local Harness Bridge solves this once, for all your apps.

## Quick start

You need macOS or Linux, [Docker](https://docs.docker.com/get-started/get-docker/), a Claude or ChatGPT subscription, and
[Rust](https://rustup.rs) to build the program. The [details](#requirements) are below.

**1. Install.** There are no ready-made binaries yet, so Cargo builds it from source:

```bash
cargo install --git https://github.com/yarikleto/local-harness-bridge local-harness-bridge-core --locked
```

**2. Prepare the agents.** Build the image that contains both, and sign in from your project's directory:

```bash
cd ~/my-project
hbridge docker build
hbridge docker login claude   # or: codex
```

**3. Ask something.**

```bash
hbridge run -a claude -C "$PWD" -f text "What does this project do?"
```

Each project has its own login and sessions, so that agents in one cannot touch another's. To share one on purpose, see
[homes](docs/REFERENCE.md#homes). If something does not work, `hbridge doctor` says what is missing.

### More things to try

```bash
# Let the agent edit files, with a deadline.
hbridge run -a codex -p edit -t 10m -C "$PWD" -f text "Fix the failing tests"

# Get an answer that matches a JSON Schema.
hbridge run -a codex -C "$PWD" --schema schema.json -f json "Extract the TODOs"

# Continue an earlier session.
hbridge run -a claude -C "$PWD" --resume "$SESSION_ID" -f text "Explain your findings"

# Give a task its own Git checkout, then pass the returned path as -C.
hbridge worktree add "$PWD" --name task-42
```

Without `-C`, an agent in Docker gets an empty directory, and files that it creates there are lost.

## Use it in your app

The example at the top is all you need to get an answer. To show it while the agent is still writing, use `-f jsonl`: hbridge
then prints one event per line, and the last one, `done`, has the result.

The [examples](examples/README.md) are small local servers that you can start and copy from. They stream answers, continue
conversations, limit how many agents run, and stop an agent when its client leaves:

| [Node.js](examples/node) | [Python](examples/python) | [Go](examples/go) |
| --- | --- | --- |
| `node examples/node/server.mjs` | `python3 examples/python/server.py` | `go run -C examples/go .` |

They use only standard libraries. [Connect a local application](docs/LOCAL_APPS.md) explains the steps for your own app.

## Safe by default

- **Isolated.** Every run gets a fresh, unprivileged container without access to your machine's services or private network.
  If Docker is unavailable, the run fails. It never moves to your machine by itself.
- **Read-only.** Agents can change files only if you ask for it with `edit`.
- **Your Git history is protected.** `.git` stays read-only even with `edit`. With `--allow-commits` the agent works on a
  private copy, and hbridge checks its commits before it [imports them](docs/REFERENCE.md#commits).
- **Limited.** A run stops after 60 minutes, and its container gets 4 GB of memory and 2 CPUs. You can change
  [each limit](docs/REFERENCE.md#time-memory-and-cpu).
- **No surprise bills.** An API key is used only if you allow it.
- **Nothing left behind.** When you cancel a run, the agent stops and its container is removed.

| Permission | The agent can | Use it for |
| --- | --- | --- |
| `read-only` (default) | Read the workspace | Questions, reviews, analysis |
| `edit` | Read and change the workspace | Code changes |
| `full` | The same as `edit` in Docker | Runs outside Docker, without the agent's own limits |

`--local` runs an agent directly on your machine, without this protection. Read
[how permissions differ there](docs/REFERENCE.md#permission-levels) first.

Agents can still reach the public internet, so an agent could send out what it reads. [SECURITY.md](SECURITY.md) describes
exactly what is protected and what is not.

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

## FAQ

**Is this an API for my subscription?**
No. It starts the official Claude Code and Codex programs, and you sign in through their own login. Your usage counts
toward your plan's limits, as it does in the terminal.

**Do the providers allow this?**
Neither says explicitly whether your own local scripts may use a subscription. hbridge keeps to what they do say: it starts
their unmodified programs, you sign in through their own login, and nobody else uses your account. Anthropic asks
developers of products and services to use API keys, and OpenAI recommends them for automation. You can use one with
`--allow-api-keys`. Read [acceptable use](docs/REFERENCE.md#acceptable-use) and decide for yourself.

**Do I need to install Claude Code or Codex?**
No, the Docker image contains both.

**Where do my prompts go?**
To the provider you choose, as with its own program. hbridge has no server and collects no data.

**I only want to talk to an agent in the terminal. Do I need this?**
No, use Claude Code or Codex directly. This project is for calling them from your code.

**Can I use another language?**
Yes, any language that can start a program. For many requests over one connection, there is also `hbridge rpc` with a
documented [protocol](docs/PROTOCOL.md) and a [JSON Schema](docs/protocol/v1.schema.json).

## Requirements

| You need | Why |
| --- | --- |
| macOS or Linux | Windows is not supported |
| [Docker](https://docs.docker.com/get-started/get-docker/), running and usable without `sudo` | Agents run in containers |
| About 1.5 GB of disk space | The Docker image with Claude Code and Codex |
| Up to 4 GB of memory and 2 CPUs for each running agent | The default limits, which you can [change](docs/REFERENCE.md#time-memory-and-cpu) |
| A Claude or ChatGPT subscription | Agents use it instead of an API key |
| [Rust](https://rustup.rs) 1.85 or newer | Only to build `hbridge`, until there are published releases |

## Documentation

| Guide | What it covers |
| --- | --- |
| [Connect a local application](docs/LOCAL_APPS.md) | Call an agent from your code, step by step |
| [Examples](examples/README.md) | A local server that streams answers, in Node.js, Python, and Go |
| [Reference](docs/REFERENCE.md) | Every option, exit codes, events, acceptable use, configuration profiles |
| [Protocol](docs/PROTOCOL.md) | Every field of requests, events, and results, and the `hbridge rpc` connection |
| [Security](SECURITY.md) | What is protected, what is not, and how to report a problem |
| [Changelog](CHANGELOG.md) | What changed in each version |

## Project status

Local Harness Bridge is young. Before you rely on it, know that:

- It is pre-1.0, so minor versions may contain breaking changes.
- The isolation has many tests, but nobody outside the project has audited it yet.
- Agents in Docker cannot call your app or other services on your machine, unless you lift
  [all network restrictions](docs/REFERENCE.md#network).
- Claude Code and Codex change independently. The Docker image pins the versions that hbridge is tested with, which are
  Claude Code 2.1.296 and Codex 0.162.0.

## Contributing

Bug reports, ideas, and focused pull requests are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md). If this project is
useful to you, a star helps other people find it.

Licensed under the [MIT License](LICENSE). Local Harness Bridge is an independent project, not affiliated with or
endorsed by Anthropic or OpenAI. Your use of each provider remains subject to its terms.
