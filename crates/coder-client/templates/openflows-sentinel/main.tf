terraform {
  required_providers {
    coder = { source = "coder/coder", version = "~> 2.18.0" }
    docker = { source = "kreuzwerker/docker", version = "4.5.0" }
  }
}

variable "docker_network" {
  description = "Docker network shared by the control plane and tenant workspaces"
  type        = string
  default     = "openflows_default"
}

variable "connected_local" {
  description = "Use the OpenFlows team's GitHub App with local user authorization"
  type        = bool
  default     = false
}

variable "connected_local_broker_secret_host_path" {
  description = "Host path to the local Manager broker key; never the key value"
  type        = string
  default     = ""
}

variable "connected_local_manager_url" {
  description = "Local Manager URL reachable from Coder workspaces"
  type        = string
  default     = "http://openflows-local-manager:3002"
}

variable "connected_local_helper_host_path" {
  description = "Host path to the connected-local workspace credential helper"
  type        = string
  default     = ""
}

variable "workspace_image" {
  description = "STANDALONE TEMPLATE USE ONLY. A mutable release tag used when no workspace_image_digest parameter is set. Manager-provisioned workspaces never use it: Manager always passes workspace_image_repository plus a sha256 workspace_image_digest from the validated workspace-runtime release."
  type        = string
  default     = "ghcr.io/the-agenticflow/workspace-runtime-sentinel:v0.3.1"
}

variable "github_api_base" {
  description = "GitHub REST API origin, including any enterprise API path"
  type        = string
  default     = "https://api.github.com"
}

variable "github_git_base" {
  description = "Git transport origin used by the controller to provision repository checkouts"
  type        = string
  default     = "https://github.com"
}

variable "role" {
  type        = string
  default     = "sentinel"
  description = "Agent role name"
}

variable "ticket_id" {
  type        = string
  default     = ""
  description = "Ticket identifier"
}

variable "redis_url" {
  type    = string
  default = "redis://redis:6379"
}

variable "repo_url" {
  type        = string
  default     = ""
  description = "Git repository URL to clone into the workspace"
}

variable "tenant" {
  type        = string
  default     = ""
  description = "OpenFlows tenant identifier"
}

variable "coder_url" {
  type        = string
  default     = ""
  description = "Coder server URL for API calls"
}

variable "a2a_relay_addr" {
  type        = string
  default     = "openflows-nexus:3000"
  description = "Address of the nexus A2A relay (JSON-RPC verify transport, issue #143). Workspaces resolve the nexus container over the shared docker network by its service name."
}

# Optional development override: a host directory (normally .dev-binaries,
# filled by `make dev-sync`) whose OpenFlows programs and runtime scripts replace
# the image's. Releases never set it.
variable "dev_binary_host_path" {
  description = "Absolute host path to the .dev-binaries directory"
  type        = string
  default     = ""
}

# Workspace-level parameters (set per-workspace via Coder API rich_parameter_values).
# These coder_parameter data sources mirror the Terraform variables so Coder BOTH
# (a) makes them available as rich parameters at workspace creation time, AND
# (b) lets the startup script interpolate them for env-injection by Coder's agent.
data "coder_parameter" "role" {
  name        = "role"
  description = "Agent role name"
  default     = "sentinel"
  type        = "string"
}

data "coder_parameter" "ticket_id" {
  name        = "ticket_id"
  description = "Ticket identifier"
  default     = ""
  type        = "string"
}

data "coder_parameter" "redis_url" {
  name        = "redis_url"
  description = "Redis SharedStore URL"
  default     = "redis://redis:6379"
  type        = "string"
}

data "coder_parameter" "repo_url" {
  name        = "repo_url"
  description = "Git repository URL to clone into the workspace"
  default     = ""
  type        = "string"
}

data "coder_parameter" "tenant" {
  name        = "tenant"
  description = "OpenFlows tenant identifier"
  default     = ""
  type        = "string"
}

data "coder_parameter" "a2a_pair_token" {
  name        = "a2a_pair_token"
  description = "Pair-scoped token used by Sentinel/FORGE to authenticate A2A verification RPCs"
  default     = ""
  type        = "string"
  mutable     = false
}

data "coder_parameter" "coder_url" {
  name        = "coder_url"
  description = "Coder server URL for API calls"
  default     = ""
  type        = "string"
}

data "coder_parameter" "hosted" {
  name = "hosted"
  type = "bool"
  default = "false"
  mutable = false
}

data "coder_parameter" "runtime_secret_ref" {
  name = "runtime_secret_ref"
  type = "string"
  default = ""
  mutable = false
}

