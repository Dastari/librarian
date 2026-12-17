# Security Policy

## Never post credentials or live host data

Do **not** include secrets, credentials, or private environment data in GitHub issues, pull requests, commit messages, logs, screenshots, or evidence bundles. In particular, never post:

- `LIBRARIAN_JWT_SECRET`, `LIBRARIAN_SOURCE_CREDENTIAL_KEY`, or `/etc/librarian/librarian.env`
- `v2:` encrypted credential envelopes or backup key files
- Session cookies, JWTs, refresh tokens, invite tokens, or passkey material
- Indexer API keys, tracker passkeys, SMB/NAS passwords, or external service tokens
- Live production databases, private hostnames/IPs, or personal media library paths

If a secret was accidentally committed or exposed, rotate it immediately (see [`docs/source-credential-rotation.md`](docs/source-credential-rotation.md)) before opening any public follow-up.

## Reporting a vulnerability

1. **Check GitHub Security Advisories first:** Open the repository's **Security → Advisories** tab (`https://github.com/Dastari/librarian/security/advisories`). If **Report a vulnerability** (private vulnerability reporting) is enabled, submit your report there.
2. **If private vulnerability reporting is not enabled:** Do **not** publish exploit details, proof-of-concept payloads, or credentials in a public issue. Instead, open a minimal public notice via the **Task or request** form stating only the affected domain/component and requesting a private reporting channel from a maintainer.

## What to include (sanitized)

Keep initial reports concise and free of live credentials:

- Affected Librarian version or commit SHA and deployment mode (Linux systemd, Docker, Windows server)
- Affected domain/component (for example, authentication, GraphQL API, casting, backup/restore, or packaging)
- Impact summary and minimal reproduction steps using **synthetic placeholder values** only
- Any suggested mitigation or patch notes

## Security references and automated checks

- Authentication, cookie, and reverse-proxy security contract: [`docs/authentication-security.md`](docs/authentication-security.md)
- Credential key rotation: [`docs/source-credential-rotation.md`](docs/source-credential-rotation.md)
- Systemd sandboxing and secret handling: [`docs/deployment-systemd.md`](docs/deployment-systemd.md)
- CI supply-chain and secret checks (`.github/workflows/ci.yml`): `cargo audit`, `cargo deny`, `cargo machete`, `pnpm run audit:ci`, and `gitleaks`.
