# Agent instructions

These rules apply throughout this repository. Keep changes focused, readable, and easy to verify.
Read the relevant implementation and tests before editing; use existing behavior as evidence, not as a reason
to repeat an awkward design.

## Architecture

Local Harness Bridge gives applications on one person's machine access to coding agents through that person's own
subscription. It is not a server product: do not add features or documentation for serving several users.

Above all, no feature, example, or idea may break the policies of the LLM providers, because users could lose their
accounts. Check the providers' current rules before proposing or building anything that touches subscriptions, logins, or
limits; "Acceptable use" in `docs/REFERENCE.md` links to them.

The project is a native core with separate language integrations. Preserve these boundaries:

| Location | Owns |
| --- | --- |
| `core/` | Rust execution, provider adapters/parsers, authentication policy, validation, Docker, cleanup, configuration, worktrees, CLI, and RPC |
| `packages/node/` | Node.js transport, JavaScript cancellation, event replay, scheduling, and public SDK types/API |
| `examples/node/` | Applications demonstrating the published Node.js SDK |
| `docs/PROTOCOL.md` | The versioned, language-neutral JSONL contract |
| `docs/protocol/v1.schema.json` | The same contract for machines; protocol changes start here, see "Changing the protocol" in `CONTRIBUTING.md` |

- The core must build with Cargo and run without Node.js or other language SDKs installed.
- SDKs call the core through the documented protocol. Do not import core implementation files, parse provider
  output in SDKs, or duplicate core validation, billing, permission, or Docker policy in each integration.
  SDKs may validate language-specific values and serialization before transmission.
- Put future language integrations in separate packages with their own dependencies and examples.
  Examples must import the public library, not its source files or private modules.
- Keep everything specific to one provider in its module under `core/src/providers/`. Code elsewhere works with the
  `Provider` description and never branches on a provider's name. See "Adding a provider" in `CONTRIBUTING.md`.
- Keep transport envelopes, domain behavior, and provider-specific records separate. Update protocol
  documentation and affected SDK contracts together. Preserve protocol version 1 and public API compatibility
  unless the requested work explicitly includes a breaking change.

## Working method

- Write everything in the repository in English: code, comments, documentation, test names, log and error messages,
  commits, and pull requests, whatever language the conversation uses. Non-English text belongs only in test data that
  exercises Unicode.
- Before editing, resolve ambiguity from the code and documentation. If the remaining readings would produce different
  public behavior (protocol, RunSpec, SDK types, CLI, defaults), ask. Otherwise state the assumption and continue.
- Agree on a short specification before implementing a change to the protocol, public API, permissions, billing, or run
  lifecycle, or a feature that spans the core and an SDK. Use the outline in "Specifying a large change" in
  `CONTRIBUTING.md`. Bug fixes and local changes do not need one.
- Every changed line must serve the request. Remove what your change made unused; report unrelated defects and dead
  code instead of fixing them in the same change.
- Build only what was requested: no speculative options, configuration, or extension points. If a simpler approach
  meets the goal, say so before implementing the larger one.
- For a defect, reproduce it and find the cause before changing code. The regression test must fail without the fix.
  Do not hide a race with a sleep, a retry, or a longer timeout. After three failed fixes, stop and question the design.
- Before changing the protocol, adding a provider, or updating a provider CLI version, follow the matching section of
  `CONTRIBUTING.md`.

## Clean code

- Write declarative code at application and orchestration boundaries. Entry points, routes, and public
  operations should read as a short description of the intended workflow: configuration and calls to
  named domain operations. Put implementation mechanics behind those operations.
- Keep each function at one level of abstraction. Do not mix a business scenario with JSON decoding,
  subprocess wiring, event draining, timer management, signal listeners, or resource cleanup. Encapsulate
  those details in focused functions or modules with intention-revealing interfaces.
- Abstractions must own the behavior they hide. A run/session/server abstraction should manage its own
  listeners, cancellation, completion, and cleanup; callers should not have to reconstruct its lifecycle.
  Keep failure, cancellation, and resource ownership explicit in its contract.
- Prefer declarative configuration and existing higher-level APIs over manually coordinating lower-level
  primitives. When the needed operation is missing, introduce the smallest abstraction in the layer that
  owns it. Keep execution policy in the core and transport/scheduling in the SDK.
- Treat examples as demonstrations of how an application uses the library. Keep the main scenario easy
  to read; move necessary application plumbing into clearly named local modules. If the plumbing belongs
  to the library, encapsulate it there instead of teaching every consumer to repeat it.
