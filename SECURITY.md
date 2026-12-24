# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through
[GitHub security advisories](https://github.com/yarikleto/harness-bridge/security/advisories/new).
Do not open a public issue. Include the version (`hbridge --version`), the steps to reproduce, and the impact.

Security fixes are made for the latest version only.

## Security model

- Docker is the default boundary. Mounts enforce the requested workspace access, and a Docker failure never falls back
  to the host.
- With `--local` or `sandbox: false` there is no independent filesystem boundary, only the provider's own controls.
- Agents need network access to reach their provider. A read-only agent can still send what it reads over the network.
- Provider logins are stored in named Docker volumes. Anything that runs in the same home can read them.
- `extraArgs`, `dockerArgs`, `env`, `mounts`, and the management methods are trusted input. Never fill them from user requests.

The [reference](docs/REFERENCE.md#permission-levels) describes permissions and Docker isolation in detail.
