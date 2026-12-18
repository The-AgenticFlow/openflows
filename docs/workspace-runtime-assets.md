# Workspace runtime asset ownership

The pinned workspace-runtime image is the only writer of static role personas,
skills, commands, standards, and default MCP configuration. It installs them
during startup before the workspace is reported ready. OpenFlows does not embed
or copy a compatibility set of these files. The Provisioner checks the runtime
installation and fails provisioning if its required persona signal or registry
skills are missing.

| Deployment path | Static role asset writer | OpenFlows Provisioner behavior |
| --- | --- | --- |
| Hosted Docker or Kubernetes | Pinned workspace-runtime image and bootstrap | Verifies runtime assets; never copies static role files. |
| Local workspace using a runtime image | Same pinned runtime image and bootstrap | Same verification; never copies static role files. |

Nexus controller startup must install the selected runtime assets after a
successful repository checkout and before normal operation. The runtime release
must include that bootstrap behavior for hosted controller workspaces.

OpenFlows retains dynamic workspace configuration. The Provisioner can merge
registry-provided MCP servers into `.mcp.json`: existing entries win name collisions, and invalid
existing JSON fails provisioning instead of being replaced. Runtime bootstrap
installs the default MCP file only when the workspace does not already have one.

The `.agents/.openflows-runtime-assets` marker records completion for newer
runtime releases. Earlier pinned versions may write the persona to
`/home/coder/AGENTS.md` or the workspace root; OpenFlows recognizes these
existing runtime outputs for verification but does not use them to authorize
copying fallback assets.

## Upgrade and rollback

Hosted workspaces remain pinned to the runtime manifest digest recorded by their
template release. To roll back, restore the prior template release and runtime
image digest together, then start a fresh workspace and confirm installed asset
hashes. Existing workspace disks are not rewritten by changing a release pin;
their startup runs the image version already attached to that workspace. Live
Docker and Kubernetes startup and rollback evidence is tracked with the
workspace-runtime release validation record.
