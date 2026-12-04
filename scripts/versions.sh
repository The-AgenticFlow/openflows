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

# running_image SERVICE: "<image reference> (<short image id>)", or "not running".
running_image() {
    local id
    id="$("${COMPOSE[@]}" ps -q "$1" 2>/dev/null | head -n1)"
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
    openflows-manager:local*) manager="$manager, built from this checkout" ;;
esac

coder_url="$(env_get CODER_URL)"
coder="not reachable"
if [ -n "$coder_url" ]; then
    v="$(curl -fs -m 4 "${coder_url%/}/api/v2/buildinfo" 2>/dev/null \
        | python3 -c 'import json,sys; print(json.load(sys.stdin).get("version",""))' 2>/dev/null || true)"
    [ -z "$v" ] || coder="$v"
fi

digest="$(env_get OPENFLOWS_WORKSPACE_IMAGE_DIGEST)"
case "$digest" in ""|sha256:0000000000*) digest="from the release manifest" ;; *) digest="${digest:0:19}..." ;; esac

printf 'OpenFlows versions\n'
printf '  %-16s %s\n' "Setup kit" "$kit"
printf '  %-16s %s\n' "Manager" "$manager"
printf '  %-16s %s\n' "Console" "$(running_image console)"
printf '  %-16s %s, image %s\n' "Coder" "$coder" "$(running_image coder)"
printf '  %-16s %s\n' "Template release" "$(env_get OPENFLOWS_RELEASE_NAME)"
printf '  %-16s %s\n' "Workspace image" "$digest"
