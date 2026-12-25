# Changelog

Notable changes to Local Harness Bridge. All packages share one version. Before 1.0, minor versions may contain breaking changes.

## [0.3.0] - Unreleased

The first tagged release.

### Added

- `hbridge`, a native Rust core that runs Claude Code and Codex with normalized events and results.
- Docker isolation by default, with read-only, edit, and full permission levels.
- Subscription checks before each run; API-key billing requires explicit opt-in.
- A version 1 JSONL protocol (`hbridge rpc`) for use from any language.
- The `local-harness-bridge` Node.js SDK with streaming, cancellation, pools, and reusable native workers.
- Image attachments through `RunSpec.images`.
- Structured output, session resume, configuration profiles, and managed Git worktrees.
- Descriptions for every `hbridge run` option in `--help`.
- `sandbox.allowCommits` / `--allow-commits` lets a Docker agent commit to a private Git directory. After the run, hbridge
  checks the new commits, fast-forwards the checked-out branch, creates new branches, and keeps everything else below
  `refs/hbridge/`, including stash entries and, in the log of `refs/hbridge/dropped`, commits that the agent dropped.
  Commits that change hooks or settings used by any checkout of the repository, or files outside the workspace, never
  reach a branch. The result lists the refs in `commits`, and `hbridge import-commits` repeats an interrupted import.
- `--attach` for images, `images` in profiles, and `--env KEY` to copy a variable from the shell.
- `sandbox.blockedNetworks` / `--block-network` to block more addresses for Docker agents.
- An opt-in audit log of finished runs (`HBRIDGE_AUDIT_LOG`), a `label` / `--label` that names the application in it, and
  `hbridge stats` to summarize it.
- `newRepositories` in the result lists directories that gained a `.git` entry during a Docker run. `complete: false`
  means that there may be more, and that existing repositories may have been unprotected.
- A JSON Schema of the protocol in `docs/protocol/v1.schema.json`, which `hbridge protocol schema` prints.
- Runs that exceed their memory limit say so, and login errors name the home and the exact command to sign in.
- `hbridge doctor` names the home that it checked.
- `hbridge run` warns when an agent that may edit files has no workspace, because its work would be lost.

### Changed

After an update from an earlier version:

- Use the new names. The Node.js package is `local-harness-bridge`. `LLMB_CONFIG`, `LLMB_CLAUDE_BIN`, and `LLMB_CODEX_BIN`
  are now `HBRIDGE_CONFIG`, `HBRIDGE_CLAUDE_BIN`, and `HBRIDGE_CODEX_BIN`, the agent image is `hbridge-agent`, Docker
  homes are volumes named `hbridge-home-<name>`, and new worktree branches start with `hbridge/`. The old names are not read.
- Move `~/.config/llm-bridge` and `~/.local/share/llm-bridge` to `hbridge` in the same directories. Afterwards run
  `git worktree repair <path>` in the repository for each managed worktree.
- Rebuild the agent image with `hbridge docker build`. The old one lacks a tool for the network restrictions, so runs
  fail.
- Sign in once per project, or once with `--home default` and pass it to share that login between projects. Each
  project now has its own Docker home, and `docker login` and `doctor` use the one of the current directory. Set
  `sandbox.home` for temporary workspaces. On Linux, an existing home first has to be [given to your
  user](docs/REFERENCE.md#privileges-and-ownership).
- Set `timeoutMs`, `sandbox.memory`, or `sandbox.cpus` for larger tasks: runs stop after 60 minutes, and containers are
  limited to 4 GB of memory and 2 CPUs. `0` removes a limit. `sandbox.memory` now includes swap.
- Use `allowCommits` for agents that commit. `.git` is read-only for Docker agents, so they cannot stage or commit
  otherwise.
- Update dependencies that are Git clones, such as `deps` of Mix, on your machine. Docker agents can edit files in
  existing clones below a workspace, but cannot pull, delete, or rename the clones. A run that would need more than 1000
  mounts to protect them, for about 500 repositories, is refused.
- Set `sandbox.network` for agents that need your machine or a private network. Docker agents can no longer reach the
  host, its public addresses, private networks, or cloud metadata.
- Pass MCP servers to Docker agents through `extraArgs`. Docker runs ignore provider settings, hooks, and MCP servers
  stored in the home, and start with an empty `HOME`.

Other changes:

- The project is now called Local Harness Bridge and is documented for local applications of one person. The guide for
  production services is gone, and [acceptable use](docs/REFERENCE.md#acceptable-use) explains the providers' rules for
  subscriptions.
- Containers run without capabilities or privilege escalation and with a process limit.
- Docker runs start faster, because the login check no longer needs a container of its own.
- Host runs drop inherited variables that look like credentials. Pass those that the agent needs with `env`.
- Claude no longer loads a repository's own settings when API billing is allowed.
- Unknown RunSpec fields are errors, and `hbridge run` reports invalid options as a final result.
- Host runs work without `ps` and use less CPU time.
- Node.js SDK: `doctor()` and `doctorDocker()` check the home of `process.cwd()` and accept another `cwd`.
- Node.js SDK types: `WorktreeInfo.head` is optional, because a bare repository has no checked-out commit, and
  `CleanupIssue.resource` can also be `audit` or `commits`.

### Security

- A Docker agent with `edit` or `full` could replace `.git` and so make your next Git command run its code.
  `hbridge worktree rm` ran such commands itself. An agent can still create a repository of its own, which
  `newRepositories` reports.
- Repositories that already exist below a writable directory, including `sandbox.mounts`, are protected in the same way.
- When hbridge reads a repository, Git no longer fetches missing objects, which could run a command from the
  repository's configuration on the host.
- Git configuration files and hooks that are linked into a writable workspace are read-only for Docker agents, or the
  run is refused if they cannot be protected.

### Fixed

- Agents stop when hbridge is killed instead of running on without a deadline.
- On Linux, `hbridge docker build` matches the agent's user ID to yours, so that agents can edit your files. Unreadable or
  unwritable workspaces fail with a clear error.
- A run's `env` no longer changes how the host's Docker client behaves.
- Docker runs work in repositories with `include` or `includeIf` in their configuration, a `~` in `core.hooksPath`,
  symlinked hooks, or a submodule whose Git directory is missing, and Git discovery no longer depends on the system
  language.
- Git workspaces reached through a symlink, such as `/tmp` on macOS, work in Docker, and so does Git in a workspace below
  the top of a checkout or linked worktree.
- Notices on the command line escape only control characters, so that you can copy paths and commands from them.
- JSON Schemas work for Codex in Docker when hbridge runs with a strict `umask`.
- A container that Docker is already removing no longer counts as a cleanup failure.
- Closing the terminal cancels and cleans up runs instead of leaving a host agent running. Runs started with `nohup` go on.
- A container that ends before its agent starts, for example because its entrypoint fails, is reported with its own exit
  code and output.
- A successful run stays successful when Docker cannot remove its finished container.
- `hbridge doctor` accepts a Claude setup token in `CLAUDE_CODE_OAUTH_TOKEN`, like runs, and errors about a missing agent
  image say how to get it.
- Cleaning up after a host run can no longer stop an unrelated process that received the provider's old process ID.
- Awaiting only `run().result` in the Node.js SDK no longer fails after 8 MiB of unread events.
- JSON Schemas reach the model with their keys in the original order.
- Malformed Docker cleanup diagnostics no longer produce untrusted partial results in the Node.js SDK.
