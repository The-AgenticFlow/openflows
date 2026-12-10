# OpenFlows operator guide

For a local install, follow the [quick start](quick_start.md). The local
Manager handles the shared OpenFlows App, GitHub user authorization, Coder
workspaces, and tenant operations. Operators do not configure Coder GitHub
external auth or distribute an App private key to local contributors.

For hosted deployments, follow the
[operator deployment guide](docs/implementation/centralized-deployment/operator-deployment.md)
and the [production runbook](docs/implementation/centralized-deployment/operator-production-runbook.md).
The hosted Manager owns App installation credentials and brokers scoped
installation tokens to runtimes. Hosted provisioning and local device
authorization are separate Manager flows.

## Monitor

Use the Manager console for organization, tenant, workspace, and operation
status. Check Coder workspace build logs for agent startup failures. A
healthy worker registers with the Manager, obtains its GitHub credential,
and sends a readiness heartbeat.

See the [token guide](token_guide.md) for local credential handling and the
[Manager runtime architecture](docs/architecture/manager-hosted-runtime-architecture.md)
for the hosted credential contract.

## Choose what agents work on

Agents start new work only on GitHub issues in the tenant's backlog that are
marked ready. Opening an issue on GitHub does not hand it to an agent. Use the
backlog API (`/api/v1/organizations/{org}/tenants/{tenant}/backlog`, see the
[API reference](docs/architecture/openapi-reference.md)) to add issues, mark
them ready or paused, and order them. Pull requests, reviews and merges stay
on GitHub, and the backlog reflects their state.

Tenants created before the backlog existed keep their in-flight work: on its
first sync after the upgrade, the tenant's controller adopts every ticket it
was already working on. Issues it had only discovered are not adopted; add
them to the backlog to have agents pick them up. A controller without a
Manager uses a GitHub label instead: label an issue `openflows:ready` (or the
value of `OPENFLOWS_BACKLOG_LABEL`) to make it eligible.

See the [backlog design](docs/architecture/internal-backlog-design.md) for
claims, recovery, and how removal affects work already in progress.
