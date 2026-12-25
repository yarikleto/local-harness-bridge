# Core process protocol, version 1

Any language can execute the native `hbridge rpc` binary. It accepts UTF-8 JSONL on stdin and writes only
UTF-8 JSONL responses on stdout. Diagnostics belong on stderr. No Node.js or Rust toolchain is needed at runtime.
This protocol is independent of the SDK and provider-native protocols.

[`protocol/v1.schema.json`](protocol/v1.schema.json) is the machine-readable contract: a JSON Schema (draft 2020-12) of
every request and response, for generating types or checking messages. `hbridge protocol schema` prints the version that
belongs to an installed core. The tables in this document are generated from it. A `?` marks a field that may be absent.

Later cores of version 1 may add optional members, methods, and accepted values of request options, such as another
provider for `harness`. They do not remove or rename anything, change a default or a meaning, or reject what was accepted
before. Ignore members that you do not know in responses, events, and results. New values of `harness` appear there only
after you requested them, or in the reports of `doctor` without `harnesses`. An older core rejects a RunSpec with fields
or values that it does not know.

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
`done` is emitted after required container and scratch cleanup. [Results](#results) describes its `result`.

Control responses have `result` or `error`, rather than `event`:

```json
{"version":1,"id":"info","method":"protocol.info","params":{}}
{"version":1,"id":"info","result":{"version":1,"coreVersion":"0.3.0","methods":["run","cancel"]}}
```

The example method list is abbreviated. Unsupported versions, malformed requests, and unknown methods return an
[error response](#error-responses). Ids must be unique for runs during a connection; they remain reserved after
completion. A connection supports up to 128 run ids.

### Requests

<!-- schema:Request -->

A request. Unknown methods and parameters that the core cannot use are answered with an error response.

| Field | Type | Description |
| --- | --- | --- |
| `version` | `1` | The protocol version. |
| `id` | `string \| integer` | Chosen by the client. Write an integer without a fraction or exponent, within 64 bits. The id of a run stays reserved until the connection closes. |
| `method` | `string` | One of `Methods`. |
| `params?` | `object` | The method's parameters. Defaults to `{}`. |

<!-- /schema -->

### Responses

<!-- schema:Response -->

An answer. `run` is answered by event responses, the last of which carries `done`; every other method by one result or error response.

| Name | Meaning | Fields |
| --- | --- | --- |
| `EventResponse` | An event of a run. | `version` `1`: The protocol version.<br>`id` `string \| integer`: The request's id.<br>`event` `Event` |
| `ResultResponse` | The result of a control method. | `version` `1`: The protocol version.<br>`id` `string \| integer`: The request's id.<br>`result` `any`: The method's `result` in `Methods`. |
| `ErrorResponse` | The core could not fulfil the request. | `version` `1`: The protocol version.<br>`id` `any`: The request's id as it was sent, even if it is not an `Id`, or null if it could not be read.<br>`error` `RequestError` |

<!-- /schema -->

### Error responses

<!-- schema:RequestError -->

Why a request failed. Problems of a run are in its result instead.

| Field | Type | Description |
| --- | --- | --- |
| `kind` | `"protocol" \| "invalid_spec" \| "agent"` | `protocol`: the record is not a valid request, or the id or number of runs is exhausted. `invalid_spec`: the method is unknown or failed. `agent`: the core failed internally during a run. |
| `message` | `string` | Explanation for people; its text may change. |

<!-- /schema -->

## Cancellation and lifetime

Keep stdin open until the response arrives. Closing stdin, breaking stdout, SIGINT, SIGTERM, or SIGHUP cancels
owned runs and performs cleanup. A core that was started with SIGHUP ignored, as `nohup` does, keeps ignoring
it. Explicit cancellation leaves the connection usable and emits an aborted final result for the target run:

```json
{"version":1,"id":"cancel-1","method":"cancel","params":{"runId":"review"}}
```

The cancellation request receives `{cancelled: true}` if the id is known. Run timeout and cancellation cover
login checks and provider execution. A Docker run checks the login in its own container before releasing the
prompt. Docker creation must settle before removing its reserved container name,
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

<!-- schema:RunSpec -->

A run. The core reports a problem with it as an `invalid_spec` error in the final result, not as an error response.

| Field | Type | Description |
| --- | --- | --- |
| `harness` | `"claude" \| "codex"` | A provider. Later cores may accept more. |
| `prompt` | `string` | The task. It must contain more than whitespace. |
| `model?` | `string` | Provider model ID or alias. The provider chooses when this is absent or empty. |
| `effort?` | `"minimal" \| "low" \| "medium" \| "high" \| "xhigh" \| "max"` | Reasoning effort. Both providers receive `minimal` as `low`. |
| `cwd?` | `string` | Working directory. Relative paths start at the directory in which the core was started. Without it, a Docker run gets an empty temporary directory, and a host run uses the core's directory. In Docker it also selects the default `home`. |
| `addDirs?` | `string[]` | More directories that the agent may access, resolved like `cwd`. Default `[]`. |
| `images?` | `string[]` | Image files for the prompt, resolved like `cwd`: `png`, `jpg`, `jpeg`, or `webp`, each a regular file of at most 20 MiB. Codex receives them as attachments, and Claude opens them with its Read tool. Docker mounts them read-only. At most 10 entries. Default `[]`. |
| `permission?` | `"read-only" \| "edit" \| "full"` | What the agent may do in its workspaces. Default `"read-only"`. |
| `systemPrompt?` | `string` | Instructions appended to the provider's system prompt, at most 102400 bytes of UTF-8. |
| `resume?` | `string` | `sessionId` (a UUID) of an earlier result. In Docker, only the `home` that created a session can resume it. Conflicts with `ephemeral`. |
| `schema?` | `object` | JSON Schema for the answer, at most 102400 bytes as compact JSON. The parsed answer is `structured` in the result. |
| `ephemeral?` | `boolean` | Do not store the session, so that it cannot be resumed. Default `false`. |
| `timeoutMs?` | `number` | Milliseconds until the core stops the run, on the host and in Docker. Defaults to 60 minutes; `0` means no deadline. At most 2147483647. |
| `eventBufferBytes?` | `integer` | Bytes of undelivered events, as UTF-8 JSON, before the run fails with `event_overflow`. Defaults to 8 MiB. Result-only runs ignore it. Write it without a fraction or exponent. At least 1. At most 9007199254740991. |
| `maxRecordBytes?` | `integer` | Bytes of one provider record before the run fails with `agent`. Defaults to 4 MiB. Write it without a fraction or exponent. At least 1. At most 9007199254740991. |
| `env?` | `object of string` | Environment variables of the provider. Host runs add them to the caller's environment without its credentials; containers receive only these. Default `{}`. |
| `allowApiKeys?` | `boolean` | Keep provider API keys and endpoints in the provider's environment. Default `false`. |
| `requireSubscription?` | `boolean` | Check the login before the run, and stop the run if the provider reports API billing. Defaults to the opposite of `allowApiKeys`. |
| `extraArgs?` | `string[]` | Trusted arguments for the provider's command line. Never forward untrusted input. Claude rejects `--settings`, `--setting-sources`, and `--bare` while a subscription is required. Default `[]`. |
| `bin?` | `string` | Path or name of the provider's executable for runs on the host. Relative paths are resolved like `cwd`, and plain names are looked up in `PATH`. Defaults to `LLMB_CLAUDE_BIN` or `LLMB_CODEX_BIN`, then to the provider's name. |
| `sandbox?` | `false \| DockerSandbox` | Where the run executes: Docker with these options, or `false` for the host. Default `{"kind":"docker"}`. |
| `label?` | `string` | Client or tenant for the operator's audit log: letters, digits, `.`, `_`, and `-`, starting with a letter or digit. It has no other effect and never reaches the provider. At most 64 characters. |

<!-- /schema -->

The core reports an invalid `spec`, including unknown fields, as an `invalid_spec` error in the final result. The schema
finds most of these problems before sending. It cannot express limits in bytes, the syntax of addresses, whether files
exist, and conflicts with options inside `extraArgs` or `dockerArgs`; the descriptions mention them.

Claude receives the directory of each image as an additional directory. On the host it can therefore read the other files
in that directory; in Docker only the images themselves are mounted.

`signal` in the Node SDK is a JavaScript object and is never transmitted; SDKs translate it to `cancel`.
`eventBufferBytes` bounds retained delivery/replay events in the core and SDK.

### Docker options

<!-- schema:DockerSandbox -->

Options of the container for a run.

| Field | Type | Description |
| --- | --- | --- |
| `kind` | `"docker"` | Selects Docker. |
| `image?` | `string` | Local image that contains the provider CLIs, built by `hbridge docker build`. It is never pulled. Default `"llmb-agent"`. |
| `home?` | `string` | Name of the Docker home, the volume with provider logins and sessions. Defaults to the home of the project that contains `cwd`, or to `default` without `cwd`. |
| `network?` | `string` | `docker run --network` value, used without restrictions. By default the agent reaches only the public internet, without the addresses of the machine that runs the core. Conflicts with `blockedNetworks`. |
| `blockedNetworks?` | `string[]` | IP addresses or CIDR ranges to block besides the defaults. A range must not have bits set after its prefix. Conflicts with an explicit network, also one in `dockerArgs`. At most 1024 entries. Default `[]`. |
| `cpus?` | `number` | CPU time limit in CPUs: at least 0.01, or `0` for no limit. It may exceed the machine's CPU count. Default `2`. |
| `memory?` | `string` | Memory limit including swap, as a Docker size such as `512m`, or `0` for no limit. Docker checks the size when it creates the container. Default `"4g"`. |
| `allowCommits?` | `boolean` | Let the agent commit in the repositories of `cwd` and `addDirs`. It works on a private Git directory, and the core imports the new commits after the run; `commits` in the result lists the outcome. `.git` stays read-only. No effect with `read-only` permission. Default `false`. |
| `mounts?` | `string[]` | More host paths that the agent can write, resolved like `cwd` and mounted at the same path. Default `[]`. |
| `dockerArgs?` | `string[]` | Trusted arguments for `docker create`. Never forward untrusted input. A memory or CPU option here replaces `memory` or `cpus`, and a network option counts as an explicit `network`. Default `[]`. |

<!-- /schema -->

`home` names the Docker volume with provider logins and sessions. When it is omitted, the core derives a name from
`cwd`: one per Git repository, including its worktrees and subdirectories, or one per directory outside Git. Without
`cwd` it is `default`, the home that every project shared in earlier versions; request it explicitly to keep using it.
Set `home` when workspaces are temporary, because each new path otherwise needs its own login. An `auth` error names
the resolved home and the login command.

The operator can start the core with `HBRIDGE_AUDIT_LOG` to [record every run](REFERENCE.md#audit-log). No request can
change that setting. A run fails with a `spawn` error if its log cannot be opened, and an `audit` cleanup issue reports a
record that could not be written after the run.

## Events

<!-- schema:Event -->

Progress of a run. Events that come from a provider carry its record in `raw`, whose format belongs to the provider and is not part of this contract. `hbridge run --format jsonl` prints events without `raw`, except in `unknown`, unless `--raw` is given.

| Name | Meaning | Fields |
| --- | --- | --- |
| `start` | The provider started a session. | `harness` `"claude" \| "codex"`: A provider. Later cores may accept more.<br>`sessionId?` `string`: Session to pass as `resume`.<br>`model?` `string`: The model, when it is known.<br>`auth?` `"subscription" \| "api-key"`: What pays for the run, when the provider reports it.<br>`raw?` `any`: The provider's record. |
| `text` | A message of the agent. | `text` `string`: The whole message.<br>`raw?` `any`: The provider's record. |
| `reasoning` | Reasoning that the provider shows. | `text` `string`: The reasoning.<br>`raw?` `any`: The provider's record. |
| `tool_call` | The agent calls a tool. | `id` `string`: Identifies the call.<br>`name` `string`: The tool.<br>`input?` `any`: The tool's input in its own format. Absent if the provider reported none.<br>`raw?` `any`: The provider's record. |
| `tool_result` | A tool call finished. | `id` `string`: `id` of the call.<br>`output` `string`: What the tool returned, as text.<br>`isError` `boolean`: Whether the tool failed.<br>`raw?` `any`: The provider's record. |
| `usage` | The provider reported its accounting. | `usage` `Usage`<br>`raw?` `any`: The provider's record. |
| `rate_limit` | The provider reported the state of the quota. | `info` `RateLimitInfo`<br>`raw?` `any`: The provider's record. |
| `error` | A problem that the provider may still recover from. Only the final result tells whether the run failed. | `error` `RunError`<br>`raw?` `any`: The provider's record. |
| `unknown` | A provider record without a normalized form. | `raw` `any`: The provider's record, or the text of a line that is not a JSON object. |
| `done` | The run and its cleanup finished. It is always the last event and occurs once. | `result` `RunResult` |

<!-- /schema -->

The Node SDK exports TypeScript types of events and results from `harness-bridge`.

## Results

<!-- schema:RunResult -->

The outcome of a run, after its cleanup.

| Field | Type | Description |
| --- | --- | --- |
| `harness` | `any` | The provider that ran. A failed run returns the request's value even if it is not a `Harness`, or null if there was none. |
| `ok` | `boolean` | Whether the run succeeded: true exactly when there is neither an `error` nor a cleanup issue. |
| `text` | `string` | The final answer. It may be empty, also after success. |
| `sessionId?` | `string` | Session to pass as `resume`. |
| `structured?` | `any` | The answer as JSON, when the request had a `schema`. |
| `usage?` | `Usage` |  |
| `error?` | `RunError` | Why the execution failed. |
| `cleanupIssues?` | `CleanupIssue[]` | Cleanup that failed, independently of `error`. |
| `newRepositories?` | `NewRepositories` | Git repositories to review. They never change `ok`. Absent when nothing new was found and every directory was checked. |
| `commits?` | `CommitReport` | Commits of the agent. Present when a run with `allowCommits` left something to import, also if it failed. Held commits do not change `ok`. |
| `exitCode` | `integer \| null` | Exit code of the provider, or of a container that ended before the provider started. Null if the run was refused before that, or if a signal stopped it. |
| `signal` | `string \| null` | Signal that stopped the provider, such as `SIGTERM`. |
| `durationMs` | `integer` | Milliseconds from the start of the run until its cleanup finished. |
| `stderr` | `string` | The last 64 KiB of the provider's stderr. |

<!-- /schema -->

Only `ok` determines success. A cleanup failure sets `ok: false` and populates `cleanupIssues`, independently of any
execution `error`.

### Errors of runs

<!-- schema:RunError -->

A problem of a run.

| Field | Type | Description |
| --- | --- | --- |
| `kind` | `"auth" \| "billing" \| "rate_limit" \| "timeout" \| "aborted" \| "spawn" \| "invalid_spec" \| "schema" \| "event_overflow" \| "agent"` | Why a run failed. `auth`: no usable login. `billing`: the provider would bill an API key although a subscription is required. `rate_limit`: the provider's quota is used up. `timeout`: `timeoutMs` passed. `aborted`: the run was cancelled. `spawn`: the run could not be started. `invalid_spec`: the request is not valid. `schema`: the answer does not match the requested schema, or the provider does not accept the schema. `event_overflow`: `eventBufferBytes` was exceeded. `agent`: any other failure of the provider. |
| `message` | `string` | Explanation for people; its text may change. |

<!-- /schema -->

### Usage

<!-- schema:Usage -->

Accounting as the provider reports it. Claude totals describe the run; Codex totals of a resumed session include its earlier turns. Numbers may be written with a fraction, such as `10.0`.

| Field | Type | Description |
| --- | --- | --- |
| `inputTokens?` | `number` | Tokens read, including cached ones. |
| `outputTokens?` | `number` | Tokens written. |
| `cachedInputTokens?` | `number` | Part of `inputTokens` that came from the cache. |
| `reasoningTokens?` | `number` | Tokens spent on reasoning. |
| `costUsd?` | `number` | The provider's estimate in US dollars at API prices. A subscription run is not billed this amount. |

<!-- /schema -->

### Rate limits

<!-- schema:RateLimitInfo -->

State of the subscription's quota.

| Field | Type | Description |
| --- | --- | --- |
| `status` | `string` | The provider's own word, or `unknown`. |
| `resetsAt?` | `number` | When the quota resets, in Unix seconds. |
| `utilization?` | `object of number` | Used fraction of each quota window by its name, such as `five_hour`. |

<!-- /schema -->

### Cleanup issues

<!-- schema:CleanupIssue -->

Something that the run had to clean up or record but could not.

| Field | Type | Description |
| --- | --- | --- |
| `resource` | `"container" \| "scratch" \| "audit" \| "commits"` | `audit` means that the run could not be written to the operator's audit log. `commits` means that the agent's commits were not completely imported; `name` is the directory that keeps them. Accept other values, because later cores may add some. |
| `name` | `string` | The container, directory, or file. |
| `message` | `string` | What went wrong. |

<!-- /schema -->

### New repositories

<!-- schema:NewRepositories -->

Git repositories that appeared during a Docker run in directories that the agent could write: `cwd`, `addDirs`, and `sandbox.mounts`. Review them: using Git in one, or staging it, runs commands from its configuration.

| Field | Type | Description |
| --- | --- | --- |
| `paths` | `string[]` | Host directories that gained a `.git` entry, or whose `.git` file named a Git directory that did not exist before. At most 100 entries. |
| `complete` | `boolean` | False when the list was cut or not every directory could be checked before and after the run. Then more repositories may be new, and those that existed in an unchecked directory were not protected from the agent, so review them too. |

<!-- /schema -->

```json
{"newRepositories":{"paths":["/workspace/nested"],"complete":true}}
```

This is information for the user. `complete: false` can come with an empty `paths`.

### Commits

<!-- schema:CommitReport -->

What became of the commits of a run with `allowCommits`. Their content is unreviewed, and the agent chooses branch names: escape them before showing them or passing them to a shell.

| Field | Type | Description |
| --- | --- | --- |
| `imported` | `ImportedCommits[]` | Branches that were fast-forwarded or created. |
| `held` | `HeldCommits[]` | Refs that the core did not apply. |

<!-- /schema -->

<!-- schema:ImportedCommits -->

A branch that now has the agent's commits.

| Field | Type | Description |
| --- | --- | --- |
| `repository` | `string` | Top directory of the checkout. |
| `ref` | `string` | Full name, such as `refs/heads/main`. The agent chooses the names of new branches. |
| `commit` | `string` | The branch's commit, as a complete object name. |
| `newCommits` | `integer` | Number of commits that were added. Not negative. |
| `previous?` | `string` | Where the branch was before. Absent when the import created it. |

<!-- /schema -->

<!-- schema:HeldCommits -->

A ref that was not applied. Its commits stay reachable in the repository.

| Field | Type | Description |
| --- | --- | --- |
| `repository` | `string` | Top directory of the checkout. |
| `ref` | `string` | Full name that the agent used, `HEAD` for commits that are on no branch, or `stash@{<n>}` for an entry of its stash. |
| `commit` | `string` | Its commit, as a complete object name. |
| `keptAs` | `string` | Ref below `refs/hbridge/` that keeps the commits. |
| `reason` | `string` | Explanation for people. |

<!-- /schema -->

If the transfer itself failed, `cleanupIssues` has an entry with the resource `commits`, whose message tells how to
[import the commits later](REFERENCE.md#commits).

## Control methods

<!-- schema:Methods -->

The parameters and result of each method; not a message by itself. For control methods the core checks less than this schema, for example it ignores options of the wrong type and uses its working directory when `repo` is missing. Send only what the schema allows.

| Method | Meaning | Parameters | Result |
| --- | --- | --- | --- |
| `run` | Runs a provider. Answered by events; `done` carries the result, also for an invalid `spec`. | `spec` `RunSpec`<br>`stream?` `boolean`: `false` omits every event except `done`. Default `true`. | Events |
| `cancel` | Stops a run, which then ends with an `aborted` error. | `runId` `string \| integer`: `id` of the `run` request. | `cancelled` `boolean`: Whether the connection knows a run with this id. True also for a finished run. |
| `doctor` | Checks installed providers and their logins. | `harnesses?` `("claude" \| "codex")[]`: Providers to check. Defaults to all that the core knows, which may be more in later cores.<br>`sandbox?` `false \| DockerSandbox`: Where to check, as in a RunSpec. Default `{"kind":"docker"}`.<br>`cwd?` `string`: Selects the Docker home, as in a RunSpec. | `HarnessReport[]` |
| `worktree.add` | Creates a managed worktree, or returns the managed one that already has the branch. | `repo` `string`: A directory in the repository.<br>`options?` `object`<br>`options.branch?` `string`: Branch to check out or create. Defaults to a new unique one.<br>`options.base?` `string`: Where a new branch starts. Default `"HEAD"`.<br>`options.name?` `string`: Part of the generated branch name. Default `"task"`. | `WorktreeInfo` |
| `worktree.list` | Lists every checkout of a repository. | `repo` `string`: A directory in the repository. | `WorktreeInfo[]` |
| `worktree.remove` | Removes a managed worktree, never another checkout. Without `force`, it refuses uncommitted changes, submodules, and, with `deleteBranch`, unmerged commits. | `repo` `string`: A directory in the repository.<br>`path` `string`: The worktree's directory.<br>`options?` `object`<br>`options.deleteBranch?` `boolean`: Also delete its branch. Default `false`.<br>`options.force?` `boolean`: Discard work. Default `false`. | `null` |
| `worktree.prune` | Removes managed directories that are no longer worktrees. Returns their paths. | `repo` `string`: A directory in the repository. | `string[]` |
| `docker.gc` | Removes containers that interrupted runs left behind. Returns their names. If some cannot be removed, the error message ends with JSON: `removed` names and `failures`, each a `CleanupIssue`. | `object` | `string[]` |
| `config.load` | Reads and merges configuration files. | `paths?` `string[]`: Files from lowest to highest precedence. Defaults to the user's file, then `explicit`.<br>`required?` `string[]`: Those of the files that must exist. Others are skipped when they are missing. Default `[]`.<br>`explicit?` `string`: File to add when `paths` is absent. Defaults to `LLMB_CONFIG` in the core's environment. | `config` `Config`<br>`sources` `string[]`: The files that were read. |
| `config.resolve` | Combines the defaults, a profile, and overrides into a valid RunSpec. `env` is combined by variable; other fields are replaced. | `config` `Config`<br>`profile?` `string`: Name of a profile.<br>`overrides` `object`: RunSpec fields, including `prompt`. As in a profile, `schema` may also be a filename or JSON text. | `RunSpec` |
| `config.schema` | Reads a JSON Schema for `schema` in a RunSpec. | `source` `string`: A filename, or the schema itself as JSON text. | `object` |
| `protocol.info` | Describes the core. | `object` | `version` `1`: The protocol version.<br>`coreVersion` `string`: The release of the core.<br>`methods` `string[]`: Every method that the core supports. |

<!-- /schema -->

### Provider reports

<!-- schema:HarnessReport -->

Diagnostics of one provider.

| Field | Type | Description |
| --- | --- | --- |
| `harness` | `"claude" \| "codex"` | A provider. Later cores may accept more. |
| `bin` | `string` | The executable on the host, or `docker:` and the image. |
| `home?` | `string` | The Docker home that was checked. Absent on the host. |
| `installed` | `boolean` | Whether the provider answered `--version`. |
| `version?` | `string` | The provider's version. |
| `loggedIn?` | `boolean` | Whether the provider has a login, also one that would bill an API key. |
| `authDetail?` | `string` | The provider's own login status. |
| `missingFlags` | `string[]` | Flags that the core uses and the installed version lacks. |
| `unverifiedCapabilities?` | `string[]` | Commands whose flags could not be checked. |
| `problems` | `string[]` | Explanations for people. Empty when everything is in order. |

<!-- /schema -->

### Worktrees

<!-- schema:WorktreeInfo -->

A checkout of a repository.

| Field | Type | Description |
| --- | --- | --- |
| `path` | `string` | Its directory. |
| `branch?` | `string` | Its branch. Absent when `HEAD` is detached. |
| `head?` | `string` | Its commit. Absent for a bare repository, which Git lists too. |
| `managed` | `boolean` | Whether the core created it and may remove it. |

<!-- /schema -->

### Configuration

<!-- schema:Config -->

Merged configuration files, with absolute paths.

| Field | Type | Description |
| --- | --- | --- |
| `defaults` | `Profile` | Applied to every run. |
| `profiles` | `object of Profile` | Named profiles, applied over the defaults. |

<!-- /schema -->

A `Profile` has the fields of a RunSpec except `prompt`, all of them optional, and a `description`. Its `schema` may
also be a filename or JSON text. An unknown field is an error.

### Trust

Management operations and paths are trusted caller inputs. SDKs should expose domain-specific APIs rather than
forwarding HTTP request bodies into arbitrary methods. No credentials are embedded in envelopes by the core.

## Python example without an SDK

Only Python's standard library is used. Install `hbridge` on PATH, and run `hbridge docker build` and
`hbridge docker login codex` in the repository first:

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
