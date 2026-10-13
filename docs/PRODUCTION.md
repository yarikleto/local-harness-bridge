# Production services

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
`requestTimeoutMs`. Provider `RunSpec.timeoutMs` begins when the native core executes the run; use an
application deadline through `AbortSignal` to bound waiting plus execution.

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
