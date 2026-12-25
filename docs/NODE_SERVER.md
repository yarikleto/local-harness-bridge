# Use Harness Bridge in your Node.js server

[Back to README](../README.md) · [Production services](PRODUCTION.md) · [Reference](REFERENCE.md)

This guide adds an endpoint to your own server that sends a prompt to Claude Code or Codex and returns the answer.

There are two parts, and you need both:

- **`hbridge`**, a native program. It starts the agents in Docker, so it must be installed on every machine that runs
  your server.
- **`harness-bridge`**, an npm package. Your code imports it, and it starts `hbridge` for you.

Neither is published yet: `npm install harness-bridge` fails, and there are no binaries to download. You build both from
a checkout, for which you need access to the repository.

## Before you start

- macOS or Linux, with Docker running. `docker info` must work without `sudo`.
- Node.js 22.18 or newer.
- [Rust](https://rustup.rs) 1.85 or newer, only to build `hbridge`. On Debian or Ubuntu, also install `build-essential`.
- A Claude or ChatGPT subscription.

## 1. Build both parts

```bash
git clone https://github.com/yarikleto/harness-bridge
cd harness-bridge

# The hbridge program, installed into ~/.cargo/bin
cargo install --path core --locked

# The npm package, as the file harness-bridge-0.3.0.tgz
npx --yes corepack yarn install --immutable
(cd packages/node && npm pack --pack-destination ../..)
```

Check the program with `hbridge --version`.

## 2. Prepare the agent

Build the Docker image that contains Claude Code and Codex, then sign in:

```bash
hbridge docker build
hbridge docker login claude --home my-server   # or: codex
hbridge doctor --home my-server
```

`my-server` is a name you choose for the place that keeps this login. Your code uses the same name in the next step.
`doctor` checks both providers, so ignore the problem it reports for one that you do not use.

## 3. Install the package in your project

Copy the package file into your project and install it from there:

```bash
cd /path/to/your-server
mkdir -p vendor
cp /path/to/harness-bridge/harness-bridge-0.3.0.tgz vendor/
npm install ./vendor/harness-bridge-0.3.0.tgz express
```

Commit `vendor/` with your code. `npm ci` then works on other machines without the checkout.

## 4. Add the endpoint

Save this as `server.mjs`:

```js
import express from 'express';
import { createClient, isSuccessfulResult } from 'harness-bridge';

const MAX_WAITING_RUNS = 8;

// The directory that the agent can read.
const workspace = process.env.AGENT_WORKSPACE;
if (!workspace) throw new Error('Set AGENT_WORKSPACE to the directory that the agent can read.');

// Create these once, not in each request.
const bridge = createClient();
const agents = bridge.createPool({ concurrency: 2 });

const app = express();
app.use(express.json({ limit: '16kb' }));

app.post('/ask', async (req, res) => {
  const prompt = req.body?.prompt;
  if (typeof prompt !== 'string' || !prompt.trim()) {
    return res.status(400).json({ error: 'Send a non-empty "prompt".' });
  }
  if (agents.queued >= MAX_WAITING_RUNS) {
    return res.status(429).json({ error: 'Too many requests are waiting. Try again later.' });
  }

  // Stop the agent if the client disconnects.
  const disconnected = new AbortController();
  res.once('close', () => disconnected.abort());

  const result = await agents.runToCompletion({
    harness: 'claude',
    prompt,
    cwd: workspace,
    permission: 'read-only',
    sandbox: { kind: 'docker', home: 'my-server' },
    timeoutMs: 5 * 60_000,
    signal: disconnected.signal,
  });
  if (res.destroyed) return;

  if (isSuccessfulResult(result)) {
    res.json({ answer: result.text });
  } else {
    console.error('Agent run failed:', result.error, result.cleanupIssues);
    res.status(502).json({ error: 'The agent could not answer.' });
  }
});

const server = app.listen(3000, '127.0.0.1', () => console.log('Listening on http://127.0.0.1:3000'));

// Stop running agents and remove their containers before exiting.
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.once(signal, () => {
    server.close();
    bridge.close();
  });
}
```

Start it, using an absolute path for the workspace:

```bash
AGENT_WORKSPACE=/path/to/some/project node server.mjs
```

Then ask something from another terminal:

```bash
curl http://127.0.0.1:3000/ask \
  -H 'Content-Type: application/json' \
  -d '{"prompt":"What does this project do?"}'
```

The response is `{"answer":"..."}`.

> [!IMPORTANT]
> Every request uses your subscription, and the agent can read everything in the workspace. Put your own authentication
> in front of this endpoint, and take only the prompt from the request. The workspace, permission, and home must come
> from your code.

## Common changes

**Show the answer while it is being written.** Use `run()` instead of `runToCompletion()` and read its events:

```js
app.post('/ask/stream', async (req, res) => {
  // Check the prompt and the queue here, as in /ask.
  const job = agents.run({
    harness: 'claude',
    prompt: req.body.prompt,
    cwd: workspace,
    sandbox: { kind: 'docker', home: 'my-server' },
    timeoutMs: 5 * 60_000,
  });
  res.once('close', () => job.abort());

  res.type('text/plain');
  for await (const event of job) {
    if (event.type === 'text') res.write(event.text);
  }
  const result = await job.result;
  res.end(isSuccessfulResult(result) ? '' : '\n[The agent could not finish.]');
});
```

**Get JSON instead of text.** Pass a JSON Schema as `schema`, and read `result.structured`.

**Continue a conversation.** Save `result.sessionId`, and pass it as `resume` with the next prompt. Before resuming,
check that the session belongs to the user who asks.

**Let the agent change files.** Set `permission: 'edit'`. Give concurrent runs
[separate worktrees](REFERENCE.md#worktrees), so that they do not edit the same files.

**Use Codex.** Set `harness: 'codex'`, and sign in with `hbridge docker login codex --home my-server`.

**Serve several clients.** Give each one its own `home`; see
[logins and Docker homes](PRODUCTION.md#logins-and-docker-homes).

## Run it on a server

Repeat steps 1 and 2 on the server, **as the user that runs your application**. That user needs access to Docker, which
is equivalent to root on that machine, so use a dedicated user.

- **Path to `hbridge`.** Services usually do not have `~/.cargo/bin` in their `PATH`. Set
  `HBRIDGE_BIN=/home/YOUR_USER/.cargo/bin/hbridge` in the service's environment.
- **No way to sign in on the server.** For Claude, run `claude setup-token` on your own computer and set the token as
  `CLAUDE_CODE_OAUTH_TOKEN` in the service's environment. Keep it secret, like a password.
- **Reverse proxy.** Runs can take minutes. Raise the proxy's response timeout above `timeoutMs`; for example, nginx
  stops waiting after 60 seconds unless you change `proxy_read_timeout`.
- **Memory.** Each running agent may use up to 4 GB and 2 CPUs, so `concurrency: 2` may need 8 GB. Lower `concurrency`,
  or set `memory` and `cpus` in `sandbox`.
- **Shutdown.** Give the process up to 150 seconds to stop, so that it can remove its containers.

[Production services](PRODUCTION.md) covers worker reuse, the audit log, and Kubernetes. The
[complete Express example](../examples/node/src/express.mjs) adds limits and error handling to the server above.

## If something fails

The failed result's `error.kind` and `error.message` say what went wrong. `hbridge doctor --home my-server` checks the
image and the login.

| Problem | What to do |
| --- | --- |
| `npm install harness-bridge` returns 404 | The package is not on npm. Install the file from [step 3](#3-install-the-package-in-your-project) |
| `could not start native core` | Set `HBRIDGE_BIN` to the absolute path that `which hbridge` prints |
| `No such image` | Run `hbridge docker build` |
| `error.kind` is `auth` | Run `hbridge docker login` with the same `--home` as in your code |
| `error.kind` is `timeout` | Raise `timeoutMs` |
| `error.kind` is `rate_limit` | Your subscription's limit is used up. Wait until it resets |
