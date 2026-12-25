# Examples

The same small app in three languages: a local server that sends a prompt to Claude Code and streams the answer. Each one
starts the `hbridge` program and uses only the language's standard library.

| Language | Needs | Start |
| --- | --- | --- |
| [Node.js](node) | Node.js 22 or newer | `node examples/node/server.mjs` |
| [Python](python) | Python 3.9 or newer | `python3 examples/python/server.py` |
| [Go](go) | Go 1.22 or newer | `go run -C examples/go .` |

## Run one

[Install `hbridge`](../README.md#quick-start), build the agent image, and sign in once for the examples:

```bash
hbridge docker build
hbridge docker login claude --home example-app
```

Start a server from the root of this repository. The agent can read the directory in `AGENT_WORKSPACE`:

```bash
AGENT_WORKSPACE="$PWD" node examples/node/server.mjs
```

Then ask something from another terminal:

```bash
curl -N http://127.0.0.1:3000/ask -H 'Content-Type: application/json' -d '{"prompt":"What does this project do?"}'
```

The answer arrives as one JSON object per line, while the agent writes it:

```json
{"type":"text","text":"This project gives local apps access to coding agents."}
{"type":"done","session":"0f8fad5b-d9cb-469f-a165-70867728950e"}
```

To continue the conversation, send the `session` with the next prompt. A failed run ends with a line such as
`{"type":"error","kind":"rate_limit"}`, and the server prints the details. The
[protocol](../docs/PROTOCOL.md#errors-of-runs) lists the kinds.

## What to copy

`hbridge.mjs`, `hbridge.py`, and `hbridge.go` start an agent, read its events, and stop it. You can copy them into your app.
The server around them shows what else a real app needs:

- **The app decides, not the request.** Only the prompt and the session come from outside. The directory, permission, and
  login are fixed in the code.
- **Limits.** At most two agents run at a time, a run stops after five minutes, and large requests are refused.
- **No forgotten agents.** When the client disconnects or the server closes, the agent stops and its container is removed.
- **Only for this machine.** The server listens on `127.0.0.1` and refuses requests that other websites in your browser
  could send. It has no login of its own, so do not expose it to a network. See
  [acceptable use](../docs/REFERENCE.md#acceptable-use).

## Test them

`node examples/test.mjs` starts every example with the `hbridge` from `core/target/debug` and a fake agent, and checks that all
of them behave the same. It needs no Docker, login, or quota. Name languages to test only those: `node examples/test.mjs go`.
