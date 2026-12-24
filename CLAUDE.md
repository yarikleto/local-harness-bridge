# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

@AGENTS.md

AGENTS.md (imported above) is the authoritative source for boundaries, conventions, invariants, and which checks to run
for which change. Add shared rules there, not here. This file only covers running things and facts that are hard to
discover from the code.

## Commands

```bash
yarn install --immutable && yarn build   # setup: debug core + SDK
yarn dev run -a claude -C "$PWD" "..."   # run hbridge from source; needs Docker and a login, consumes quota
yarn format                              # biome + cargo fmt, writing changes
yarn verify                              # lint, format check, typecheck, build, all tests, packaging (no Docker tests)
```

Single tests:

```bash
# Rust: an integration test file (native, management, backpressure) or an in-module unit test, filtered by name
cargo test --manifest-path core/Cargo.toml --locked --test native rpc_cancellation
cargo test --manifest-path core/Cargo.toml --locked --lib providers::tests::captured_replies

# Node: unit tests run the TypeScript directly, without a build
cd packages/node && node --test --test-name-pattern='abort' test/client.test.ts
```

`packages/node/test/core.integration.ts` and the `examples/node` tests import `harness-bridge` from its built `dist/`,
so run `yarn build` first or they test stale code. The integration test also runs the native binary:
`core/target/debug/hbridge` unless `HBRIDGE_BIN` is set.

## Things that are easy to miss

- `hbridge run` and the `run` RPC method both end in `execution::execute`. It owns cleanup and emits the single `done`.
  Anything that needs cleanup is passed into `execute_inner` as an out-parameter so an early return cannot leak it.
- Docker runs are `docker create` followed by `docker start`, so creation always settles before cleanup removes the name.
- The SDK has two different pools. `createPool()` limits concurrent *agent runs*; `ClientOptions.corePool` reuses
  *`hbridge rpc` processes*. A process is retired after 128 operations because the core reserves run ids per connection.
- The project was renamed, but `llmb` / `llm-bridge` names are still live: the `llmb-agent` image, `llmb-*` containers,
  labels and home volumes, `LLMB_CONFIG`, `LLMB_<HARNESS>_BIN`, `~/.config/llm-bridge`, and worktree paths and branches.
  They identify existing user state (logins, config, worktrees), so do not rename them as cleanup.
- Rust tests fake providers with `core/tests/fixtures/fake-provider.py` (behavior selected by `FAKE_MODE`); parser tests
  replay recordings from `core/tests/fixtures/providers/`. Node unit and example tests use a fake core instead,
  `packages/node/test/fixtures/fake-core.mjs` (`FAKE_CORE_MODE`).
- All packages share one version across four manifests and `Cargo.lock`; `node scripts/check-version.mjs` checks it.
