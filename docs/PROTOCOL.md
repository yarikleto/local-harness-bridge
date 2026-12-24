# Core process protocol, version 1

Any language can execute the native `hbridge rpc` binary. It accepts UTF-8 JSONL on stdin and writes only
UTF-8 JSONL responses on stdout. Diagnostics belong on stderr. No Node.js or Rust toolchain is needed at runtime.
This protocol is independent of the SDK and provider-native protocols.

## Envelopes

Every request uses a string or integer `id`, `version: 1`, `method`, and object `params`:

```json
{"version":1,"id":"review","method":"run","params":{"stream":true,"spec":{"harness":"codex","prompt":"Review this repository","cwd":"/workspace"}}}
```

A streaming response wraps a normalized event with the same id:

```json
{"version":1,"id":"review","event":{"type":"text","text":"Looks good."}}
{"version":1,"id":"review","event":{"type":"done","result":{"harness":"codex","ok":true,"text":"Looks good.","exitCode":0,"signal":null,"durationMs":1234,"stderr":""}}}
```

`stream: false` emits only the final `done` event, with no replay storage for intermediate events.
Only `done.result` determines success. An intermediate `error` may describe a provider retry.
`done` is emitted after required container and scratch cleanup. Cleanup failures set `ok: false`
and populate `cleanupIssues`, independently of any execution `error`.

Control responses have `result` or `error`, rather than `event`:

```json
{"version":1,"id":"info","method":"protocol.info","params":{}}
{"version":1,"id":"info","result":{"version":1,"coreVersion":"0.3.0","methods":["run","cancel"]}}
```

The example method list is abbreviated. Unsupported versions, malformed requests, and unknown methods return
`error: {kind, message}`. A malformed JSON record without a usable id has `id: null`. Ids must be unique
for runs during a connection; they remain reserved after completion. A connection supports up to 128 run ids.

## Cancellation and lifetime

Keep stdin open until the response arrives. Closing stdin, breaking stdout, SIGINT, or SIGTERM cancels
owned runs and performs cleanup. Explicit cancellation leaves the connection usable and emits an aborted
final result for the target run:

```json
{"version":1,"id":"cancel-1","method":"cancel","params":{"runId":"review"}}
```

The cancellation request receives `{cancelled: true}` if the id is known. Run timeout and cancellation cover
login checks and provider execution. Docker creation must settle before removing its reserved container name,
so a slow/unresponsive daemon may delay cancellation while bounded creation and cleanup finish.
Use a 120-second transport shutdown allowance; sending SIGKILL can prevent cleanup.

A client may keep a subprocess alive across sequential operations. Use fresh ids, remember that completed
run ids remain reserved, and rotate the process before exceeding the 128-run connection limit. A reusable
worker can serve one operation at a time to keep forced termination local to that operation; admission and
waiting-byte limits belong to the language integration. Keep the launch directory consistent with relative
path semantics, and retire idle workers when the application no longer needs them.

SDKs should drain stdout concurrently, bound their own replay storage, and preserve final results.
Input records are bounded to 16 MiB. Each provider record is bounded by `RunSpec.maxRecordBytes` (4 MiB default).
Response envelopes can include accumulated final text larger than a provider record; SDK response limits
must account for this (Node SDK `maxResponseBytes`, 16 MiB default).

## RunSpec

