# Production services

For a first working server, start with [Use Harness Bridge in your Node.js server](NODE_SERVER.md).

Create one configured client for the lifetime of an application process. For mixed short and long requests,
enable reusable native workers and bound both waiting operation count and serialized request bytes:

```js
import { createClient } from 'harness-bridge';

const bridge = createClient({
  corePool: {
    concurrency: 2,
    maxQueued: 8,
    maxQueuedBytes: 2 * 1024 * 1024,
    idleTimeoutMs: 30_000,
  },
});

try {
  const result = await bridge.runToCompletion({
    harness: 'claude',
    prompt: 'Explain the public API',
    cwd: '/workspace',
    permission: 'read-only',
    timeoutMs: 120_000,
  });
  // The application owns delivery, cancellation, and handling of the final result.
} finally {
  // At application shutdown, after stopping admission of HTTP requests:
  await bridge.close();
}
```

For a server, keep the client outside request handlers and close it in the server's shutdown workflow;
the `finally` above illustrates ownership for a standalone application. The
[Express example](../examples/node/src/express.mjs) implements the server workflow, including bounded HTTP
admission and disconnect cancellation.

## Worker ownership and limits

Each worker serves one operation at a time and stays connected to the same version 1 JSONL protocol.
Completed workers can handle later runs or control requests without another startup. A worker is reused
only for the same submission directory, so relative run and control paths keep their existing semantics.
Workers retire after 128 operations because version 1 reserves completed run ids, after an idle timeout,
or after transport failure. Retiring processes still count toward the concurrency limit until they exit.

`corePool.concurrency` is required. Defaults are 32 waiting operations, 8 MiB of waiting UTF-8 request
frames, and a 30-second idle timeout. `maxQueued: 0` rejects operations when no worker is available.
Queue limits cover calls made directly through the client; an application or SDK scheduling pool may have
its own upstream queue, which the application must also bound. The byte limit measures JSON wire size,
not total JavaScript heap usage. Final results and provider subprocesses need their own memory allowance.

Overflow fails an agent run through its `RunResult` or rejects a control request with `CoreError`, with an
`agent` error kind and a diagnostic naming the exhausted limit. Queue waiting is included in control
`requestTimeoutMs`. Provider `RunSpec.timeoutMs` (60 minutes by default) begins when the native core executes the
run; use an application deadline through `AbortSignal` to bound waiting plus execution.

Queued aborts remove the request without starting a provider. Active aborts cancel only the leased worker's
run. If native cancellation exceeds `cancelGraceMs`, forced termination affects that worker; other workers
continue. A failed process is replaced for later submissions. Failed operations are not automatically retried,
because repeating a run could repeat edits or other side effects.

`bridge.close()` stops native admission, rejects waiting native operations, explicitly cancels active runs,
and waits for their final cleanup results and native process exit. Active control requests may finish during
shutdown. Forced termination is bounded by the cancellation allowance. It is
idempotent. Existing clients retain per-operation core processes unless `corePool` is explicitly configured.

## CPU and memory

Use `runToCompletion()` when an endpoint only needs the final response. `pool.runToCompletion()` also
supports total/per-harness scheduling without transporting or replaying intermediate events. For streamed
responses, consume events during execution and choose `eventBufferBytes` for the expected unread output.
The same budget is transmitted to the core's event relay. `maxResponseBytes` bounds an individual SDK
response frame, including accumulated final text.

The SDK decodes complete frames without a second byte-buffer copy. Fragmented frames use geometrically
growing storage bounded by `maxResponseBytes`, rather than copying the whole prefix for every chunk.
Consumed replay entries release their event references immediately and compact periodically instead of
moving the unread queue on every read.

