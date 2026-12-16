#!/usr/bin/env bash
# Show which version of each part of the operator stack is running.
#
#   ./scripts/versions.sh
#
# Reads the running containers, so it reports what is really running, not what the
# files say. ./scripts/up.sh prints it when the stack is up.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="${ROOT}/.env.openflows"
COMPOSE=(docker compose --env-file "$ENV_FILE" -f "${ROOT}/deployment.compose.yml")

env_get() {
    grep -E "^$1=" "$ENV_FILE" 2>/dev/null | tail -n1 | cut -d= -f2- \
        | sed -E "s/^\"(.*)\"\$/\\1/; s/^'(.*)'\$/\\1/" || true
}

# service_id SERVICE: the running container of a Compose service. For the Console it also finds the
# standalone openflows-console container that ./scripts/console.sh starts in its place.
service_id() {
    local id
    id="$("${COMPOSE[@]}" ps -q "$1" 2>/dev/null | head -n1)"
    if [ -z "$id" ] && [ "$1" = console ]; then
        id="$(docker ps -q --filter name='^/openflows-console$' 2>/dev/null | head -n1)"
    fi
    printf '%s' "$id"
}

# running_image SERVICE: "<image reference> (<short image id>)", or "not running".
running_image() {
    local id
    id="$(service_id "$1")"
    [ -n "$id" ] || { printf 'not running'; return; }
    docker inspect --format '{{.Config.Image}} ({{slice (index (split .Image ":") 1) 0 12}})' "$id" 2>/dev/null \
        || printf 'unknown'
}

kit="source checkout"
if [ -f "${ROOT}/RELEASE_VERSION" ]; then
    kit="release $(tr -d '[:space:]' < "${ROOT}/RELEASE_VERSION")"
elif command -v git >/dev/null 2>&1 && git -C "$ROOT" rev-parse --short HEAD >/dev/null 2>&1; then
    kit="source checkout, git $(git -C "$ROOT" rev-parse --short HEAD) on $(git -C "$ROOT" branch --show-current)"
fi

manager="$(running_image manager)"
case "$manager" in
    openflows-manager:local*) manager="$manager, built locally" ;;
esac

coder_url="$(env_get CODER_URL)"
coder="not reachable"
if [ -n "$coder_url" ]; then
    v="$(curl -fs -m 4 "${coder_url%/}/api/v2/buildinfo" 2>/dev/null \
        | python3 -c 'import json,sys; print(json.load(sys.stdin).get("version",""))' 2>/dev/null || true)"
    [ -z "$v" ] || coder="$v"
fi

# The template release and the workspace image come from the Manager's own environment, which it read
# when it started. The .env.openflows file may have been edited since, so it is not used here.
manager_id="$(service_id manager)"
manager_env() { # manager_env KEY: the value in the running Manager's environment
    docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$manager_id" 2>/dev/null \
        | sed -n "s/^$1=//p" | tail -n1
}
if [ -n "$manager_id" ]; then
    release_name="$(manager_env OPENFLOWS_RELEASE_NAME)"; release_name="${release_name:-not set}"
    digest="$(manager_env OPENFLOWS_WORKSPACE_IMAGE_DIGEST)"
    if [ -n "$(manager_env OPENFLOWS_WORKSPACE_RUNTIME_MANIFEST)" ]; then digest="from the runtime manifest"
    elif [ "$(manager_env OPENFLOWS_RELEASE_SOURCE)" = github ]; then digest="from the GitHub release"
    elif [ -n "$digest" ]; then digest="${digest:0:19}..."
    else digest="from the release manifest"; fi
else
    release_name="Manager not running"; digest="Manager not running"
fi

printf 'OpenFlows versions\n'
printf '  %-16s %s\n' "Setup kit" "$kit"
printf '  %-16s %s\n' "Manager" "$manager"
printf '  %-16s %s\n' "Console" "$(running_image console)"
printf '  %-16s %s, image %s\n' "Coder" "$coder" "$(running_image coder)"
printf '  %-16s %s\n' "Template release" "$release_name"
printf '  %-16s %s\n' "Workspace image" "$digest"
