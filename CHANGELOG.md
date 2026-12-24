# Changelog

Notable changes to Harness Bridge. All packages share one version. Before 1.0, minor versions may contain breaking changes.

## [0.3.0] - Unreleased

The first tagged release.

### Added

- `hbridge`, a native Rust core that runs Claude Code and Codex with normalized events and results.
- Docker isolation by default, with read-only, edit, and full permission levels.
- Subscription checks before each run; API-key billing requires explicit opt-in.
- A version 1 JSONL protocol (`hbridge rpc`) for use from any language.
- The `harness-bridge` Node.js SDK with streaming, cancellation, pools, and reusable native workers.
- Image attachments through `RunSpec.images`, configuration profiles, and `hbridge run --attach-image`.
- Structured output, session resume, configuration profiles, and managed Git worktrees.
- Descriptions for every `hbridge run` option in `--help`.

### Fixed

- JSON Schemas reach the model with their keys in the original order.
- Malformed Docker cleanup diagnostics no longer produce untrusted partial results in the Node.js SDK.
