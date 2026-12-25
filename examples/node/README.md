# Node.js examples

These examples run inside this repository. To use the SDK in your own project, follow the [local application guide](../../docs/LOCAL_APPS.md).

Both examples import `local-harness-bridge` as an installed library. Yarn links the SDK workspace; neither example imports the Rust core or files from the SDK source directory.

From the repository root, install dependencies and build the core and SDK:

```sh
yarn install
yarn build
export HBRIDGE_BIN="$PWD/core/target/debug/hbridge"
```

The examples use Docker with read-only workspace access. Build the core's agent image with `hbridge docker build` first, and sign in with `hbridge docker login claude` in the workspace that the agent will read: each project has its own login. The commands below use this repository. If you point the server at temporary workspaces, set `sandbox.home` in its RunSpec. See the root README for setup. The native core is responsible for the provider, permissions, and cleanup.

Run the command-line example:

```sh
yarn workspace @local-harness-bridge/node-examples basic "Explain this repository"
```

Run the Express server:

```sh
EXAMPLE_WORKSPACE="$PWD" yarn workspace @local-harness-bridge/node-examples express
```

In another terminal:

```sh
curl http://127.0.0.1:3000/run \
  -H 'Content-Type: application/json' \
  -d '{"prompt":"Explain the public API"}'
```

The server listens on localhost, accepts only a prompt, uses a fixed workspace and `read-only` permission, limits execution to two concurrent runs and eight queued requests, and cancels an active or queued run if the HTTP client disconnects. SIGINT and SIGTERM stop accepting connections and cancel all active and queued runs, allowing native cleanup to finish. The CLI example also cancels on either signal and waits for cleanup.

The standalone server reuses up to two native core processes and uses result-only execution, so final-response
requests do not transport or retain intermediate events. Shutdown closes the configured client and waits for
native process exit. When embedding `createExampleApp`, supply a configured `bridge` and own its shutdown.
The server is meant for your own machine. Do not expose it to other people; see [acceptable use](../../docs/REFERENCE.md#acceptable-use).

Successful runs return HTTP 200; agent failures return HTTP 502 with the `RunResult`. Empty/invalid prompts and malformed JSON return 400, full queues return 429, oversized request bodies return 413, and unsupported body encodings or charsets return 415. Unexpected application errors are logged on the server and return 500 without internal details. During shutdown the app rejects new runs with 503. When embedding `createExampleApp`, pass an `AbortSignal` as `signal` to cancel its runs during your own server shutdown.
