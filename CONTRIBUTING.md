# Contributing

Bug reports and focused pull requests are welcome. Open an issue before starting a large change.

## Setup

You need a [Rust toolchain](https://rustup.rs), Node.js 22.18+, and Yarn through [Corepack](https://yarnpkg.com/corepack).

```bash
yarn install --immutable
yarn build
```

| Directory | Contents |
| --- | --- |
| `core/` | Rust library and the `hbridge` executable |
| `packages/node/` | `local-harness-bridge` Node.js SDK |
| `examples/node/` | Runnable examples that use the public SDK |
| `docs/` | Local application guide, reference, and protocol |

[AGENTS.md](AGENTS.md) describes the architecture boundaries and code conventions. They apply to everyone,
not only to coding agents.

## Checks

```bash
yarn verify                                              # everything except Docker
cargo test --manifest-path core/Cargo.toml --locked      # the core alone; no JavaScript tooling needed
```

Changes to permissions or container handling also need the Docker checks:

```bash
docker build -t hbridge-test-provider --build-arg AGENT_UID="$(id -u)" -f core/tests/docker-fixture/Dockerfile .
HBRIDGE_TEST_DOCKER_IMAGE=hbridge-test-provider yarn test:docker
```

Tests use recorded provider output. They need no credentials and consume no subscription quota.
Update the docs and [CHANGELOG.md](CHANGELOG.md) when behavior changes.

## Specifying a large change

For a change to the protocol, public API, permissions, billing, or run lifecycle, or a feature that spans the core and an
SDK, agree on one page in the issue or pull request before writing code:

- **Problem:** who needs this and what they cannot do today. Split a change that solves several problems.
- **Contract changes:** what is added, modified, and removed in `docs/PROTOCOL.md` and `docs/REFERENCE.md`, for every
  provider. Mark breaking changes and describe the migration. State behavior that a user can observe.
- **Scenarios:** "when … then …" cases, including invalid input, cancellation, timeout, and Docker failure.
- **Compatibility:** what an older SDK or core does when it meets the new behavior.
- **Decisions:** the alternatives, why they lost, and known risks.
- **Out of scope:** what the change deliberately leaves out.

If the implementation proves the page wrong, update it and agree again. At the end, match every scenario to a test and
every contract change to its documentation. After merging, only the documentation and the tests remain authoritative.

## Changing the protocol

[`docs/protocol/v1.schema.json`](docs/protocol/v1.schema.json) is the contract between the core and every client. The
core still validates requests with its own code, and the SDK has its own types; tests compare both with the schema.

Version 1 stays compatible:

- **Compatible:** new optional members of requests, responses, events, and results; new methods; and new accepted values
  of request options, such as another `harness`. A client sees such a value in events and results only after it
  requested it.
- **Not compatible:** removing or renaming anything, changing a default or a meaning, and rejecting input that was
  accepted before.

1. Edit the schema first. Describe a new member briefly, with its unit, and put its limits and default into keywords.
   Keep it out of `required`, unless its whole object is new. Add a new value to the `enum` of its option.
2. Change the core. RunSpec and Docker options are decoded in `core/src/run_spec/decode.rs`. A new RunSpec field also
   belongs in `Profile` in the schema.
3. Change the public types in `packages/node/src/types.ts` or `controls.ts`, with their own documentation.
4. Run `yarn generate:protocol` to update the tables in `docs/PROTOCOL.md` and the types in
   `packages/node/test/generated/`. Do not edit those by hand. A new object needs a `<!-- schema:Name -->` and
   `<!-- /schema -->` pair in the document.

| Check | Fails when |
| --- | --- |
| `cargo test --manifest-path core/Cargo.toml --locked` | the core and the schema disagree about names, limits, defaults, or a request, or a test receives output that the schema does not describe |
| `yarn typecheck` | an SDK type differs from the schema; the error names the type |
| `yarn workspace local-harness-bridge test` | generated files are out of date |

`core/tests/protocol.rs` lists the rules that JSON Schema cannot express, and `packages/node/test/protocol-types.ts` the
places where the SDK deliberately differs. Extend those lists only for such cases. `yarn verify` includes every check
except the Docker tests, which also validate results.

## Adding a provider

Everything that is specific to one coding agent is in one module, `core/src/providers/<name>.rs`, as a `Provider`:
its executable, variables, login, options, command line, and records. Rules for every agent stay outside, such as
when a subscription is required or what a failure means. `core/src/providers/unlisted.rs` is a complete small
example, which tests run although no request can name it.

1. **Core.** Add the name to `Harness` in [the protocol schema](#changing-the-protocol) and in `core/src/run_spec.rs`. The
   compiler then asks for an entry in the registry in `core/src/providers.rs`, and that entry for every part of the
   description. Some descriptions in the schema, such as those of `images`, `extraArgs`, and `bin`, name every provider.
2. **Recordings.** Record the real CLI and sanitize the output as
   [the fixture notes](core/tests/fixtures/providers/README.md) explain: a reply, a tool call, a resumed session,
   structured output, and every error that the module recognizes. Test them in the module, like the other providers.
3. **Images.** Install a pinned version in `core/docker/Dockerfile`, and set the state variable and create the
   directory there; a unit test compares both with the module. Link the fake provider to the new executable in
   `core/tests/docker-fixture/Dockerfile`, and teach `core/tests/fixtures/fake-provider.py` its status command and records.
4. **Integration tests.** Extend the loops over `["claude", "codex"]`. Every container removes the keys and sets the
   state variables of all providers, so update the shortened arguments in `core/tests/run_specs.rs`, add requests to
   `core/tests/fixtures/run-specs.jsonl`, record with `HBRIDGE_RECORD=1`, and review the difference.
5. **SDK and docs.** Add the name to `HARNESSES` in `packages/node/src/types.ts` and the variables to
   `packages/node/src/env.ts`. Run `yarn generate:protocol`, which updates `docs/PROTOCOL.md` and
   `packages/node/test/generated/protocol.ts` from the schema. Update `README.md`, `docs/REFERENCE.md`, and
   `CHANGELOG.md`.

Then run all checks above, including those for Docker, and try `hbridge doctor` with the real CLI.

## Updating a provider CLI

1. Change the version in `core/docker/Dockerfile`, and rebuild the image with `hbridge docker build`.
2. Record the new CLI and sanitize the output as [the fixture notes](core/tests/fixtures/providers/README.md) explain.
   Recording uses subscription quota.
3. Run the parser tests with the old and the new recordings. Keep an old recording if its records may still occur.
4. Update the versions in `README.md` and `docs/REFERENCE.md`, and run `hbridge doctor` with the real CLI.

## Releasing

All packages share one version.

1. Set the version in `core/Cargo.toml`, `package.json`, `packages/node/package.json`, and `examples/node/package.json`.
   Run `cargo check --manifest-path core/Cargo.toml` to update `Cargo.lock`.
2. Add the release date to the version's section in `CHANGELOG.md`.
3. Run `node scripts/check-version.mjs v0.3.0` with the new version, then `yarn verify`.
4. Merge, then push the tag: `git tag v0.3.0 && git push origin v0.3.0`.
5. The Release workflow verifies the tag and attaches macOS and Linux binaries to a draft release. Review and publish it.
6. To publish the SDK to npm, run `npm publish` from `packages/node`. The package is built automatically.
7. Until the first release, `README.md`, `docs/LOCAL_APPS.md`, and `packages/node/README.md` say that nothing is
   published. Replace their build steps with the release binaries and `npm install local-harness-bridge`.
