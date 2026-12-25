# local-harness-bridge for Node.js

Call Claude Code and Codex from the Node.js applications on your own machine, through your own subscription. It is not for serving other people; see [acceptable use](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/REFERENCE.md#acceptable-use).

This package is the Node.js integration for the native Rust core. Provider invocation, permissions, configuration, Docker, worktrees, parsing, and cleanup run in `hbridge`. The package communicates with the executable over version 1 JSONL RPC and has no native Node addon or Rust source dependency.

The package is not on npm yet. The [local application guide](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/LOCAL_APPS.md) shows how to install it and the native `hbridge` executable, which it needs, and how to connect an application on your own machine. Requires Node.js 22.18+ on macOS or Linux. By default it uses `HBRIDGE_BIN` or `hbridge` on your `PATH`.

```js
import { createClient, isSuccessfulResult } from 'local-harness-bridge';

const bridge = createClient({ bin: '/path/to/hbridge' });
const job = bridge.run({
  harness: 'claude',
  prompt: 'Explain this repository',
  cwd: process.cwd(),
  permission: 'read-only',
});

for await (const event of job) {
  if (event.type === 'text') process.stdout.write(event.text);
}

const result = await job.result;
if (!isSuccessfulResult(result)) console.error(result.error, result.cleanupIssues);
```

Omitting `sandbox` uses the core's Docker default. Set `sandbox: false` for explicit host execution. `RunSpec.bin` names a provider executable; `createClient({ bin })` names the bridge core executable.

Provider logins and sessions live in a Docker home. Each project has its own by default, chosen from `cwd`, which defaults to `process.cwd()`: run `hbridge docker login claude` in the project's directory once. All worktrees of a Git repository share a home. Name one with `sandbox: { kind: 'docker', home: 'default' }` to share one login between projects. Always name one when workspaces are temporary, because each new path would need its own login. `doctor()` checks the home of the current directory, and `doctor(undefined, undefined, cwd)` that of another project. See [homes](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/REFERENCE.md#homes).

```js
import { runToCompletion, createPool } from 'local-harness-bridge';

const result = await runToCompletion({
  harness: 'codex',
  prompt: 'Describe the public API',
  permission: 'read-only',
});

const pool = createPool({ concurrency: 2, perHarness: { claude: 1 } });
const job = pool.run({ harness: 'claude', prompt: 'Review the README' });
job.abort();
await job.result;
```

`runToCompletion()` requests result-only execution without retaining streaming events. Streaming runs use a bounded replay buffer (8 MiB by default, configurable with `eventBufferBytes`). Iterate over the events while a long run is active: a reader that falls behind the buffer cancels the run. If you never iterate, only the replay is lost. `job.abort()` and `RunSpec.signal` send cancellation to the core, which owns provider and resource cleanup. Pools copy JSON input at submission and cancel queued jobs before spawning a core process.

Runs stop after 60 minutes, and containers get 4 GB of memory and 2 CPUs. Change these [limits](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/REFERENCE.md#time-memory-and-cpu) with `timeoutMs`, `sandbox.memory`, and `sandbox.cpus`.

After a Docker run with `edit` or `full` permission, `result.newRepositories` lists Git repositories to review before you use Git in them. With `sandbox.allowCommits`, `result.commits` lists the agent's commits that the core [imported or held back](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/REFERENCE.md#commits).

Set `label` on a run to name your application in the core's optional [audit log](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/REFERENCE.md#audit-log).

For configuration, worktrees, diagnostics, and other control operations, use the shared protocol directly:

```js
const info = await bridge.request('protocol.info');
const worktrees = await bridge.request('worktree.list', { repo: process.cwd() });
```

Control errors reject with `CoreError` (`kind` and `message`). Agent execution failures resolve to a failed `RunResult`. Malformed RPC envelopes, including error records without string `kind` and `message` fields, fail the operation through the same error contract. `ClientOptions` also supports `env` for the core environment, `maxResponseBytes`, `cancelGraceMs`, and `requestTimeoutMs`.

Applications that run agents often can opt into reusable native processes:

```js
const bridge = createClient({
  corePool: { concurrency: 2, maxQueued: 8, maxQueuedBytes: 2 * 1024 * 1024 },
});
const pool = bridge.createPool({ concurrency: 2, perHarness: { claude: 1 } });
const result = await pool.runToCompletion({ harness: 'claude', prompt: 'Review the README' });
// In the application shutdown workflow, after stopping new requests:
await bridge.close();
```

Create the client once per application process. Each native worker serves one operation at a time, so
cancellation or forced termination does not disrupt another worker. The native waiting queue defaults to
32 operations and 8 MiB of UTF-8 request frames; exhausted limits fail the operation with an `agent` error.
Workers retire after 128 operations or 30 idle seconds. Controls include queue waiting in their timeout;
run execution timeouts (`timeoutMs`) begin in the core, so use an `AbortSignal` for an
end-to-end deadline.
`close()` stops native admission, cancels active work, rejects waiting work, and awaits process exit.
Per-operation processes remain the default. See [reusable workers](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/REFERENCE.md#reusable-workers).

Typed helpers (`doctor`, `doctorDocker`, `loadConfig`, `loadSchema`, `resolveSpec`, `createWorktree`, `listWorktrees`, `removeWorktree`, `pruneWorktrees`, and `collectOrphanContainers`) are available both at the package root and on each configured client. They call the native control protocol. Configuration and worktree failures retain the `ConfigError` and `WorktreeError` classes.

Cancellation waits for native provider and resource cleanup. A slow Docker daemon may consume part of the bounded cleanup budget, so the default `cancelGraceMs` is 120 seconds; reducing it can force termination before the core finishes cleanup. Control requests also have a 120-second default timeout.

Runnable examples live in [`examples/node`](https://github.com/yarikleto/local-harness-bridge/tree/main/examples/node), including an Express server that imports this package, limits concurrency, fixes the workspace and permission, and cancels a job when its HTTP client disconnects.
