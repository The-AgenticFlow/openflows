# Manager operator configuration

The Manager reads these environment keys at startup in
[`config.rs`](../../../crates/openflows-manager/src/config.rs). This table covers
that module's configuration. Other processes have their own settings; use the
[deployment runbooks](operator-deployment.md) for profile-specific setup and
secret delivery. Set secret **references** through the selected secret provider,
not secret values in environment variables. Hosted deployments require the
settings described below; local mode has development defaults.

| Environment key | Meaning and behavior |
|---|---|
| `CODER_URL` | Coder API origin used by the Manager adapter; required in hosted mode. |
| `OPENFLOWS_AUTH_ALLOW_LOOPBACK` | Set `true` or `1` only to permit HTTP callback origins and insecure cookies on loopback development. |
| `OPENFLOWS_AUTH_COOKIE_SECURE` | Set `true`/`1` or `false`/`0`; insecure cookies require the loopback exception. |
| `OPENFLOWS_AWS_SECRETS_PREFIX` | AWS Secrets Manager prefix required with the AWS secret provider in hosted mode. |
| `OPENFLOWS_CODER_HOOK_SECRET_REF` | Provider reference for the Coder hook signing secret; required in hosted mode. |
| `OPENFLOWS_CODER_OPERATOR_TOKEN_REF` | Provider reference for the platform Coder operator token; required in hosted mode. |
| `OPENFLOWS_CODER_VERSION_BASELINE` | Pinned Coder readiness baseline; default `v2.37.3`. |
| `OPENFLOWS_CONNECTED_LOCAL_ENABLED` | Opt in to connected local mode; default disabled. |
| `OPENFLOWS_CRYPTO_MASTER_KEY_REF` | Provider reference for the OAuth envelope key; required in hosted mode. Keep stable across restarts. |
| `OPENFLOWS_DATABASE_URL` | Manager PostgreSQL connection URL; required in hosted mode. |
| `OPENFLOWS_GITHUB_API_BASE` | GitHub API origin; default `https://api.github.com`. |
| `OPENFLOWS_GITHUB_APP_ID` | Numeric GitHub App ID for installation JWTs. |
| `OPENFLOWS_GITHUB_APP_SLUG` | App slug for installation setup URLs. |
| `OPENFLOWS_GITHUB_CLIENT_ID` | GitHub OAuth client ID; required in hosted mode. |
| `OPENFLOWS_GITHUB_CLIENT_SECRET_REF` | Provider reference for the GitHub OAuth client secret; required in hosted mode. |
| `OPENFLOWS_GITHUB_PRIVATE_KEY_REF` | Provider reference for the GitHub App private key; required in hosted mode. |
| `OPENFLOWS_GITHUB_TEMPLATE_REPOSITORY` | `owner/repo` containing release assets; required for `github` release source. |
| `OPENFLOWS_GITHUB_TEMPLATE_TAG` | Immutable release tag; required for `github` release source. Mutable branch names and `latest` are rejected. |
| `OPENFLOWS_GITHUB_TEMPLATE_TOKEN_REF` | Optional provider reference for private release assets. |
| `OPENFLOWS_GITHUB_WEBHOOK_BODY_LIMIT` | Maximum GitHub webhook body bytes; default 2 MiB; invalid or sub-1024 values fall back to default. |
| `OPENFLOWS_GITHUB_WEBHOOK_SECRET_REF` | Provider reference for the GitHub webhook signing secret; required in hosted mode. |
| `OPENFLOWS_HOOK_URL` | Absolute HTTP(S) Coder chat hook URL ending in `/api/v1/hooks/coder/chat`; derived from runtime Manager URL when absent. |
| `OPENFLOWS_MANAGER_ADDR` | Manager listen address; default `127.0.0.1:3002`. |
| `OPENFLOWS_MODE` | `local` (default) or `hosted`. |
| `OPENFLOWS_PROVISIONER_BACKEND` | Provisioner adapter; default `docker`. Hosted mode rejects the shared Docker backend. |
| `OPENFLOWS_PUBLIC_URL` | Public callback origin; HTTPS required except explicit loopback development. Required in hosted mode. |
| `OPENFLOWS_REDIS_ADMIN_URL` | Controller/admin Redis URL; required in hosted mode. |
| `OPENFLOWS_RELEASE_CACHE_DIR` | Verified release cache; default `.openflows/release-cache`. |
| `OPENFLOWS_RELEASE_MAX_DOWNLOAD_BYTES` | Release asset size ceiling; default 256 MiB, minimum 1024 bytes. |
| `OPENFLOWS_RELEASE_SOURCE` | `local` (default) or `github`; hosted release assets require a pinned tag and digest. |
| `OPENFLOWS_RELEASE_TIMEOUT_SECS` | Per-request release download timeout; default 30 seconds, minimum 1. |
| `OPENFLOWS_RUNTIME_MANAGER_URL` | HTTP(S) origin reachable by runtime clients; no path, credentials, query or fragment. |
| `OPENFLOWS_RUNTIME_REDIS_URL` | Runtime Redis URL; required in hosted mode. |
| `OPENFLOWS_SECRET_PROVIDER` | Defaults to `in-memory` in local mode; hosted mode requires `aws-secrets-manager` and `OPENFLOWS_AWS_SECRETS_PREFIX`. Filesystem is a local option. |
| `OPENFLOWS_TEMPLATE_MANIFEST_SHA256` | 64-character manifest SHA-256; required for `github` release source. |
| `OPENFLOWS_TENANT_MAX_PER_ORG` | Maximum active tenants per organization; default 2, positive integer. |
| `OPENFLOWS_TENANT_MAX_PROVISIONING_OPS` | Maximum concurrent provisioning operations per organization; default 1, positive integer. |
| `OPENFLOWS_TENANT_MAX_WORKERS` | Maximum workers per tenant in addition to Nexus; default 2, positive integer. |

Run `python3 scripts/check_manager_config_docs.py` when changing Manager
configuration. CI compares this table with named environment constants and
direct environment reads in `config.rs`. The check enforces key coverage;
reviewers must still check descriptions, defaults, required conditions and
examples against the implementation. For API changes, update the shared route
metadata and request/response schemas, then run the Manager OpenAPI tests
described in [the HTTP reference](../../architecture/openapi-reference.md).