| Field | Type / default |
| --- | --- |
| `harness`, `prompt` | Required: `claude` or `codex`, nonempty string |
| `cwd`, `addDirs` | Optional working directory / extra directory strings; relative to core launch cwd |
| `images` | Optional, default `[]`: at most 10 image paths (`png`, `jpg`, `jpeg`, `webp`; each a regular file of at most 20 MiB), relative to core launch cwd. Codex receives `-i`; Claude gets each image directory as an add-dir and the paths appended to the prompt for its Read tool. Docker mounts each read-only. A violation fails with `invalid_spec` naming the entry |
| `permission` | `read-only` (default), `edit`, `full` |
| `model`, `effort` | Optional model; `minimal`, `low`, `medium`, `high`, `xhigh`, `max` |
| `systemPrompt`, `resume` | Optional appended instructions / earlier session UUID |
| `schema` | Optional JSON Schema object; successful parsed answer is `result.structured` |
| `ephemeral` | Optional boolean; conflicts with `resume` |
| `timeoutMs`, `maxRecordBytes` | Optional positive timeout / provider record byte limit |
| `env` | Optional object of string values, merged into sanitized child environment |
| `allowApiKeys` | Default false; provider API keys/endpoints are removed unless enabled |
| `requireSubscription` | Default `!allowApiKeys`; preflight login and runtime billing checks |
| `extraArgs` | Trusted provider arguments; never forward untrusted input |
| `bin` | Optional local provider binary path/name, only used with `sandbox: false` |
| `sandbox` | Default Docker; false explicitly runs on host; object customizes Docker |

Docker options: `kind: "docker"`, `image` (`llmb-agent`), `home` (`default`), `network`, `cpus`, `memory`,
`mounts` (extra writable host paths), and `dockerArgs` (trusted container arguments).
`signal` is a JavaScript object and is never transmitted; SDKs translate it to `cancel`.
`eventBufferBytes` bounds retained delivery/replay events in the core and SDK; result-only execution ignores it.

Normalized event types: `start`, `text`, `reasoning`, `tool_call`, `tool_result`, `usage`, `rate_limit`,
`error`, `unknown`, `done`. Provider-derived events preserve the original record in optional `raw`.
The Node SDK exports the complete event and result types from `harness-bridge`.

## Control methods

| Method | Parameters | Result |
| --- | --- | --- |
| `protocol.info` | `{}` | Protocol/core versions and supported methods |
| `doctor` | `{harnesses?, sandbox?}` | Diagnostic report array; Docker default |
| `config.load` | `{paths?, required?, explicit?}` | `{config, sources}` |
| `config.resolve` | `{config, profile?, overrides}` | Validated RunSpec; layered env values |
| `config.schema` | `{source}` | Parsed schema (inline JSON or filename) |
| `worktree.add` | `{repo, options?: {branch?, base?, name?}}` | Worktree info |
| `worktree.list` | `{repo}` | Worktree info array |
| `worktree.remove` | `{repo, path, options?: {deleteBranch?, force?}}` | null |
| `worktree.prune` | `{repo}` | Removed managed paths |
| `docker.gc` | `{}` | Removed orphan container names |

Management operations and paths are trusted caller inputs. SDKs should expose domain-specific APIs rather than
forwarding HTTP request bodies into arbitrary methods. No credentials are embedded in envelopes by the core.

## Python example without an SDK

Only Python's standard library is used. Install `hbridge` on PATH and prepare Docker credentials first:

```python
import json
import subprocess

with subprocess.Popen(
    ["hbridge", "rpc"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
    text=True, encoding="utf-8", bufsize=1,
) as core:
    request = {
        "version": 1, "id": "1", "method": "run",
        "params": {"stream": True, "spec": {
            "harness": "codex", "prompt": "Summarize this repository",
            "cwd": "/absolute/path/to/repository", "permission": "read-only",
            "timeoutMs": 300000,
        }},
    }
    core.stdin.write(json.dumps(request) + "\n")
    core.stdin.flush()
    try:
        for line in core.stdout:
            message = json.loads(line)
            if "error" in message:
                raise RuntimeError(message["error"]["message"])
            event = message["event"]
            if event["type"] == "text":
                print(event["text"])
            if event["type"] == "done":
                result = event["result"]
                if not result["ok"]:
                    raise RuntimeError(result.get("error", result.get("cleanupIssues")))
                break
        else:
            raise RuntimeError("core exited without a final result")
    finally:
        core.stdin.close()  # EOF also cancels if an exception interrupted the run.
    core.wait(timeout=120)
```

Java can use `ProcessBuilder` with the same envelopes. Future language packages do not need provider-specific
flag mapping, stream parsers, authentication rules, or Docker implementation.
