<div align="center">

# Harness Bridge

**Claude Code and Codex. One interface. Your own subscriptions.**

Run coding agents from scripts, services, and TypeScript applications.
Stream a common event format, manage concurrent runs, and add Docker isolation when you need it.

[![Node.js >=22.18](https://img.shields.io/badge/Node.js-%E2%89%A522.18-339933?style=flat-square)](package.json)
[![TypeScript](https://img.shields.io/badge/TypeScript-ESM-3178C6?style=flat-square)](src/index.ts)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue?style=flat-square)](LICENSE)

[Quickstart](#quickstart) · [CLI](#use-the-cli) · [TypeScript](#use-typescript) · [Reference](docs/REFERENCE.md)

</div>

---

`harness-bridge` wraps the locally installed `claude` and `codex` CLIs. The short command is **`hbridge`**.
It uses subscription authentication by default and requires an explicit opt-in for API keys.

| Capability | What you get |
| --- | --- |
| **Common interface** | Shared run options and normalized JSONL events for both providers |
| **Streaming or final results** | Async event iteration in TypeScript; JSONL, JSON, or text from the CLI |
| **Run management** | Cancellation, timeouts, session resume, structured output, and a concurrency pool |
| **Workspace isolation** | Optional Docker containers and managed Git worktrees for parallel tasks |

## Quickstart

You need **Node.js 22.18+**, a POSIX system such as macOS or Linux, and at least one supported provider CLI.
Windows is currently unsupported. Docker is optional.

Install from this repository with a GitHub account that has access:

```bash
git clone https://github.com/yarikleto/harness-bridge.git
cd harness-bridge
npm ci
npm link
```

`npm ci` builds the package; `npm link` makes `hbridge` available on your path.
Sign in to the provider you want to use, then check the setup:

```bash
# Choose one or both providers after installing their CLI.
claude auth login
codex login

hbridge doctor
hbridge run -a claude -C "$PWD" -f text "Summarize this repository"
```

`doctor` reports provider versions, login status, and compatibility problems.
See the [reference](docs/REFERENCE.md#requirements) for diagnostics and authentication details.

## Use the CLI

```bash
# Stream normalized events as JSONL (the default).
hbridge run -a claude -C "$PWD" "Find the TODOs"

# Allow edits and print only the final answer.
printf '%s\n' "Fix the failing tests" | hbridge run -a codex -p edit -C "$PWD" -f text

# Request structured output using a JSON Schema file.
hbridge run -a codex --schema schema.json -f json "Extract the TODOs"

# Continue a session using the ID returned by an earlier result.
hbridge run -a claude --resume "$SESSION_ID" -f text "Explain your findings"
```

Permissions default to `read-only`; `edit` and `full` are explicit choices.
On the host, these levels rely on the provider's controls. Docker adds filesystem mount isolation.
The [permission matrix](docs/REFERENCE.md#permission-levels) explains the boundaries and caveats.

The event stream covers text, reasoning, tool calls, usage, errors, and one final `done` result.
Use that final result to determine success; provider error events can describe recovered retries.
See [all CLI options and exit codes](docs/REFERENCE.md#cli) and the [event contract](docs/REFERENCE.md#events).

## Use TypeScript

In another Node.js project, install the built checkout as a local dependency:

```bash
npm install /absolute/path/to/harness-bridge
```

The package exposes an ESM library with TypeScript declarations:

```ts
import { isSuccessfulResult, run } from 'harness-bridge';

const job = run({
  harness: 'codex',
  prompt: 'Review this repository and suggest improvements',
  cwd: process.cwd(),
  permission: 'read-only',
  timeoutMs: 5 * 60_000,
});

for await (const event of job) {
  console.log(event.type);
}

const result = await job.result;
if (isSuccessfulResult(result)) {
  console.log(result.text);
} else {
  console.error(result.error?.message ?? result.cleanupIssues?.[0]?.message);
}
```

Call `job.abort()` to cancel. Use `runToCompletion()` for a final result without retaining events,
or `createPool()` to limit total and per-provider concurrency.
The [library reference](docs/REFERENCE.md#library) covers event limits, cleanup outcomes, and result handling.

## Optional Docker and worktrees

Build a local agent image and sign in inside its persistent home volume:

```bash
hbridge docker build
hbridge docker login codex
hbridge doctor --docker
hbridge run --docker -a codex -p edit -C "$PWD" "Make the tests pass"
```

Each Docker run uses a fresh container, while the named home stores logins and sessions.
For parallel tasks, give each agent its own worktree:

```bash
hbridge worktree add "$PWD" --name task-42
hbridge worktree ls "$PWD"
```

Use the returned worktree path as the run's `cwd`.
Read the [Docker guide](docs/REFERENCE.md#docker-sandbox) and [worktree guide](docs/REFERENCE.md#worktrees)
for mount rules, separate homes, cleanup, and removal commands.

## Authentication and configuration

By default, the bridge checks subscription login status and removes provider API keys and endpoints
from the child environment. API-key execution is available through `--allow-api-keys`
or `allowApiKeys: true`; this allows provider API billing.
Read the [subscription policy](docs/REFERENCE.md#subscription-policy-and-api-opt-in) for the full behavior.

Store reusable profiles in `~/.config/llm-bridge/config.json`, or select an explicit config file.
Profiles can set a provider, model, permissions, timeout, and Docker home:

```bash
hbridge profiles
hbridge run --profile reviewer -f text "Review the changes"
```

See the [configuration reference](docs/REFERENCE.md#configuration) for a complete example and path resolution rules.

## Development

```bash
npm ci
npm run verify       # lint, format, types, build, unit tests, and packed consumers
npm run test:docker  # Docker enforcement and cleanup checks; requires Docker
npm run test:live    # optional real-provider checks; uses subscription quota
```

Ordinary tests use recorded fixtures and a fake harness. CI verifies Node 22.18.0 and 24.x,
with a separate Docker job. The [development reference](docs/REFERENCE.md#development) explains fixture setup
and optional integration checks.

Licensed under the [MIT License](LICENSE).