data "coder_parameter" "workspace_image_repository" {
  name        = "workspace_image_repository"
  description = "Release-pinned container repository for the Sentinel workspace image"
  default     = "ghcr.io/the-agenticflow/workspace-runtime-sentinel"
  type        = "string"
  mutable     = false
}

data "coder_parameter" "workspace_image_digest" {
  name        = "workspace_image_digest"
  description = "Release-pinned sha256 digest for the hosted workspace image"
  default     = ""
  type        = "string"
  mutable     = false
}

data "coder_parameter" "a2a_relay_addr" {
  name = "a2a_relay_addr"
  type = "string"
  default = "openflows-nexus:3000"
}

resource "coder_agent" "main" {
  os   = "linux"
  arch = "amd64"
  dir  = "/home/coder/workspace"

  startup_script = <<-EOT
    #!/bin/bash
    set -e

    # Shared startup from the workspace runtime (runtime/lib/bootstrap.sh in the
    # workspace image). A development copy mounted by `make dev-sync` replaces
    # the image's. The template and the runtime must agree on the runtime API.
    OF_RUNTIME_LIB=/opt/openflows/runtime/lib/bootstrap.sh
    [ ! -f /opt/openflows-dev/runtime/lib/bootstrap.sh ] || OF_RUNTIME_LIB=/opt/openflows-dev/runtime/lib/bootstrap.sh
    . "$OF_RUNTIME_LIB" || { echo "FATAL: cannot load the workspace runtime from $OF_RUNTIME_LIB" >&2; exit 1; }
    [ "$${OF_RUNTIME_API:-}" = 1 ] || { echo "FATAL: $OF_RUNTIME_LIB provides workspace runtime API '$${OF_RUNTIME_API:-none}' but this template needs 1; use the workspace image of the templates' release" >&2; exit 1; }
    OF_HOSTED="${data.coder_parameter.hosted.value}"
    OF_CONNECTED_LOCAL="${var.connected_local}"
    OF_RUNTIME_SECRET_REF="${data.coder_parameter.runtime_secret_ref.value}"

    # Role settings: the BASE role selects the role assets and Redis keys.
    OF_ROLE="sentinel"
    OF_REPO_URL="${data.coder_parameter.repo_url.value}"

    # Hosted assets must be installed from the pinned image, never fetched.
    if of_hosted && ! command -v openflows-runtime >/dev/null 2>&1; then
      echo "FATAL: hosted workspace without openflows-runtime: the pinned image must carry the role assets" >&2
      exit 1
    fi
    # SENTINEL reviews and never pushes: GitHub access is optional and it needs
    # no author identity.
    OF_GITHUB_ACCESS=optional
    OF_CHECKOUT=default

    # Ends with the readiness heartbeat the Manager waits for before creating a reviewer Chat.
    of_bootstrap_worker

    # Role environment. Hosted mode already loaded the tenant-scoped Redis URL from
    # the runtime secret; Coder parameters are not a secret channel. The role is
    # the BASE role: the controller reads heartbeats under the base-role key.
    if ! of_has_runtime_secret; then
      export REDIS_URL="${data.coder_parameter.redis_url.value}"
    fi
    export OPENFLOWS_TENANT="${data.coder_parameter.tenant.value}"
    export OPENFLOWS_TICKET="${data.coder_parameter.ticket_id.value}"
    export OPENFLOWS_ROLE="sentinel"
    export A2A_RELAY_ADDR="${data.coder_parameter.a2a_relay_addr.value}"
    export A2A_PAIR_TOKEN="${data.coder_parameter.a2a_pair_token.value}"
    export CODER_WORKSPACE_ID="${data.coder_workspace.me.id}"

    # Role command: the heartbeat daemon, the only Redis client in the workspace.
    nohup openflows-harness heartbeat start >/dev/null 2>&1 &
  EOT
}

resource "docker_volume" "workspace" {
  name = "openflows-${var.role}-${data.coder_workspace.me.id}"
}

# The release packager writes this immutable pin for externally supplied programs.
locals {
  program_pin   = "${path.module}/openflows-program-digest"
  program_image = fileexists(local.program_pin) ? "ghcr.io/the-agenticflow/openflows-workspace@${file(local.program_pin)}" : ""
}

resource "docker_volume" "programs" {
  count = local.program_image == "" ? 0 : 1
  name  = "openflows-programs-${data.coder_workspace.me.id}-${sha256(local.program_image)}"
}

# Docker copies the pinned image's directory into the empty volume before true runs.
resource "docker_container" "seed_programs" {
  count        = length(docker_volume.programs)
  name         = docker_volume.programs[count.index].name
  image        = local.program_image
  platform     = "linux/amd64"
  entrypoint   = ["/bin/true"]
  must_run     = false
  network_mode = "none"
  volumes {
    volume_name    = docker_volume.programs[count.index].name
    container_path = "/opt/openflows/programs"
  }
}

