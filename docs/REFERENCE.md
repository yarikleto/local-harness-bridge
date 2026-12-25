# Local Harness Bridge reference

[Back to README](../README.md) · [Connect a local application](LOCAL_APPS.md) · [Process protocol](PROTOCOL.md) · [Node.js SDK](../packages/node/README.md)

## Requirements

The native `hbridge` core supports macOS and Linux and does not require Node.js or Rust at runtime.
Building it requires Rust/Cargo. The Node.js SDK requires Node 22.18+; Yarn manages the JavaScript workspaces.
Docker runs require a running Docker daemon and an agent image built with `hbridge docker build`.
Explicit host runs require installed, authenticated Claude Code or Codex CLIs, which hbridge finds in `PATH` or through
[`HBRIDGE_CLAUDE_BIN` and `HBRIDGE_CODEX_BIN`](#environment-variables).

```bash
cargo install --path core --locked
hbridge docker build
hbridge docker login codex
hbridge doctor
```

Docker is the default. Missing images or unavailable Docker fail without host fallback.
Provider versions in [the embedded Dockerfile](../core/docker/Dockerfile) match the captured fixture versions.

## CLI

| Option | Meaning |
| --- | --- |
| `-a, --harness` | `claude` or `codex` |
| `-P, --profile` | Named configuration profile |
| `-m, --model` | Provider model ID or alias |
| `-e, --effort` | `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; minimal maps to low |
| `-p, --permission` | `read-only` (default), `edit`, or `full` |
| `-C, --cwd` | Workspace. In Docker, it also selects the [home](#homes), and without it the agent gets an empty temporary directory, whose files are lost after the run. The CLI notes that on stderr if the agent may edit. A host run without it uses the current directory |
| `--add-dir` | Extra directory that the agent may access (repeatable) |
| `-s, --system` | Appended instructions, at most 100 KiB |
| `-r, --resume` | Earlier session UUID. In Docker, it must come from the same [home](#homes) |
| `--schema` | JSON Schema filename or inline object |
| `--ephemeral` | Disable session persistence; conflicts with resume |
| `-t, --timeout` | `90s`, `10m`, `1h`, or milliseconds with `ms`; bare numbers mean seconds. Defaults to 60 minutes; `0` removes the [deadline](#time-memory-and-cpu) |
| `--attach` | Image to attach (repeatable); sets `images` |
| `--env KEY=VALUE` | Extra provider environment variable (repeatable). `--env KEY` copies it from the calling shell |
| `--label` | Name of the application or task for the [audit log](#audit-log); the provider never receives it |
| `--allow-commits` | Docker only: let the agent commit, and import the commits after the run; see [Commits](#commits). Has no effect with `read-only`, which the CLI notes on stderr |
| `--block-network ADDRESS` | Docker only: another address or CIDR range to block (repeatable); adds to the profile's; see [Network](#network) |
| `--allow-api-keys` | Enable API credentials and disable default subscription requirement. A profile's `requireSubscription: true` still applies |
| `-f, --format` | `jsonl` events (default), `json` final result, or `text` final answer |
| `--raw` | Preserve original provider records in CLI JSONL events |
| `--config` | Explicit config layered over the user config |
| `--spec` | Complete RunSpec JSON filename or `-` for stdin; conflicts with run/profile overrides |
| `--local` | Explicit host execution; conflicts with Docker/home/image selectors |
| `--docker`, `--home`, `--image` | Select/customize Docker; override a local profile |
| `-- <args>` | Trusted provider arguments |

The prompt comes from positional arguments or stdin; pipe prompts starting with `-`.
Run `hbridge run --help` for all flags and `hbridge rpc` for language-neutral integration. `hbridge protocol schema`
prints the JSON Schema of its [messages](PROTOCOL.md).

Exit codes: 0 success, 1 execution/cleanup failure, 2 usage/spec/config error, 3 auth/billing,
4 rate limited, 124 timeout, 130 aborted. JSONL runs, including those that validation rejects, emit exactly one
final `done` while the output channel is usable. Broken or blocked output may be discarded during cancellation so cleanup can complete.

## Events

Normalized types are `start`, `text`, `reasoning`, `tool_call`, `tool_result`, `usage`, `rate_limit`,
`error`, `unknown`, and `done`. Only `done.result` is authoritative: provider error events may be recovered retries.
Raw provider records are preserved by the SDK and RPC; the CLI includes them with `--raw`.

Final results contain `harness`, `ok`, `text`, `exitCode`, `signal`, `durationMs`, and a bounded `stderr` tail;
optional fields include `sessionId`, `structured`, `usage`, `error`, `cleanupIssues`, `newRepositories`, and `commits`.
An execution error and required cleanup issues are independent. Cleanup failure makes `ok` false even if
execution succeeded. `isSuccessfulResult()` narrows a clean successful result in Node.js.
Usage is provider-reported: Claude run totals and Codex resumed-session totals have different scopes.
Missing usage and successful empty text are supported.

Provider records have a 4 MiB UTF-8 byte limit (`maxRecordBytes`). Final accumulated results may be larger.
Streaming delivery and Node replay use finite byte budgets; consume events promptly or use `runToCompletion()`.
That method parses the entire provider stream with no retained progress events.

## Subscription policy and API opt-in

`allowApiKeys` defaults to false. `requireSubscription` independently defaults to `!allowApiKeys`.
Before launching an agent, the core asks Claude `auth status --json` or Codex `login status` in the selected
environment. Subscription execution requires a Claude.ai/ChatGPT login or a verified Claude setup token: Claude runs
need no other login when `CLAUDE_CODE_OAUTH_TOKEN` in hbridge's environment, or in the run's `env`, holds a token from
`claude setup-token`.
Successful login checks are cached for 60 seconds, up to 256 invocation identities per core process.
A Docker run asks in its own container, once the network is restricted and the image's entrypoint is done, with the
provider's user and environment but outside the workspace. Without an eligible login the provider does not start,
the container is removed, and `exitCode` is null. If the container itself ends before that, for example because an
entrypoint fails, the error, `exitCode`, and `stderr` are those of the container.

The child environment removes these provider credentials/endpoints unless API keys are explicitly allowed:
`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, `CODEX_API_KEY`.
Provider keys in explicit `env` are also removed, and required subscription runs unset them inside containers.
Git redirection and inherited parent-agent variables are sanitized.

Host runs also drop inherited variables that look like credentials: conventional names such as `*_TOKEN`, `*_SECRET`,
`*_PASSWORD`, `*_KEY`, and `*_DSN`, and URLs that contain a password. Proxy variables are kept. Pass a credential the
agent needs explicitly, for example `--env GITHUB_TOKEN`. Containers never inherit the caller's environment, apart from
the Claude setup token and, when allowed, provider API keys. A run's `env` never affects the host's `docker` command.

Claude never loads a repository's own settings, because they can run hooks. Host runs load your user settings; Docker
runs load none. With API billing allowed, `--setting-sources` in `extraArgs` overrides this.
While a subscription is required, Claude rejects `extraArgs` settings/credential
switches; Codex pins `model_provider="openai"`. A Claude init record indicating API billing stops the run.
Never pass untrusted data to `extraArgs`, `dockerArgs`, environment or management methods.

`hbridge doctor` and the SDK's `doctor()` check the [home](#homes) of the project in the current directory. In the SDK,
pass another workspace as the third argument, or call `doctor(undefined, false)` to check host providers. Docker
reports name the `home`. Diagnostics read login state freshly, check required CLI flags, and report missing flags
separately from failed help probes. An API login may be logged in while being ineligible for subscription execution.
It judges the login under the rules for runs, in the environment of a run without `env`. A setup token is therefore
accepted if hbridge's own environment has it in `CLAUDE_CODE_OAUTH_TOKEN`.

### Acceptable use

Local Harness Bridge is made for one person who runs agents on their own machine with their own subscription. It starts the
providers' official CLIs, and you sign in through their own login. It does not make other uses acceptable. As of
December 2026, the providers say:

- **Anthropic** designs subscription login for ordinary use of Claude Code, and assumes individual usage in its plan
  limits. Developers must not route requests through plan credentials on behalf of their users, and should use API keys
  for products and services. Anthropic may enforce this without notice. See
  [legal and compliance](https://code.claude.com/docs/en/legal-and-compliance).
- **OpenAI** recommends API keys for automation. It describes ChatGPT login for trusted private machines only, and warns
  against exposing Codex in public or untrusted environments. Its terms forbid sharing an account and circumventing
  rate limits, and allow it to suspend accounts that break them. See
  [authentication](https://learn.chatgpt.com/docs/auth.md),
  [automation](https://learn.chatgpt.com/docs/auth/ci-cd-auth.md), and the
  [terms of use](https://openai.com/policies/row-terms-of-use/).

In practice:

- Do not answer other people's requests with your subscription, whether from a server or from your own machine.
- Do not share a login, a home, or a setup token with other people. If you give your app to someone, they need their own
  subscription, login, and hbridge. Check the providers' terms before you distribute such an app.
- Do not rotate between subscriptions to get around their limits. hbridge has no such feature on purpose. Separate
  [homes](#homes) are for accounts with different purposes, such as a personal one and one for work.
- Use `allowApiKeys` with your own API key for anything that is not personal use.

These rules are summarized here for convenience and can change. The providers' terms decide.

## Permission levels

| Level | Claude on host | Codex on host | Docker |
| --- | --- | --- | --- |
| `read-only` | Limited tool allowlist, writers denied, no MCP servers | Native read-only sandbox | Workspace mounts read-only |
| `edit` | `acceptEdits` | Workspace-write plus run scratch | Workspace mounts read-write |
| `full` | Bypass permission prompts | Bypass sandbox/approvals | Same as `edit` |

In Docker, providers never ask for approval, and the mounts set the limits, so `edit` and `full` give the same access.
Host execution relies on provider controls and is not an independent filesystem boundary.
Claude host read-only can still run Bash allowed by user settings; Codex can load configured MCP servers.
Docker bypasses Codex's native sandbox because nested namespaces are unavailable in the unprivileged container.

## Docker sandbox

Each run gets a fresh container. It is removed after completion,
abort, or timeout, and it stops by itself if hbridge is killed. `HOME` is `/tmp` and starts empty, so shell startup
files do not carry over.
Host paths are mounted at matching absolute container paths, including schema scratch files and shared Git
metadata for linked worktrees. Runs use local images (`--pull=never`).

Workspace/addDirs modes follow the requested permission. `sandbox.mounts` are explicit writable mounts.
Attached `images` are mounted read-only at their host path. Symlinks in `cwd` and `addDirs` are resolved first, so
`/tmp/project` appears as `/private/tmp/project` in containers started from macOS.
Nested mounts retain the nearest ancestor's access mode.

The [Docker options](PROTOCOL.md#docker-options) are `kind`, `image`, `home`, `network`, `blockedNetworks`, `cpus`,
`memory`, `allowCommits`, `mounts`, and `dockerArgs`. The command line has flags for `image`, `home`, `blockedNetworks`,
and `allowCommits`. Set the others in a [configuration profile](#configuration) or with `--spec`.

The Docker recipe is embedded in the binary, so `hbridge docker build` works outside the repository. hbridge never pulls
images: a run, `doctor`, or `docker login` that reports `No such image` also says what to do. To add tools for your
projects, build an image `FROM hbridge-agent` and select it with `image`. Rebuild both after an update of hbridge.

### Homes

A home is a Docker volume, `hbridge-home-<name>`, mounted at `/home/node`. It keeps provider logins, sessions, and Codex's
`AGENTS.md` and skills between runs. Provider settings in it are not loaded, so one run cannot plant hooks or MCP
servers for the next. To use MCP servers in Docker, pass them through trusted `extraArgs`.

`sandbox.home` (`--home`) names the home to use. Without it, each project has its own:

| Workspace (`cwd`) | Home |
| --- | --- |
| In a Git repository | One for the repository, shared by all its worktrees and subdirectories |
| Outside Git | One for that exact directory; its subdirectories have their own |
| None, in the CLI or over RPC | `default` |

The Node.js SDK fills in a missing `cwd` with the directory of your process, so its runs always belong to a project.

The name combines the project's directory name with a hash of its path, such as `my-app-1a2b3c4d5e6f`, so a project that
you move or rename gets a new home. A submodule, and a checkout whose Git directory was placed elsewhere, count as
projects of their own.

Every project needs its own login once. `hbridge docker login` and `hbridge doctor` use the home of the project in the
current directory, and a run without a login fails with the exact command to run. These two commands do not read
configuration profiles, so pass them the `--home` and `--image` that your runs use.

```bash
cd ~/work/my-app
hbridge docker login codex
hbridge run -a codex -p edit -C "$PWD" "Make the tests pass"
```

To share a login, give the same name everywhere, such as `default`:

```bash
hbridge run --home default -a codex -C "$PWD" --resume "$SESSION_ID" "Continue"
```

A session can be resumed only in the home that created it. To keep a login for one project across a move, or for
workspaces that are created for a single run, set `home` in a [configuration profile](#configuration) or in the RunSpec.

hbridge never copies or deletes homes. List them with `docker volume ls --filter name=hbridge-home-`, and remove one,
including its logins and sessions, with `docker volume rm`.

### Git protection

Git runs commands named in a repository's configuration and hooks, so an agent that can change them can run code on
your machine the next time you use Git there. In Docker, `.git`, the hooks directory (`core.hooksPath` or the default),
and the `.git` entries of existing submodules are read-only, and an uninitialized submodule directory is read-only as a
whole. This includes files and directories in the workspace that Git reaches [through a
symlink](#configuration-and-hooks-linked-into-the-workspace). The directories above them cannot be renamed. Agents can
edit files and run `git status`, `diff`, and `log`, but they cannot stage or commit, unless you [allow
commits](#commits). Moving files into or out of a protected repository or submodule needs a copy instead of a rename.

In a workspace below the top of a checkout, Git works too, but the container has only the workspace, so `git status`
lists the files outside it as deleted. Use `git status .` there.

Hooks that call scripts elsewhere in the workspace, as Husky does, run whatever the agent left in those scripts, so
review them like any other edited file. Submodules are found in the current index; one that exists only on another
branch is not covered when you switch to it.

A run is refused when the protection could not hold: with a symlinked `.git`, a path in `sandbox.mounts` that would
make a protected one writable, `dockerArgs` that add mounts or privileges, or, if a workspace belongs to a repository,
your global Git configuration directly in a writable directory, for example because your home directory is that
repository. Host processes that replace these paths during the run are outside the guarantee.

#### Repositories below a workspace

Every repository that exists in a writable directory when the run starts gets the same protection, whether it is a clone
inside another repository or one of many projects in `~/projects`. That covers `cwd` and `addDirs` with `edit` or `full`
permission, and `sandbox.mounts`. If `.git` is a file, as in linked worktrees, the Git directory that it names is
read-only as well when it is in a writable directory. Repositories of other users are included, although Git itself
refuses to read them. `allowCommits` does not extend to these repositories: they stay read-only for Git unless you pass
them in `addDirs`.

What this does not cover:

- **Directories that hbridge did not get to.** The search stops after 2 seconds or a million directory entries, starts
  with the directories closest to the top, and does not follow symlinks. If it stops early, the run continues, existing
  repositories in the directories left out are not protected, and the result says so with `complete: false` in
  `newRepositories`. If the file system stops responding, that applies to all of them. It also applies to directories
  that belong to you but that you have no permission to read, because the agent can change their permissions. Choose a
  smaller workspace, or pass the repository in `addDirs`, to be sure.
- **Bare repositories,** unless the `.git` file of a checkout leads to one.
- **Links out of damaged repositories.** If Git cannot read a repository, its `.git` and its Git directory are still
  read-only, but not hooks and included settings elsewhere in the workspace. Check `core.hooksPath` and `include.path`
  before you repair it.
- **Repositories that an agent creates.** Their configuration takes effect if you stage them or run Git inside them.
  After a run, `newRepositories` in the result lists the directories that gained a `.git` entry, and those whose `.git`
  file named a Git directory that did not exist before. The command line also lists them on stderr with
  `--format text`, and in every format when it was interrupted, because it then prints no result. Review them before you
  use Git there. The list has at most 100 paths, and `complete` is also false if it was cut or if the search after the
  run stopped early. The next run protects these repositories like any other.

A run can have at most 1000 mounts and is refused beyond that. A repository directly below the workspace takes two, so
about 500 repositories fit. Docker Desktop needs roughly 10 ms per mount to start a container, so a workspace with
200 repositories starts about 4 seconds later. On Linux the difference is well below a second.

Tools that update clones in place fail for clones that existed before the run, for example in `deps` of Mix,
`.build/checkouts` of the Swift Package Manager, or `.terraform/modules`. They report `Read-only file system` for files
in `.git`, or `Device or resource busy` when they delete or rename the directory. Update such dependencies on your
machine, or delete the clones before the run so that the agent's tool creates them again; `newRepositories` then lists
them. If the tool can keep its clones elsewhere, a directory below `/tmp` in the container avoids the question.

#### Commits

With `sandbox.allowCommits` (`--allow-commits`) and `edit` or `full` permission, the agent can stage, commit, and create
branches in the repositories of `cwd` and `addDirs`. Your `.git` still stays read-only. The agent gets a private Git
directory that starts with your refs, index, and ignore rules and reads existing objects from your repository. After
the run, a second container without network, login, or workspace packs the new commits. hbridge verifies them with
Git's `fsck` checks and imports them into your repository.

| The agent's change | Result |
| --- | --- |
| New commits on the branch you had checked out | The branch is fast-forwarded |
| A new branch | It is created |
| Rewritten history, changes to other branches, tags, stashes, commits on a detached HEAD | Held back |
| A branch that you moved, created, or switched away from during the run | Held back |
| Commits that add a submodule or change `.gitmodules` | Held back |
| Commits that change hooks or settings that Git uses in any checkout of the repository, also [through symlinks and includes](#configuration-and-hooks-linked-into-the-workspace) | Held back |
| Commits to files that need a configured Git filter | Held back |
| Commits to the checked-out branch that add files outside a sparse checkout | Held back |
| Commits that add a file with a decomposed Unicode name, if your Git composes names, as on macOS | Held back |
| Commits that change files outside the workspace, also by merging another branch | Held back |
| Commits that it dropped, with `git reset`, `git commit --amend`, `git rebase`, or `git stash drop` | Kept for a while, see below |
| Deleted refs, configuration, hooks, remote-tracking refs, notes, staged changes without a commit | Ignored |

`commits` in the result lists what was imported and what was held back, with the reason. The CLI prints the same on
stderr with `--format text`, and in every format when it was interrupted, because it then prints no result.

Commits that are held back do not touch your branches and do not affect `ok`. They stay reachable as
`refs/hbridge/<id>/heads/<branch>`, or `tags/<tag>`, `stash-<n>`, or `HEAD` in place of `heads/<branch>`. Review them
with `git log`, take what you want with `git merge` or `git cherry-pick`, and remove them with `git update-ref -d <ref>`.
The agent's files are still in your working tree, and Git refuses to overwrite them, so discard or stash them before
you merge.

An agent can also move changes out of your files that you had not committed:

- **Stashed.** Every entry of its stash is held back. `stash-0` is the newest, as in `git stash list`. Restore one with
  `git stash apply refs/hbridge/<id>/stash-<n>`.
- **Committed or stashed, and then dropped.** In your own repository, Git's logs would keep such commits for some weeks.
  hbridge therefore adds them to the log of `refs/hbridge/dropped`, without mentioning them in the result. List them
  with `git log -g refs/hbridge/dropped`; Git removes old entries by itself. Dropped commits of more than 100 MiB in
  one run are not kept.
- **Overwritten or deleted**, for example with `git checkout -- <file>`, `git reset --hard`, or `rm`. These changes are
  gone, as with any agent that may edit your files, also if the agent had only staged them. Commit or stash your work
  before a run if you cannot afford to lose it. What you had staged yourself is still in your index.

Your checkout stays on its branch. If the agent switched to a new one, its files look like uncommitted changes on
yours. To continue on the new branch without touching files, run `git symbolic-ref HEAD refs/heads/<branch> && git
reset`, which also unstages what you had staged.

An import updates the index together with the branch, so committed files are clean in `git status` and what you had staged
or changed before the run stays that way. hbridge never writes to files in the working tree. If the agent committed a
file for which you staged different content, the branch is held back and the index stays as it is. The agent starts
with your index, so its `git commit` includes what you had staged, as your own would.

What the agent does not get:

- **Configuration.** Only your identity and the settings for file modes, line endings, encoding, and sparse checkouts are
  copied. Remotes, credentials, aliases, and hooks are not, so your commit hooks do not run, neither for the agent
  nor during the import.
- **Signing.** The agent's commits are unsigned even if you set `commit.gpgSign`. After a review, sign them yourself, for
  example with `git rebase --force-rebase --gpg-sign <commit before them>`.
- **Filters.** Git LFS, git-crypt, and other filters do not run, so files that use one can look modified to the agent. If
  it commits such a file, the commits are held back, because they contain the original content instead of a pointer or
  encrypted text. LFS objects are not transferred.
- **Composed file names on macOS.** Programs there often store "é" or "й" as a letter and a separate accent. Git on
  macOS joins them, but Git in the container cannot. hbridge hides the second name of files that you already track, so
  changes to them are committed normally. An untracked file that is stored like that, or any new file in a directory
  that is, can only be added under the stored name, and then the commits are held back. A fresh clone stores joined
  names.

Linked worktrees, submodules as workspaces, repositories without commits, SHA-256 repositories, shallow clones, and
borrowed objects (`git clone --shared`) work. In a workspace below the top of a checkout, files outside it are marked as
sparse, so the agent cannot delete them by accident. Existing submodules and other repositories below a workspace stay
protected as described above; to commit inside one, make it a workspace. The run is refused in a partial clone, during
an unfinished merge, rebase, cherry-pick, or revert, and if `core.worktree` separates the checkout from its Git
directory. If hbridge runs as root, the agent's user cannot write to the private directory, and the run fails with a
message.

Commits made before a timeout, cancellation, or provider error are imported too, like edits, which also remain. The
transfer may take 60 seconds per run, and move 1 GiB of new objects and 1000 changed refs per checkout. If it fails or
reaches a limit, the result has `ok: false` and a `cleanupIssues` entry with `resource: "commits"` that names the
directory with the agent's work, below `$XDG_DATA_HOME/hbridge/commits` (default `~/.local/share/...`). hbridge does
not delete it. Try again, with limits of one hour and 64 GiB, or delete the directory to discard the work:

```bash
hbridge import-commits ~/.local/share/hbridge/commits/1a2b3c4d
```

It prints `ok`, `commits`, and `cleanupIssues` as in a result, and exits with 1 if the import is still incomplete.
The same command imports the commits of a run whose hbridge process was killed. If you have removed the worktree since
then, the commits of its branch are held back in the main repository. Do not run Git inside the directory with the
agent's work: the agent could write its configuration.

The container that reads the agent's Git directory has the default `memory` and `cpus` of a run, or the run's own
values if they are larger.

When several runs commit to one branch at the same time, the first import moves it and the others are held back. Use a
[worktree](#worktrees) for each run instead.

#### Config includes

`include.path` and `includeIf.<condition>.path` work, for example to select an identity per directory in `~/.gitconfig`.
hbridge follows every include, whether or not its condition holds now, because a condition can start to hold later. An
included file outside the writable directories needs nothing. One inside them is mounted read-only, and so is the file
that includes it. The run is refused, with a message naming both files, if the agent could still change the included
settings: the file does not exist yet, is not a regular file, is mounted writable, or is reached through a symlink or a
`..` step in a writable directory. Create the file, move it out of the workspace, or include it by its real path.
Only the active configuration determines the protected hooks directory: a `core.hooksPath` inside the workspace that an
inactive include would select is not protected.

#### Configuration and hooks linked into the workspace

`~/.gitconfig` is often a symlink into a dotfiles repository. If that repository is a writable workspace, the real file
is mounted read-only, because its settings apply to every repository you use. The same holds for
`$XDG_CONFIG_HOME/git/config`, `GIT_CONFIG_GLOBAL`, the system file, and a linked `.git/config`, and for a link higher
up, such as `~/.config`. The rules for a refusal are those for includes. In particular, a link to a global file that does
not exist yet is refused, because the agent could create it: create an empty file, or remove the link. If only the
directory is linked, that can concern a file you do not use, such as `~/.config/git/config`.

Hooks follow the same rules. A hooks directory that is a symlink into the workspace, or lies behind one, is mounted
read-only at its real location, and created there if it is missing. When a hook is a symlink to a file in the
workspace, such as `.git/hooks/pre-commit -> ../../scripts/pre-commit`, that file is read-only during the run. The run
is refused if the file does not exist or is reached through another symlink in the workspace. Links that Git does not
run as hooks, such as `*.sample` or `common.sh`, are ignored.

Three cases are not covered: a system file that has no settings yet, a home directory that itself lies inside a
writable workspace and has no global configuration yet, and runs without a Git repository in or above any workspace.

### Network

Without `sandbox.network`, hbridge blocks these before the agent receives its prompt:

- private and link-local ranges, and cloud metadata;
- every address on the network interfaces of the machine running hbridge, including public ones;
- the container's own IPv6 network, with the host and other containers on it, even if Docker uses a public prefix;
- the ranges in `sandbox.blockedNetworks`.

The rest of the public internet stays reachable, and so do the configured DNS servers, on port 53 only, even when they
are inside a blocked range. If the rules cannot be prepared or applied, the run fails. The image needs `nft`, which
images built `FROM` the bundled one inherit.

hbridge reads the interface addresses when a run starts. It cannot discover the public address of your router or another
address that reaches your machine by NAT, the address of a remote Docker host, or, when hbridge itself runs in a
container, the addresses of the machine around it. List those yourself:

```json
{ "defaults": { "sandbox": { "kind": "docker", "blockedNetworks": ["203.0.113.7", "2001:db8:12::/48"] } } }
```

`blockedNetworks` takes up to 1024 IPv4 or IPv6 addresses and CIDR ranges. Names, port numbers, and ranges with bits set
after the prefix, such as `203.0.113.7/24`, are rejected. `--block-network` adds to the profile's list. As with other
sandbox options, a profile's `sandbox` replaces the one in `defaults`, including this list.

An explicit `network`, including `bridge`, or `--network` in `dockerArgs` is used as given, without any of these
restrictions, and cannot be combined with `blockedNetworks`. Choose one when the agent needs a service on your machine
or LAN.

### Time, memory, and CPU

| Option | Default | No limit |
| --- | --- | --- |
| `timeoutMs` (`--timeout`) | 60 minutes, for Docker and host runs | `0` |
| `sandbox.memory` | `"4g"` | `"0"` |
| `sandbox.cpus` | `2` | `0` |

`memory` takes a Docker size such as `"512m"` and includes swap: the container gets none beyond it. `cpus` limits CPU
time, may be fractional, and may exceed the machine's CPU count. Both also apply to login checks, `doctor`, and
`docker login`, which uses the defaults. A memory or CPU limit in `dockerArgs`, such as `--memory` or `--cpus`,
replaces the one here; add `--memory-swap` to `dockerArgs` to allow swap.

When the kernel stops the provider because memory ran out, the run's error says so and names `sandbox.memory`. If only a
tool that the agent started is stopped, the agent sees that tool fail and the run continues. hbridge learns the cause from
Docker's recent events. On a very busy daemon the event may already be gone, and the error then reports only exit code
137, which otherwise means that something else killed the container.

### Privileges and ownership

Containers run without capabilities, with `no-new-privileges`, at most 4096 processes, reduced CPU weight, and a higher
chance of being stopped first when the host runs out of memory. `sudo` does not work inside the container.

On Linux, `hbridge docker build` gives the agent your user and group IDs so it can edit files you own. Rebuild the
image if a different user runs hbridge. Homes keep their previous owner: use a new `home`, or give an existing one, here
`default`, to your user:

```bash
docker run --rm -u 0 -v hbridge-home-default:/home/node hbridge-agent chown -R "$(id -u):$(id -g)" /home/node
```

Agents never run as root. If hbridge runs as root, the agent uses UID 1000 and can edit only what that user can write.
Git refuses repositories owned by someone else, so root also needs `git config --global --add safe.directory <path>`
for a repository of that user.

The run fails before the provider starts, with a message naming the path, if the agent cannot write to its home or a
workspace, or cannot read a workspace in a read-only run. Paths in `sandbox.mounts` are not checked.

## Cancellation and cleanup

`job.abort()` and `RunSpec.signal` send protocol cancellation. Closing a core RPC session or sending SIGINT, SIGTERM, or
SIGHUP also cancels its owned runs. A closed terminal sends SIGHUP; start hbridge with `nohup` to let its runs go on
without the terminal. Results are published after required cleanup. Host process groups and observed
escaped descendants are terminated; failed process inspection appears in the stderr diagnostics.
hbridge inspects the processes of host runs every second, so a child that is started and orphaned between two
inspections may escape. Container removal terminates all container processes.

Run timeouts are stop deadlines, not final-publication deadlines. An in-flight Docker create has up to 60 seconds
to settle before removing the reserved container name; removals/probes retry within a 20-second budget, with up to
three attempts, and a removal the daemon has already started is awaited within that budget. Scratch cleanup has a
5-second budget. With `allowCommits`, importing commits adds up to 60 seconds, and removing its container and its files
up to 20 and 5 seconds. A slow daemon can therefore delay the final result.
The Node SDK allows 120 seconds for cancellation/transport shutdown by default.
SIGKILL cannot run cleanup, but the container notices and stops within a few seconds. `hbridge docker gc` collects
containers left behind by other failures, such as a daemon restart.

## Audit log

The audit log shows which of your applications ran what, and how many tokens it used. Start hbridge with
`HBRIDGE_AUDIT_LOG` set to an absolute path to record every run in that file, whether it came from the
CLI, RPC, or an SDK. The setting belongs to whoever starts the hbridge process. There is no RunSpec field, RPC parameter,
or configuration key for it, because callers choose those, and RPC runs do not read configuration files. An empty value
is an error, not a way to turn the log off.

Each finished run adds one JSON line:

```json
{"version":1,"startedAt":"2026-01-31T09:30:00.125Z","label":"notes-app","harness":"codex","permission":"edit","apiBillingAllowed":false,"sandbox":{"kind":"docker","image":"hbridge-agent","home":"notes-app","network":{"restricted":true}},"cwd":"/home/me/notes","outcome":"ok","durationMs":48210,"exitCode":0,"sessionId":"0f8fad5b-d9cb-469f-a165-70867728950e","usage":{"inputTokens":5120,"outputTokens":830},"cleanupIssues":0}
```

| Field | Meaning |
| --- | --- |
| `version` | Format version. New fields can appear without a new version |
| `startedAt`, `durationMs` | UTC start time, and the time until cleanup finished |
| `label` | The caller's `label`: 1 to 64 letters, digits, `.`, `_`, and `-`, starting with a letter or digit |
| `harness`, `model`, `permission` | As requested. `model` is absent when the provider chose it |
| `apiBillingAllowed` | True unless the run required a subscription |
| `sandbox` | `kind` is `docker` or `host`. Docker adds `image`, `home`, and `network`: `restricted` tells whether hbridge's [network rules](#network) applied, and `mode` is an explicit `sandbox.network` |
| `cwd` | Absolute host directory. Absent for a container without one |
| `outcome` | `ok`, or the `error.kind` of the result |
| `exitCode`, `sessionId`, `usage` | As in the result, when known. Codex usage of a resumed session includes its earlier turns |
| `cleanupIssues` | Number of cleanup problems. A run is successful only if this is 0 and `outcome` is `ok` |

Runs that validation rejects are recorded too, without the options that were invalid. Texts longer than 512 bytes
(4096 for `cwd`) are cut and end with `…`. The prompt, answer, error messages, environment, schema, `systemPrompt`,
`extraArgs`, `dockerArgs`, and stderr are never recorded.

The log is checked before each run. If it cannot be opened for writing, the run fails with a `spawn` error and no provider
starts. If only the final write fails, for example because the disk is full, the run has already happened: hbridge
reports it on stderr and adds a `cleanupIssues` entry with `resource: "audit"`, so the result has `ok: false`.
Each log access may take up to 5 seconds. A process that is killed with SIGKILL does not record its active runs.

hbridge creates the file with mode 0600 and refuses symbolic links and anything that is not a regular file. It opens and
locks the file for each record and appends the line in one write, so several processes can share a log on a local
filesystem. hbridge does not rotate the log. You can rename the file at any time, and the next record starts a new one.
Keep it outside every workspace and mount, so that no agent can change it.

`hbridge stats` summarizes the log named by the same variable:

```bash
export HBRIDGE_AUDIT_LOG="$HOME/.local/state/hbridge/audit.jsonl"   # the directory must exist
hbridge stats --since 24h
hbridge stats --format json
```

It prints the number of runs, unsuccessful runs, median and 95th percentile duration, and token totals: overall, by
harness, by label, and by outcome. `--since` accepts the units of `--timeout` and compares start times. Percentiles use
the nearest rank and include rejected runs. Damaged lines and unknown format versions are skipped and counted. The JSON
object has `totals`, the lists `byHarness`, `byLabel`, and `byOutcome`, in which `null` stands for runs without the
field, and `skipped`.

## Worktrees

Managed worktrees live under `$XDG_DATA_HOME/hbridge/worktrees` (default `~/.local/share/...`), keyed by shared
repository identity. Existing managed branches can be reused. `hbridge worktree ls` lists every checkout and marks the
managed ones. Removal always refuses unmanaged worktrees. Without `--force`, it also refuses uncommitted changes,
submodules, and requested deletion of unmerged branches. Pruning unlinks symlinks rather than following them and refuses
ambiguous ownership or symlinked managed roots.

## Library

Install the SDK from `packages/node` and the native core separately. Use `createClient({bin})`, `HBRIDGE_BIN`, or
`hbridge` on PATH. The package does not include the CLI.
`RunSpec.bin` selects a local provider executable; client `bin` selects the bridge core.

Public APIs include `run`, `runToCompletion`, `createPool`, `createClient`, result/event types,
`doctor`/`doctorDocker`, configuration helpers, worktree helpers, and Docker orphan collection.
The [SDK definitions](../packages/node/src/types.ts) and [protocol](PROTOCOL.md) document the two boundaries.

An AgentRun supports one event iterator. Iterator return discards replay storage without aborting execution.
Late iteration replays stored events within the 8 MiB default `eventBufferBytes` budget. A consumer that falls behind
that budget cancels the run. If nobody is iterating, the run continues and only replay is lost: a later iterator
receives an `event_overflow` error followed by `done`. Pools limit total and per-provider concurrency,
snapshot queued inputs, and cancel queued jobs before spawning a core process. Relative paths use the caller's
submission directory; config-file paths use that file's directory.

`ClientOptions.corePool` enables reusable native workers with bounded concurrency and waiting count/bytes.
`client.close()` cancels owned native operations and awaits process exit. `pool.runToCompletion()` schedules
result-only execution without progress retention.

### Reusable workers

By default each operation starts its own `hbridge` process. With `corePool`, workers serve one operation at a time and
stay available for later ones from the same directory:

| `corePool` option | Default | Meaning |
| --- | --- | --- |
| `concurrency` | Required | Most `hbridge` processes at a time, including those that are exiting |
| `maxQueued` | 32 | Most waiting operations; `0` rejects an operation when no worker is free |
| `maxQueuedBytes` | 8 MiB | Most UTF-8 bytes of waiting requests |
| `idleTimeoutMs` | 30 seconds | Time until an unused worker exits |

A worker also exits after 128 operations or a transport failure. An operation over a queue limit fails with an `agent`
error that names the limit. `timeoutMs` of a run does not include waiting; use an `AbortSignal` to limit both. Failed
operations are not retried, because repeating a run could repeat its edits. Call `client.close()` before your
application exits.

`node scripts/benchmark-core-pool.mjs isolated 500` and `pooled 500` compare the two modes, after `yarn build:release`
and `yarn build:node`. They start no provider and use no quota.

## Configuration

Profiles come from `~/.config/hbridge/config.json` (`$XDG_CONFIG_HOME`) and an optional explicit `--config` or
`HBRIDGE_CONFIG` file. Repository-local files are never loaded automatically. Explicit files must exist.
Defaults, selected profile, and caller overrides layer in that order; `env` maps merge by key, and other values,
including all of `sandbox`, replace earlier ones. The CLI flags for Docker options change only their own option.

`hbridge run` applies these files. RPC runs and the SDK do not, unless the application combines them itself with
`config.load` and `config.resolve`, or `loadConfig()` and `resolveSpec()`.

```json
{
  "defaults": { "timeoutMs": 1800000 },
  "profiles": {
    "reviewer": { "harness": "claude", "permission": "read-only" },
    "coder": { "harness": "codex", "effort": "high", "permission": "edit", "sandbox": { "kind": "docker", "home": "coder", "memory": "8g" } },
    "local-reviewer": { "harness": "codex", "sandbox": false }
  }
}
```

Path-like bin, cwd, addDirs, images, sandbox mounts and schema filenames resolve relative to their config file.
Unknown RunSpec/profile/sandbox keys and wrong field types are errors; partial profiles may omit fields filled later.
Complete runs require a provider and nonempty prompt and reject simultaneous resume/ephemeral settings.

### Environment variables

| Variable | Meaning |
| --- | --- |
| `HBRIDGE_BIN` | The `hbridge` executable that the Node.js SDK starts |
| `HBRIDGE_AUDIT_LOG` | Absolute path of the [audit log](#audit-log) |
| `HBRIDGE_CONFIG` | Configuration file to use when `--config` is absent |
| `HBRIDGE_CLAUDE_BIN`, `HBRIDGE_CODEX_BIN` | Provider executables for host runs without `RunSpec.bin` |
| `CLAUDE_CODE_OAUTH_TOKEN` | Claude [setup token](#subscription-policy-and-api-opt-in) |
| `XDG_CONFIG_HOME` | Directory of `hbridge/config.json`; defaults to `~/.config` |
| `XDG_DATA_HOME` | Directory of managed worktrees and [kept commits](#commits), below `hbridge`; defaults to `~/.local/share` |

hbridge calls the `docker` command with its own environment, so variables such as `DOCKER_HOST` apply.

## Development

```bash
cargo test --manifest-path core/Cargo.toml --locked  # independent core

yarn install --immutable
yarn verify                                       # entire monorepo
yarn test:docker                                  # optional Docker fixture image
```

Recorded fixtures under `core/tests/fixtures/providers` cover Claude 2.1.296 and Codex 0.162.0.
Read [their sanitization notes](../core/tests/fixtures/providers/README.md) before adding recordings.
Tests use local fixtures and consume no provider quota. Native process lifecycle checks require process inspection;
Express tests require a localhost listener. Docker tests require the credential-free fixture image described
in `core/tests/docker-fixture/Dockerfile`. CI checks macOS/Linux Rust builds and Node 22.18/24 SDK consumers.

## Limitations

Provider behavior can change independently of the protocol. Recorded fixtures establish known behavior;
`doctor` checks installed capabilities. Codex structured output requires strict JSON schemas server-side.
Claude reasoning needs `--thinking-display=summarized` via trusted extraArgs. Windows is currently unsupported.
EOF and SIGINT/SIGTERM/SIGHUP permit cleanup; an unhandled host application SIGKILL does not.
