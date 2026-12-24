# Extending Harness Bridge

[Back to README](../README.md) · [Reference](REFERENCE.md) · [Process protocol](PROTOCOL.md)

Checklists for changes that span several files. The compiler does not catch a missed step: specs and events are JSON
inside the core, and unknown RunSpec fields are accepted silently. Skip a step only when it does not apply, and say so
in the pull request.

## Specify a large change first

For a change to the protocol, public API, permissions, billing, or run lifecycle, or a feature that spans the core and an
SDK, agree on one page before writing code:

- **Problem:** who needs this and what they cannot do today. One intent per change; if the description needs "and also",
  split it.
- **Contract changes:** list what is *added*, *modified*, and *removed* relative to `PROTOCOL.md` and `REFERENCE.md`:
  fields, events, errors, flags, and defaults, for both providers. Mark breaking changes, and give a migration for
  anything removed. State behavior a user can observe, not function names.
- **Scenarios:** named "when … then …" cases that would fail if the behavior broke, including invalid input, cancellation,
  timeout, and Docker failure.
- **Compatibility:** what an older SDK or core does when it meets the new behavior.
- **Decisions:** the alternatives considered and why they lost; known risks.
- **Out of scope:** what the change deliberately leaves out.

If implementation proves the specification wrong, update it and agree again before continuing. Before calling the change
done, match every scenario to a test and every contract change to its documentation, and list any gaps.

Keep the specification in the issue or pull request. After merging, the lasting one is `PROTOCOL.md`, `REFERENCE.md`, and
the tests; do not keep a second copy that can drift from them.

## Add a RunSpec field

1. `core/src/execution.rs`: validate it in `validate_spec`, including NUL bytes and size if it reaches a command line.
   Apply its default and resolve relative paths in `normalize_spec`.
2. `core/src/config.rs`: add it to `KEYS` in `profile`, or profiles reject it as unknown. Resolve relative paths against
   the config file's directory there too.
3. `core/src/providers.rs`: map it for **both** providers in `invocation` or `prompt`. If a provider cannot support it,
   fail with `invalid_spec` instead of ignoring it.
4. `core/src/sandbox.rs`: mount any host path it introduces in `plan_launch`, read-only unless writing is the purpose.
5. `core/src/main.rs`: add the `hbridge run` flag, copy it into the overrides, and add it to the `--spec` conflict list.
6. `packages/node/src/types.ts`: add it to `RunSpec` with its default and units. The SDK forwards it unchanged; do not
   repeat the core's validation.
7. Test rejection, defaults, and the exact provider arguments. Document it in `PROTOCOL.md` (RunSpec table),
   `REFERENCE.md` (CLI table), and `CHANGELOG.md`.

## Add an event type or error kind

1. Emit it from `Parser` in `core/src/providers.rs`, or from `execution.rs` for errors the bridge raises itself.
   Provider-derived events keep the original record in `raw`.
2. `packages/node/src/types.ts`: extend `AgentEvent` or `ERROR_KINDS`. An unlisted error kind is reported as `agent`.
3. `packages/node/src/run-session.ts`: add new event types to `isEvent`. The SDK cancels a run that emits an unlisted
   type, so an SDK released earlier cannot consume it: treat a new event type as a protocol compatibility decision.
4. For an error kind, choose its exit code in `exit_code` (`core/src/main.rs`).
5. Update the event lists in `PROTOCOL.md` and `REFERENCE.md`.

## Add an RPC control method

1. Implement it in `core/src/management.rs`, then add it to `dispatch` **and** to the `protocol.info` method list.
2. Add a typed wrapper in `packages/node/src/controls.ts` and export its types from `index.ts`.
3. Cover it through the real binary in `core/tests/`, and add it to the control method table in `PROTOCOL.md`.

## Update a provider CLI version

1. Change the version in `core/docker/Dockerfile`.
2. Capture new recordings and sanitize them as described in
   [the fixture notes](../core/tests/fixtures/providers/README.md). Capturing consumes subscription quota.
3. Run the parser tests against old and new recordings. Keep an old recording when its shape may still occur.
4. Update the versions named in `README.md` and `REFERENCE.md`.

## Add a provider

Search the core for `"claude"` and `"codex"` first. Several branches are written as "codex, otherwise claude", so a third
provider would silently take the wrong path. Turn the branches you touch into an exhaustive match on an enum.

1. `providers.rs`: arguments, prompt, stream parsing, login status, and failure classification.
2. `execution.rs`: accepted names, credential forwarding, and login verification. Add its API-key and endpoint variables to
   `API_KEY_VARS` here and in `packages/node/src/env.ts`; a missing one can bill an API key instead of a subscription.
3. `management.rs` (`doctor`), `main.rs` (`docker login`), and `core/docker/Dockerfile`.
4. Prove that `read-only` cannot write, both in the provider arguments and through the Docker mount test.
5. `packages/node/src/types.ts`: extend `HARNESSES`.
6. Add recordings under `core/tests/fixtures/providers/<name>/` and a mode in `core/tests/fixtures/fake-provider.py`.
7. Update every document that lists the supported providers.