Build the core with `yarn build:release`. Tune concurrency using actual provider CPU and resident memory,
queue latency, and response sizes; increasing worker count also permits more provider processes.
Tokio's worker count can be explicitly configured through the core environment's
[`TOKIO_WORKER_THREADS`](https://docs.rs/tokio/latest/tokio/runtime/struct.Builder.html#method.worker_threads).
Profile under the pod's CPU allocation before choosing that value.

Each container is limited to 4 GB of memory and 2 CPUs, and each run to 60 minutes, unless `sandbox.memory`,
`sandbox.cpus`, and `timeoutMs` say otherwise. The limits apply per container: four concurrent runs may use 16 GB. If
concurrency times `sandbox.memory` exceeds what the server can spare, lower one of them, and set `timeoutMs` to the
longest run you expect. Docker drops limits that the kernel or a rootless daemon cannot enforce, so check that
`docker info` prints no warnings about memory or CPU support. Host runs (`sandbox: false`) have only the time limit.

## Logins and Docker homes

Without `sandbox.home`, the core gives each project its own Docker home, named after the path of `cwd`. That suits a
service with one fixed workspace. Otherwise, always set `home`:

- **Short-lived workspaces.** Each temporary checkout or directory has a new path, so without `home` its runs fail the
  login check and leave an empty volume behind.
- **Several clients.** Use one home per client, such as `home: 'client-42'`. Agents that share a home can read and replace
  its login and resume each other's sessions. Choose the name in your application; never take it from a request.

```js
await bridge.runToCompletion({
  harness: 'claude',
  prompt: 'Explain the public API',
  cwd: temporaryCheckout,
  sandbox: { kind: 'docker', home: 'client-42', memory: '4g', cpus: 2 },
  timeoutMs: 120_000,
});
```

Sign in to each home once, as the user that runs the service: `hbridge docker login claude --home client-42`. Where
nobody can sign in, Claude runs also accept a [setup token](REFERENCE.md#subscription-policy-and-api-opt-in) from the
core's environment, which then applies to every client. A session can be resumed only in the home that created it.
Remove a client's logins and sessions with `docker volume rm llmb-home-client-42`.

## Docker access

Access to the Docker daemon is equivalent to root on its host. Run hbridge as a dedicated unprivileged user and do not
expose the application's Docker access to its clients. Build the agent image as that user, so that file ownership
matches.

By default agents cannot reach the addresses on this server's network interfaces. Cloud providers often map the public
address by NAT, so it is not on any interface: list it in `sandbox.blockedNetworks`, together with the address of a
remote Docker host and any other public service that trusts this server's address. See the
[network reference](REFERENCE.md#network).

## Commits

With `sandbox.allowCommits`, the core prepares and imports each run's commits below `$XDG_DATA_HOME/llm-bridge/commits`.
Put that directory on persistent storage that Docker can mount: if an import fails or the core is killed, it holds the
only copy of the agent's commits. Alert on `cleanupIssues` with `resource: "commits"`, import them with
`hbridge import-commits`, and delete directories that you no longer need, because the core never does.

Give concurrent runs separate [worktrees](REFERENCE.md#worktrees). Commits of a second run to the same branch are held
back below `refs/hbridge/`, and those refs keep their objects until you delete them. Treat imported commits, including
branch names and messages, like any other input from the agent.

## Audit log and several clients

Give each client its own `home` and `label`, both chosen by your service and never taken from the request:

```js
const result = await bridge.runToCompletion({
  ...task,
  label: client.id, // Identifies the client in the audit log.
  cwd: client.workspace,
  sandbox: { kind: 'docker', home: client.id, memory: '4g', cpus: 2 },
});
```

The `home` [separates logins and sessions](#logins-and-docker-homes). The `label` only names the client in the audit log.

Set `HBRIDGE_AUDIT_LOG` in the environment of your application, or in `createClient({ env })`, to record who ran what,
with which permissions, and how many tokens it used. The [reference](REFERENCE.md#audit-log) lists the fields.

- Create a directory that only the service user can write to, such as `/var/log/hbridge` with mode 0700. Keep it outside
  every workspace and mount, so that no agent can change it.
- Use a local filesystem. Network filesystems do not guarantee that lines from several processes stay whole.
- Runs fail while the log cannot be opened, so monitor free space and permissions there.
- Requests that never reach the core are not recorded: SDK input errors, a full queue, and runs aborted while waiting.

`hbridge stats --since 24h --format json` returns totals for each client in `byLabel`, for example for a dashboard.
Codex reports session totals for resumed runs, so token totals count the earlier turns of those sessions again.

hbridge does not rotate the log. It opens the file for each record, so a tool can rename it at any time without a
restart or signal, and the next record starts a new file. With `logrotate`:

```
/var/log/hbridge/audit.jsonl {
    su hbridge hbridge
    monthly
    rotate 12
    missingok
    nocreate
    compress
    delaycompress
}
```

Keep `delaycompress`: a record that is being written during the rename still goes to the old file. Do not use
`copytruncate`, which loses records written between the copy and the truncation. To summarize a rotated file, point
`HBRIDGE_AUDIT_LOG` at an uncompressed copy when you run `hbridge stats`.

## Kubernetes

Run the application as a process that receives the pod's termination signal. On SIGTERM, stop new HTTP
work, abort queued/active requests, and await `bridge.close()`. Set `terminationGracePeriodSeconds` above
the bridge's cleanup allowance and your server shutdown overhead; 150 seconds leaves headroom for the
default 120-second cancellation allowance. Kubernetes defaults to 30 seconds and can forcibly terminate
remaining processes after the grace period. See
[pod termination](https://kubernetes.io/docs/concepts/workloads/pods/pod-lifecycle/#pod-termination).

Set resource requests and limits using measurements of the application, native workers, and any provider
processes running in the pod. CPU limits can throttle execution; memory limits can cause termination rather
than graceful cleanup. See [Kubernetes resource management](https://kubernetes.io/docs/concepts/configuration/manage-resources-containers/).

Pooling preserves the core's Docker default and never falls back to host execution. A deployment using
that default must supply the core's Docker daemon connection, agent image, authentication, and workspace
mounts. This repository does not provide a Kubernetes Jobs execution backend. Native host execution remains
an explicit `sandbox: false` choice, with isolation supplied by the deployment.

## Repeatable startup benchmark

```sh
yarn build:release
yarn build:node
node scripts/benchmark-core-pool.mjs isolated 500
node scripts/benchmark-core-pool.mjs pooled 500
```

This measures sequential `protocol.info` calls through the published SDK and release core, including startup,
process rotation, IPC, and shutdown. It does not run providers, consume model quota, or measure total pod
CPU/memory. Run each mode under your platform's resource profiler and repeat with a representative mixed
workload before estimating infrastructure savings.

`node scripts/benchmark-sdk-decoder.mjs` measures three 4 MiB payloads delivered in 1 KiB fragments,
reporting decoder CPU time and whole-Node-process peak RSS. Pass a saved earlier decoder module's path
as its first argument to compare versions in separate processes. This deliberately fragmented workload
exposes repeated-prefix-copying costs; its peak RSS is not a pod memory estimate or an unread-event budget.