resource "docker_container" "workspace" {
  depends_on = [docker_container.seed_programs]
  dynamic "volumes" {
    for_each = docker_volume.programs
    content {
      volume_name    = volumes.value.name
      container_path = "/opt/openflows/programs"
      read_only      = true
    }
  }

  count = data.coder_workspace.me.start_count
  name  = "openflows-${var.role}-${data.coder_workspace.me.id}"
  image = data.coder_parameter.workspace_image_digest.value != "" ? "${data.coder_parameter.workspace_image_repository.value}@${data.coder_parameter.workspace_image_digest.value}" : var.workspace_image
  # The workspace image is published for linux/amd64 only; Docker emulates
  # it on Apple Silicon and other ARM64 hosts.
  platform = "linux/amd64"

  # Linux Docker has no built-in host.docker.internal. Map it to the host
  # gateway so workspaces can reach a Manager running on the Docker host
  # (Docker Desktop on macOS/Windows already provides this name).
  host {
    host = "host.docker.internal"
    ip   = "host-gateway"
  }

  volumes {
    container_path = "/home/coder/workspace"
    volume_name    = docker_volume.workspace.name
  }

  # Local mode only: the tenant golden repository seed that the Nexus workspace
  # keeps fresh, mounted read-only at a path DISTINCT from the role assets
  # (`$HOME/.openflows/artifacts`, installed from the pinned image) so the mount
  # can never shadow them. A hosted workspace mounts no shared storage and clones
  # with its own brokered credential.
  dynamic "volumes" {
    for_each = data.coder_parameter.hosted.value != "true" ? [1] : []
    content {
      container_path = "/home/coder/.openflows/golden"
      volume_name    = "openflows-golden-${data.coder_parameter.tenant.value}"
      read_only      = true
    }
  }

  # Optional development override (see variable "dev_binary_host_path").
  dynamic "volumes" {
    for_each = var.dev_binary_host_path != "" ? [1] : []
    content {
      container_path = "/opt/openflows-dev"
      host_path      = var.dev_binary_host_path
      read_only      = true
    }
  }

  dynamic "volumes" {
    for_each = data.coder_parameter.runtime_secret_ref.value != "" ? [1] : []
    content {
      container_path = "/run/openflows/runtime.json"
      host_path = data.coder_parameter.runtime_secret_ref.value
      read_only = true
    }
  }

  dynamic "volumes" {
    for_each = var.connected_local && var.connected_local_broker_secret_host_path != "" ? [1] : []
    content {
      container_path = "/run/openflows/local-broker-key"
      host_path      = var.connected_local_broker_secret_host_path
      read_only      = true
    }
  }

  dynamic "volumes" {
    for_each = var.connected_local && var.connected_local_helper_host_path != "" ? [1] : []
    content {
      container_path = "/opt/openflows/connected-local-github.py"
      host_path      = var.connected_local_helper_host_path
      read_only      = true
    }
  }

  env = concat([
    "GITHUB_API_BASE=${var.github_api_base}",
    "GITHUB_GIT_BASE=${var.github_git_base}",
    "OPENFLOWS_RUNTIME_CREDENTIAL_FILE=/run/openflows/runtime.json",
    "OPENFLOWS_LOCAL_MANAGER_URL=${var.connected_local_manager_url}",
    "OPENFLOWS_CONNECTED_LOCAL_REPOSITORY=${data.coder_parameter.repo_url.value}",
    "OPENFLOWS_GITHUB_API_TOKEN_FILE=/home/coder/.config/openflows/github-api-token",
    "OPENFLOWS_TENANT=${data.coder_parameter.tenant.value}",
    "OPENFLOWS_TICKET=${data.coder_parameter.ticket_id.value}",
    "OPENFLOWS_ROLE=sentinel",
    "A2A_RELAY_ADDR=${data.coder_parameter.a2a_relay_addr.value}",
    "A2A_PAIR_TOKEN=${data.coder_parameter.a2a_pair_token.value}",
    "CODER_WORKSPACE_ID=${data.coder_workspace.me.id}",
    "CODER_AGENT_TOKEN=${coder_agent.main.token}",
  ], data.coder_parameter.hosted.value == "true" ? [] : [
    "REDIS_URL=${data.coder_parameter.redis_url.value}",
  ])

  # egress allowlist: Coder control plane + github.com + Redis only
  # (enforced at network level; Redis is a documented exception per docs/governance.md)

  networks_advanced {
    name = var.docker_network
  }

  entrypoint = ["sh", "-c", replace(coder_agent.main.init_script, "/localhost|127\\.0\\.0\\.1/", "coder")]
}

data "coder_workspace" "me" {}
data "coder_workspace_owner" "me" {}