- Give each function and module a clear responsibility. Separate decoding, validation, policy, and side effects
  so each can be understood without tracing an entire run. Split growing files along real responsibilities;
  do not keep appending unrelated behavior to a large module.
- Prefer direct control flow, early returns, and descriptive names. Avoid deeply nested branches, compressed
  expressions, positional tuples with unclear meanings, and boolean parameters that obscure a call's purpose.
- Model related state explicitly. Use enums for mutually exclusive states and small structures for related
  arguments. Do not add more independent flags or long parameter lists to represent a lifecycle.
- Extract helpers when they name a meaningful operation, hide implementation details, or remove shared
  behavior. A single-use abstraction is appropriate when it isolates a real responsibility and simplifies
  its caller. Avoid generic `utils` collections, speculative frameworks, trivial forwarding wrappers,
  and unrelated refactoring.
- Keep one authoritative implementation of each policy. Share domain rules, not coincidentally similar syntax.
- Name constants for limits and defaults; document their units and why they exist. Do not change a limit,
  timeout, permission, or billing default as an incidental cleanup.
- Comments explain invariants, ownership, tradeoffs, and surprising provider behavior. Remove comments that
  merely restate code. Document public APIs and meaningful failure/cancellation semantics.
- Existing large functions, unchecked assumptions, and lint exceptions are not templates for new code.
  Improve the code you touch when it supports the requested change; keep the improvement local and reviewable.
- Add dependencies only for a concrete need that existing libraries cannot reasonably meet. Keep dependencies
  in the package that uses them, and update the appropriate lockfile.

## Rust core

- Respect Rust 2024 and the minimum Rust version declared in `core/Cargo.toml`. Do not introduce newer APIs
  without intentionally updating that requirement and its validation.
- Prefer typed domain structures and enums for internal state. Use `serde_json::Value` at JSON boundaries,
  for raw provider records, schemas, and genuinely arbitrary payloads; avoid spreading string-keyed JSON
  access through new business logic. Validate once at the boundary and pass validated values onward.
- Return contextual errors with `Result` and propagate failures with `?`. Invalid input, filesystem failures,
  provider drift, and subprocess failures must not panic. Use `unwrap`/`expect` only for a documented invariant,
  a known static literal, or test setup; never to bypass validation.
- Keep `unsafe` minimal and encapsulated. Add a `SAFETY` comment explaining the assumptions of each unsafe
  operation, especially POSIX process signaling. Preserve the supported macOS/Linux behavior.
- Make resource ownership explicit. Prefer scoped guards/RAII for processes, temporary files, and cleanup.
  Own and settle spawned tasks; bound waits and output storage. Do not silently detach work that can outlive
  its run, hold a lock across an await, or block Tokio workers with potentially slow host operations.
- Use narrow lint allowances only when a concrete design requires them, with an explanation. Do not weaken
  Clippy, compiler checks, or formatting to make a change pass.

## Node.js SDK and examples

- Keep strict TypeScript and the existing ESM conventions: `.ts` relative imports in source, `import type`
  for type-only imports, and explicit package-root exports. Support Node.js 22.18+ as declared by the package.
- Distinguish the core executable (`ClientOptions.bin` / `HBRIDGE_BIN`) from a local provider executable
  (`RunSpec.bin`). Keep stdin open until completion so cancellation and cleanup can finish.
- Use `unknown` for external data and narrow it with validation. Avoid `any`, unjustified casts,
  non-null assertions, and unchecked JSON casts that turn transport input into trusted domain data.
- Preserve submission snapshots, live `AbortSignal` cancellation, single-consumer event iteration, bounded
  replay, and result-only execution without progress retention. Failures must settle the public promise.
  Agent failures resolve to failed `RunResult` values; control failures reject with the documented error types.
- Await asynchronous work or deliberately own its completion and errors. Clear timers, detach listeners,
  and close transports when their operation ends. Do not swallow errors with empty catches; explain any
  intentionally ignored failure and preserve diagnostics where useful.
- Keep examples small and runnable. Server examples choose their own workspace, provider, permissions,
  and execution limits; accept only the intended user input. Bound requests/queues and cancel disconnected
  clients. Never forward an HTTP body into arbitrary RunSpec fields or RPC methods.

## Execution and protocol invariants

Changes to execution must preserve these properties and test any affected one:

- Docker is the default; host execution is explicit. Docker failure never causes a host fallback.
- Read-only permissions, subscription checks, environment sanitization, and protected Git mounts remain
  enforced by the core. API billing requires explicit opt-in.
