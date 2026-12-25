# Local Harness Bridge core

Rust implementation of the provider runner, Docker sandbox, subscription policy, event parsers,
configuration, worktrees, CLI, and version 1 JSONL process protocol.

```bash
cargo build --release --locked
cargo test --locked
cargo install --path . --locked
```

The resulting `target/release/hbridge` requires no Node.js installation. Provider CLI installations are
required for explicit host runs; Docker runs use `hbridge docker build` and the embedded Docker recipe.
macOS/Linux are currently supported. SDK authors should read the
[process protocol](https://github.com/yarikleto/local-harness-bridge/blob/main/docs/PROTOCOL.md);
`hbridge protocol schema` prints its JSON Schema.
