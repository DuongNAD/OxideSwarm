# Security Policy

## Supported Versions

Security fixes are applied to the `master` branch and shipped in the next `0.4.x` release. Older releases do not receive backported security patches.

| Version | Supported |
| :--- | :--- |
| Latest `0.4.x` (`master`) | Yes |
| Earlier `0.4.x` / `< 0.4.0` | No — upgrade to the latest release |

## Reporting a Vulnerability

**Do not open a public GitHub issue for a security vulnerability.**

Report vulnerabilities privately through **GitHub Private Vulnerability Reporting**:

- <https://github.com/DuongNAD/OxideSwarm/security/advisories/new> (**Security -> Report a vulnerability** in this repository)

*(Note for maintainers: ensure **Private vulnerability reporting** is enabled under **Settings -> Code security** so reporters can submit advisories directly.)*

Please include:

- A clear description of the vulnerability and affected component (master, worker, CLI, isolation backend, `agent-mesh`, or installer).
- Steps to reproduce or a minimal proof of concept.
- Your `oxideswarm --version`, operating system, and whether `--isolation fs` or `--isolation fs+net` was enabled.
- **No live secrets, tokens, or real host/LAN IP addresses.** If a cluster secret, dashboard token, join token, or P2P ticket was exposed, rotate it immediately (see [docs/SECURITY.md §5](docs/SECURITY.md#5-rotation-and-revocation)).

Maintainers aim to acknowledge private reports within **14 days** and coordinate disclosure once a fix is verified and released.

## Security Documentation

- **New to OxideSwarm?** Read the plain-language overview in [docs/guides/is-it-safe.md](docs/guides/is-it-safe.md).
- **Full technical security model** (threat model, cluster secret, every listening port, OS task isolation details, and secret file permissions): [docs/SECURITY.md](docs/SECURITY.md).
- **No independent security audit has been published yet.** See [docs/SECURITY.md](docs/SECURITY.md) for current guarantees and explicit non-goals.
