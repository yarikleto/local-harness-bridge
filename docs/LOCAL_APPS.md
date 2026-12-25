# Connect a local application

[Back to README](../README.md) · [Reference](REFERENCE.md) · [Process protocol](PROTOCOL.md)

This guide lets an application on your own machine send prompts to Claude Code or Codex. Your app starts the `hbridge`
program, writes a request as JSON, and reads the result as JSON. This works in every language and needs no library. The
code below uses Node.js and Python. For complete apps in Node.js, Python, and Go, see the [examples](../examples/README.md).

Read [what a subscription may be used for](REFERENCE.md#acceptable-use) first.

## 1. Install and sign in

Check the [requirements](../README.md#requirements) and install `hbridge` as in the
[quick start](../README.md#quick-start). Then build the Docker image that contains both agents, and sign in:

```bash
hbridge docker build
hbridge docker login claude --home my-app   # or: codex
hbridge doctor --home my-app
```

`my-app` is a name you choose for the place that keeps this login. Your code uses the same name in the next step, so
the app needs one login, whichever directory its agents work in. `doctor` checks both providers, so ignore the problem
it reports for one that you do not use.

## 2. Call an agent

`hbridge run -f json --spec -` reads one request from its standard input and prints one result.

### Node.js

Save this as `ask.mjs`. It uses only what Node.js includes:

```js
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { text } from 'node:stream/consumers';

/** Runs an agent and returns its result. Aborting `signal` stops the agent and rejects. */
export async function ask(spec, { signal } = {}) {
  const hbridge = spawn('hbridge', ['run', '-f', 'json', '--spec', '-'], {
    stdio: ['pipe', 'pipe', 'inherit'],
    signal,
  });
  hbridge.stdin.on('error', () => {}); // The exit below explains why hbridge stopped reading.
  hbridge.stdin.end(JSON.stringify(spec));
  const [output] = await Promise.all([text(hbridge.stdout), once(hbridge, 'close')]);
  if (!output) throw new Error('hbridge printed no result; its message is on stderr');
  return JSON.parse(output);
}
```

Then call it from your app:

```js
import { ask } from './ask.mjs';

const result = await ask({
  harness: 'claude',
  prompt: 'What does this project do?',
  cwd: '/path/to/some/project', // The directory that the agent can read.
  permission: 'read-only',
  sandbox: { kind: 'docker', home: 'my-app' },
  timeoutMs: 5 * 60_000,
});

if (result.ok) console.log(result.text);
else console.error('The agent failed:', result.error ?? result.cleanupIssues);
```

### Python

```python
import json
import subprocess


def ask(spec):
    """Runs an agent and returns its result."""
    process = subprocess.run(
        ["hbridge", "run", "-f", "json", "--spec", "-"],
        input=json.dumps(spec), stdout=subprocess.PIPE, text=True, encoding="utf-8",
    )
    if not process.stdout:
        raise RuntimeError("hbridge printed no result; its message is on stderr")
    return json.loads(process.stdout)


result = ask({
    "harness": "claude",
    "prompt": "What does this project do?",
    "cwd": "/path/to/some/project",  # The directory that the agent can read.
    "permission": "read-only",
    "sandbox": {"kind": "docker", "home": "my-app"},
    "timeoutMs": 300_000,
})
print(result["text"] if result["ok"] else result.get("error", result.get("cleanupIssues")))
```

The [protocol](PROTOCOL.md#runspec) lists every field of the request, and of the [result](PROTOCOL.md#results).

## 3. Change what it does

**Show the answer while it is being written.** Use `-f jsonl` instead of `-f json`. hbridge then prints one
[event](PROTOCOL.md#events) per line, and the last one, `done`, contains the result. With the request in `spec`:

```js
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

const hbridge = spawn('hbridge', ['run', '-f', 'jsonl', '--spec', '-'], { stdio: ['pipe', 'pipe', 'inherit'] });
hbridge.stdin.end(JSON.stringify(spec));

for await (const line of createInterface({ input: hbridge.stdout })) {
  const event = JSON.parse(line);
  if (event.type === 'text') process.stdout.write(event.text);
  if (event.type === 'done' && !event.result.ok) console.error(event.result.error ?? event.result.cleanupIssues);
}
```

**Get JSON instead of text.** Pass a JSON Schema as `schema`, and read `result.structured`.

**Continue a conversation.** Save `result.sessionId`, and pass it as `resume` with the next prompt.

**Let the agent change files.** Set `permission` to `edit`. Give concurrent runs
[separate worktrees](REFERENCE.md#worktrees), so that they do not edit the same files.

**Use Codex.** Set `harness` to `codex`, and sign in with `hbridge docker login codex --home my-app`.

**Stop an agent.** Send SIGINT or SIGTERM to `hbridge`, as `signal` in `ask()` does. It stops the agent, removes the
container, and exits with code 130 without printing a result. Do not use SIGKILL, which skips the cleanup. A run that
reaches `timeoutMs` does print a result, with `error.kind` set to `timeout`.

**Run several agents.** Every call starts its own `hbridge`, so you can make calls at the same time. Limit how many: each
agent may use up to 4 GB of memory and 2 CPUs, unless you set `memory` and `cpus` in `sandbox`.

**See which app uses your subscription.** Set a `label` for each app, turn on the
[audit log](REFERENCE.md#audit-log), and run `hbridge stats`.

**Let the agent call your app.** By default an agent cannot reach anything on your machine, including your app. The only
way for now is an explicit `sandbox.network`, which removes [all network restrictions](REFERENCE.md#network).

**Keep one process for many runs.** `hbridge rpc` accepts requests and cancellations over one connection and answers each
of them. Most apps do not need it; see the [protocol](PROTOCOL.md).

> [!IMPORTANT]
> If your app is a local web page or server, listen on `127.0.0.1` only, do not publish the port through a tunnel or
> proxy, and do not enable CORS for other sites. Check the `Host` header and the content type, as the
> [examples](../examples/README.md) do, because other websites in your browser can reach local ports. Take only the prompt from a request: the workspace, permission, and home
> must come from your code. Every request uses your subscription, and the agent can read everything in the workspace.

## If something fails

The failed result's `error.kind` and `error.message` say what went wrong. `hbridge doctor --home my-app` checks the
image and the login.

| Problem | What to do |
| --- | --- |
| `ENOENT` or "No such file" for `hbridge` | The app does not have `~/.cargo/bin` in its `PATH`, which is common for desktop apps. Start `hbridge` by the absolute path that `which hbridge` prints |
| `No such image` | Run `hbridge docker build` |
| `error.kind` is `auth` | Run `hbridge docker login` with the same `--home` as in your code |
| `error.kind` is `timeout` | Raise `timeoutMs` |
| `error.kind` is `rate_limit` | Your subscription's limit is used up. Wait until it resets |
