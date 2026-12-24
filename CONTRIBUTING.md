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
| `packages/node/` | `harness-bridge` Node.js SDK |
| `examples/node/` | Runnable examples that use the public SDK |
| `docs/` | Reference, production guide, and protocol |

[AGENTS.md](AGENTS.md) describes the architecture boundaries and code conventions. They apply to everyone,
not only to coding agents. [docs/EXTENDING.md](docs/EXTENDING.md) has checklists for adding options, events,
RPC methods, and providers.

## Checks

```bash
yarn verify                                              # everything except Docker
cargo test --manifest-path core/Cargo.toml --locked      # the core alone; no JavaScript tooling needed
```

Changes to permissions or container handling also need the Docker checks:

```bash
docker build -t hbridge-test-provider -f core/tests/docker-fixture/Dockerfile .
HBRIDGE_TEST_DOCKER_IMAGE=hbridge-test-provider yarn test:docker
```

Tests use recorded provider output. They need no credentials and consume no subscription quota.
Update the docs and [CHANGELOG.md](CHANGELOG.md) when behavior changes.

## Releasing

All packages share one version.

1. Set the version in `core/Cargo.toml`, `package.json`, `packages/node/package.json`, and `examples/node/package.json`.
   Run `cargo check --manifest-path core/Cargo.toml` to update `Cargo.lock`.
2. Add the release date to the version's section in `CHANGELOG.md`.
3. Run `node scripts/check-version.mjs v0.3.0` with the new version, then `yarn verify`.
4. Merge, then push the tag: `git tag v0.3.0 && git push origin v0.3.0`.
5. The Release workflow verifies the tag and attaches macOS and Linux binaries to a draft release. Review and publish it.
6. To publish the SDK to npm, run `npm publish` from `packages/node`. The package is built automatically.
