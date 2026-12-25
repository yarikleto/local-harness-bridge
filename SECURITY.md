# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through
[GitHub security advisories](https://github.com/yarikleto/local-harness-bridge/security/advisories/new).
Do not open a public issue. Include the version (`hbridge --version`), the steps to reproduce, and the impact.

Security fixes are made for the latest version only.

## Security model

hbridge is designed for one person on their own machine. It does not separate several users from each other.

- Docker is the default boundary. Mounts enforce the requested workspace access, and a Docker failure never falls back
  to the host.
- With `--local` or `sandbox: false` there is no independent filesystem boundary, only the provider's own controls.
- By default an agent in Docker reaches the public internet but not the host, private networks, or cloud metadata.
  A read-only agent can still send what it reads over the network. hbridge blocks the addresses on the interfaces of
  the machine it runs on; your router's public address, another address mapped by NAT, or a remote Docker host must be
  listed in `sandbox.blockedNetworks`. An explicit `sandbox.network` removes these restrictions.
- Runs stop after 60 minutes, and containers are limited to 4 GB of memory, 2 CPUs, and 4096 processes, unless the caller
  changes this. Disk space is not limited, and host runs have only the time limit.
- The `.git` of a workspace is read-only for an agent in Docker, and so are those of all repositories that exist below a
  writable directory when the run starts, with the hooks and settings that Git reads elsewhere in it. The search for them
  has limits. When it reaches one, the run continues, and the result says with `complete: false` in `newRepositories`
  that repositories may have been unprotected. Bare repositories are protected only if a checkout leads to them.
- With `allowCommits` the agent commits to a private Git directory, and hbridge imports the new commits after checking
  their objects. An import only fast-forwards the checked-out branch, creates new branches, and keeps other commits
  below `refs/hbridge/`. It never changes configuration, hooks, or other refs. Commits that add submodules, or that
  change hooks or settings of any checkout of the repository, do not reach a branch. The content and messages of
  imported commits are as unreviewed as edited files.
- Files an agent edits are untrusted until you review them. Build scripts, package scripts, and editor tasks run on the
  host when you run them, and so does the configuration of a Git repository that an agent created in a new directory.
  hbridge lists such repositories after a run (`newRepositories`) but does not change them. An incomplete list says so,
  and bare repositories are not recognized.
- Provider logins and sessions are stored in Docker volumes called homes. Anything that runs in the same home can read and
  replace them. Settings, hooks, and MCP servers found there are not loaded, but Codex still reads an `AGENTS.md`.
  By default each project has its own home, and files that an agent writes in its workspace cannot select another
  project's. All branches and worktrees of a repository share one. Runs without a `cwd`, and runs that name the same
  `home`, share theirs, so use a separate `home` for each trust level.
- `--local` drops variables that look like credentials, but the agent can still read credential files on the machine.
- The optional audit log contains labels, host directories, models, permissions, images, homes, network names,
  session IDs, token usage, and outcomes. It never contains prompts, answers, error messages, environment values, schemas,
  provider or Docker arguments, or stderr. It is created with mode 0600. Agents in Docker cannot reach it unless
  it lies in a mounted directory, but a `--local` agent runs as the same user and can change it.
- Access to the Docker daemon is equivalent to root on its host. Every program that can start hbridge has it, so do not
  expose hbridge or your app's endpoints to a network.
- `extraArgs`, `dockerArgs`, `env`, `mounts`, `blockedNetworks`, and the management methods are trusted input. Never fill
  them from user requests.

The [reference](docs/REFERENCE.md#permission-levels) describes permissions and Docker isolation in detail.