- RPC stdout contains only UTF-8 JSONL protocol data; diagnostics go to stderr. Validate envelopes and enforce
  record/byte limits before input can grow without bound. Retain original provider records where contracted.
- Intermediate provider errors can be recovered retries. Only the final result determines success.
  Emit one final `done` after required cleanup while the output channel is usable. Keep execution errors and
  cleanup issues distinct; cleanup failure makes the result unsuccessful.
- Cancellation, timeouts, EOF, broken pipes, and unread output cannot leave a run waiting indefinitely.
  Preserve subprocess/descendant termination and container cleanup. Settle Docker creation before attempting
  removal so a delayed daemon allocation cannot escape cleanup.
- Worktree operations must retain ownership checks and protections against deleting unmanaged checkouts,
  following symlinks, discarding dirty work, or removing unmerged commits without explicit force.

## Tests and checks

Use the pinned Yarn version and Cargo. Commit `yarn.lock` and `core/Cargo.lock` when dependencies change;
do not introduce another JavaScript lockfile. Run commands from the repository root unless stated otherwise.

| Change | Validation |
| --- | --- |
| Rust core | `cargo fmt --manifest-path core/Cargo.toml --check`; `cargo clippy --manifest-path core/Cargo.toml --locked --all-targets -- -D warnings`; `cargo test --manifest-path core/Cargo.toml --locked` |
| JavaScript / TypeScript style | `yarn exec biome lint .`; `yarn exec biome format .` |
| Node.js SDK | `yarn typecheck`; `yarn build:node`; `yarn workspace local-harness-bridge test` |
| RPC or SDK integration | Build the core and SDK with `yarn build`, then `yarn test:node` and `yarn test:package` |
| Runtime or public API change across packages | `yarn verify` |
| Docker permissions or container lifecycle | Relevant native tests plus the Docker checks below |
| Documentation only | Check accuracy, relative links, and `git diff --check`; runtime tests are unnecessary |

```sh
docker build -t hbridge-test-provider --build-arg AGENT_UID="$(id -u)" -f core/tests/docker-fixture/Dockerfile .
HBRIDGE_TEST_DOCKER_IMAGE=hbridge-test-provider yarn test:docker
```

- Add focused regression tests for changed observable behavior, especially error paths and lifecycle races.
  Prefer meaningful assertions over tests that mirror implementation details. Do not add tests for mechanical
  formatting or harmless documentation edits.
- Use deterministic fake providers and sanitized recordings. Ordinary tests must not require real provider
  credentials or consume subscription quota. Keep new recordings free of credentials and personal data;
  follow `core/tests/fixtures/providers/README.md`.
- Integration tests must exercise the real boundary: a built native binary, the public SDK import, or an
  actual HTTP request as appropriate. Keep test timeouts bounded and clean up fixtures even after failure.
- Process inspection, localhost listeners, and Docker may be restricted by the environment. Report checks
  that could not run and the actual reason; do not label them as passing or weaken tests to hide the failure.
- Once relevant checks pass, repeat them only after another change or to resolve an outstanding concern.

## Finishing a change

- Update the relevant README/reference/protocol/example when user-visible behavior or setup changes.
  Keep agent instructions here rather than duplicating them in multiple documents.
- Preserve unrelated user changes. Exclude build outputs, caches, local toolchains, machine-specific paths,
  credentials, and generated logs from commits.
- Review the final diff. Report what changed, what was checked, and any remaining compatibility or validation
  limitation. Do not claim untested behavior or an unmeasured performance improvement.
- Review entry points and orchestration code for exposed implementation mechanics. A reader should be able
  to understand the scenario from operation names and configuration without tracing lifecycle plumbing.

<!-- CODEGRAPH_START -->
## CodeGraph

In repositories indexed by CodeGraph (a `.codegraph/` directory exists at the repo root), reach for it BEFORE grep/find or reading files when you need to understand or locate code:

- **MCP tool** (when available): `codegraph_explore` answers most code questions in one call — the relevant symbols' verbatim source plus the call paths between them, including dynamic-dispatch hops grep can't follow. Name a file or symbol in the query to read its current line-numbered source. If it's listed but deferred, load it by name via tool search.
- **Shell** (always works): `codegraph explore "<symbol names or question>"` prints the same output.

If there is no `.codegraph/` directory, skip CodeGraph entirely — indexing is the user's decision.
<!-- CODEGRAPH_END -->
