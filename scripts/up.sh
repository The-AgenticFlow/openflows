#!/usr/bin/env bash
# One command to start the whole local control plane: Coder, the databases,
# Redis, the runtime relay, the Manager and the Console.
#
#   ./scripts/up.sh           start (or update) everything
#   ./scripts/up.sh --pull    also fetch a newer Console image first
#
# In a release setup kit (no source) it runs the release's Manager image and the Console tag
# pinned in CONSOLE_VERSION instead of building the Manager.
#
# This wraps `docker compose -f deployment.compose.yml up -d` and does the host
# preparation that command cannot do on its own: it detects the user and
# Docker group ids the Manager container must run as, creates the provisioner
# credential directory (so Docker does not create it as root), and checks that
# .env.openflows points Coder and the workspaces at the Compose Manager. It
# then waits until the Manager and the Console answer and prints their URLs.
#
# The Manager runs in Compose (http://manager:3002), so no host Manager, host
# port or firewall rule is involved. An install first set up with a Manager run
# on the host (`cargo run ... serve`) saved CODER_URL=http://localhost:7080;
# this script stops with the exact fix instead of editing saved state.
#
# Prerequisites it does not create: .env.openflows (copy .env.openflows.example
# and fill it in) and the secret files described in the operator runbook.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="${ROOT}/.env.openflows"
COMPOSE=(docker compose --env-file "$ENV_FILE" -f "${ROOT}/deployment.compose.yml")

die() { printf 'error: %s\n' "$1" >&2; [ -z "${2:-}" ] || printf '%s\n' "$2" >&2; exit 1; }
# The value Compose would read from the env file: the last assignment, without surrounding quotes.
env_get() {
    grep -E "^$1=" "$ENV_FILE" 2>/dev/null | tail -n1 | cut -d= -f2- \
        | sed -E "s/^\"(.*)\"\$/\\1/; s/^'(.*)'\$/\\1/" || true
}
env_set() { # env_set KEY VALUE: replace the line or append. No `sed -i`: its flags differ between GNU and macOS.
    if grep -qE "^$1=" "$ENV_FILE"; then
        # mktemp creates the file 0600: .env.openflows holds passwords, so the copy must not be readable
        # by others whatever the caller's umask is.
        local tmp; tmp="$(mktemp "${ENV_FILE}.XXXXXX")" || return 1
        # ENVIRON, not `awk -v`, so backslashes and `#` in the value are kept as they are.
        ENV_SET_KEY="$1" ENV_SET_VALUE="$2" awk 'BEGIN { k = ENVIRON["ENV_SET_KEY"] "="; v = ENVIRON["ENV_SET_VALUE"] }
            index($0, k) == 1 { print k v; next } { print }' "$ENV_FILE" >"$tmp" \
            && cat "$tmp" >"$ENV_FILE"   # cat keeps the file's mode and owner
        rm -f "$tmp"
    else
        printf '%s=%s\n' "$1" "$2" >>"$ENV_FILE"
    fi
}

PULL=0
for arg in "$@"; do
    case "$arg" in
        --pull) PULL=1 ;;
        -h|--help) sed -n '2,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) die "Unknown option: $arg" ;;
    esac
done

command -v docker >/dev/null 2>&1 || die "docker is not installed."
docker compose version >/dev/null 2>&1 || die "docker compose v2 is not installed."
[ -f "$ENV_FILE" ] || die ".env.openflows is missing." \
    "Copy .env.openflows.example to .env.openflows, fill it in and create the secrets (operator-local-runbook.md, steps 1-2)."

# The compose file mounts these two secret files individually; Docker fails with an unhelpful "bind
# source path does not exist" if they are missing. The other secrets (GitHub App key and so on) are
# read by the Manager from the mounted directory under names the *_REF settings can change, so they
# are not checked here. An install made with ./scripts/setup.sh keeps its secrets elsewhere and runs a
# different Manager (openflows-local-manager), so it must not use this script.
SECRET_DIR="${OPENFLOWS_SECRET_DIR:-$(env_get OPENFLOWS_SECRET_DIR)}"; SECRET_DIR="${SECRET_DIR:-.openflows/secrets}"
case "$SECRET_DIR" in /*) ;; *) SECRET_DIR="${ROOT}/${SECRET_DIR}" ;; esac
missing=()
for f in coder-hook-secret coder-github-client-secret; do
    [ -f "${SECRET_DIR}/${f}" ] || missing+=("$f")
done
if [ "${#missing[@]}" -gt 0 ]; then
    die "Missing secret file(s) in ${SECRET_DIR}: ${missing[*]}" \
"This script is for the operator setup (operator-local-runbook.md, steps 1-2), which creates these files.
If you installed with ./scripts/setup.sh, your stack is different: do not run this script."
fi

# Checked before anything is changed, so a host-Manager install is left untouched.
# An install set up with a host Manager saved a different CODER_URL; the Manager refuses to start until they match.
if [ -f "${SECRET_DIR}/deployment.json" ]; then
    saved="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("coder_url",""))' "${SECRET_DIR}/deployment.json")"
    [ "$saved" = "http://coder:7080" ] || die "Setup was saved for a host Manager (coder_url=${saved})." \
"Either keep running the Manager on the host, or switch this install to Compose by changing
coder_url in ${SECRET_DIR}/deployment.json to http://coder:7080 (back the file up first)."
fi

# With the local release source the Manager reads the workspace image digest from here. The example file
# holds a placeholder, and the Manager restarts forever when a set value is not a real digest. An empty
# value is fine when a manifest supplies the digests (OPENFLOWS_WORKSPACE_RUNTIME_MANIFEST or
# OPENFLOWS_TEMPLATE_MANIFEST), which the Manager reads from the same file.
if [ "$(env_get OPENFLOWS_RELEASE_SOURCE)" != github ]; then
    digest="$(env_get OPENFLOWS_WORKSPACE_IMAGE_DIGEST)"
    manifest="${OPENFLOWS_WORKSPACE_RUNTIME_MANIFEST:-$(env_get OPENFLOWS_WORKSPACE_RUNTIME_MANIFEST)}${OPENFLOWS_TEMPLATE_MANIFEST:-$(env_get OPENFLOWS_TEMPLATE_MANIFEST)}"
    if [ -n "$digest" ] || [ -z "$manifest" ]; then
        printf '%s' "$digest" | grep -qE '^sha256:[0-9a-f]{64}$' || die "OPENFLOWS_WORKSPACE_IMAGE_DIGEST in .env.openflows is not a real digest (${digest:-empty})." \
"Use the workspace image digest listed under \"Docker images\" in the release notes of the version you run:
OPENFLOWS_WORKSPACE_IMAGE_DIGEST=sha256:<64 hexadecimal characters>
If a release manifest supplies the digests, set OPENFLOWS_WORKSPACE_RUNTIME_MANIFEST and leave this empty."
    fi
fi

# The Manager container runs as the user who owns the secret files and needs
# the Docker group to create tenant containers. Set these in .env.openflows to override.
[ -n "${OPENFLOWS_MANAGER_UID:-$(env_get OPENFLOWS_MANAGER_UID)}" ] || env_set OPENFLOWS_MANAGER_UID "$(id -u)"
[ -n "${OPENFLOWS_MANAGER_GID:-$(env_get OPENFLOWS_MANAGER_GID)}" ] || env_set OPENFLOWS_MANAGER_GID "$(id -g)"
if [ -z "${DOCKER_GID:-$(env_get DOCKER_GID)}" ]; then
    env_set DOCKER_GID "$(stat -c %g /var/run/docker.sock 2>/dev/null || stat -f %g /var/run/docker.sock 2>/dev/null || echo 999)"
fi

# Same absolute path on the host and in the container: the host Docker daemon bind-mounts it into tenants.
PROV_DIR="${OPENFLOWS_PROVISIONER_SECRET_DIR:-$(env_get OPENFLOWS_PROVISIONER_SECRET_DIR)}"
[ -n "$PROV_DIR" ] || { PROV_DIR="${ROOT}/.local/provisioners"; env_set OPENFLOWS_PROVISIONER_SECRET_DIR "$PROV_DIR"; }
mkdir -p "$PROV_DIR"

# Coder and the workspaces reach the Compose Manager by service name. Plain HTTP needs the insecure-hook flag.
if ! grep -q "^OPENFLOWS_HOOK_URL=http://manager:3002/" "$ENV_FILE" \
    || [ "$(env_get OPENFLOWS_RUNTIME_MANAGER_URL)" != "http://manager:3002" ]; then
    cp -p "$ENV_FILE" "${ENV_FILE}.bak"
    env_set OPENFLOWS_HOOK_URL "http://manager:3002/api/v1/hooks/coder/chat"
    env_set OPENFLOWS_RUNTIME_MANAGER_URL "http://manager:3002"
    env_set CODER_CHAT_HOOK_ALLOW_INSECURE "true"
    printf 'Pointed the Coder hook and runtime URLs at the Compose Manager (backup: .env.openflows.bak).\n'
fi

# A Console started separately by ./scripts/console.sh holds port 3000; Compose runs its own.
docker rm -f openflows-console >/dev/null 2>&1 || true

# From a release setup kit there is no source to build: run the release's own images, with the
# Console tag the release pinned. A value already in the environment or .env.openflows wins.
BUILD=(--build)
if [ ! -f "${ROOT}/Dockerfile.manager" ]; then
    release="$(tr -d '[:space:]' < "${ROOT}/RELEASE_VERSION" 2>/dev/null || true)"
    [ -n "$release" ] || die "No Dockerfile.manager and no RELEASE_VERSION: this is neither a checkout nor a setup kit."
    # Saved in .env.openflows so later `docker compose run manager ...` commands use the same image.
    # An image exported in the environment always wins and is never written to the file.
    # OPENFLOWS_KIT_MANAGER_IMAGE remembers what the last kit wrote: that value is replaced on a version
    # switch, while any other saved value (a tag or tag@digest you pinned yourself) is kept.
    if [ -z "${OPENFLOWS_MANAGER_IMAGE:-}" ]; then
        kit_image="ghcr.io/the-agenticflow/openflows-manager:${release}"
        saved_image="$(env_get OPENFLOWS_MANAGER_IMAGE)"
        if [ -z "$saved_image" ] || [ "$saved_image" = "$(env_get OPENFLOWS_KIT_MANAGER_IMAGE)" ]; then
            env_set OPENFLOWS_MANAGER_IMAGE "$kit_image"
            env_set OPENFLOWS_KIT_MANAGER_IMAGE "$kit_image"
        fi
    fi
    # The Console tag is saved the same way, so a later plain `docker compose up -d` keeps the pin. An
    # exported CONSOLE_IMAGE_TAG wins and is not saved. OPENFLOWS_KIT_CONSOLE_TAG remembers what the last
    # kit wrote, so that value is replaced on a version switch and a tag you set yourself is kept.
    if [ -z "${CONSOLE_IMAGE_TAG:-}" ] && [ -s "${ROOT}/CONSOLE_VERSION" ]; then
        kit_tag="$(tr -d '[:space:]' < "${ROOT}/CONSOLE_VERSION")"
        saved_tag="$(env_get CONSOLE_IMAGE_TAG)"
        if [ -z "$saved_tag" ] || [ "$saved_tag" = "$(env_get OPENFLOWS_KIT_CONSOLE_TAG)" ]; then
            env_set CONSOLE_IMAGE_TAG "$kit_tag"
            env_set OPENFLOWS_KIT_CONSOLE_TAG "$kit_tag"
        fi
    fi
    BUILD=()
    PULL=1
    printf 'Release %s: Manager %s, Console tag %s.\n' "$release" \
        "${OPENFLOWS_MANAGER_IMAGE:-$(env_get OPENFLOWS_MANAGER_IMAGE)}" "${CONSOLE_IMAGE_TAG:-$(env_get CONSOLE_IMAGE_TAG)}"
fi

if [ "$PULL" = 1 ]; then
    if [ "${#BUILD[@]}" -eq 0 ]; then "${COMPOSE[@]}" pull --ignore-pull-failures manager console; else "${COMPOSE[@]}" pull console; fi
fi
# A fresh install has no master key yet, so the Manager cannot start until setup has run. Start
# what setup needs, run setup and doctor, then start everything. Setup writes the master key before it
# has finished (a bad hook secret fails it later), so the key does not prove it completed: a marker,
# written only after setup and doctor both pass, does. Setup is idempotent, so an install made
# before the marker existed simply runs it once more.
SETUP_DONE="${SECRET_DIR}/.up-setup-complete"
if [ ! -f "$SETUP_DONE" ]; then
    printf 'First start: running one-time setup.\n'
    if [ "${#BUILD[@]}" -eq 0 ]; then
        "${COMPOSE[@]}" up -d coder openflows-db redis
    else
        # Setup and doctor run in the Manager image, so build it first: an older openflows-manager:local
        # left from another checkout would otherwise do the setup and the checks.
        "${COMPOSE[@]}" build manager
        "${COMPOSE[@]}" up -d "${BUILD[@]}" coder openflows-db redis
    fi
    coder_url="$(env_get CODER_URL)"
    printf 'Waiting for Coder'
    for _ in $(seq 1 90); do
        curl -fs -m 3 "${coder_url%/}/api/v2/buildinfo" >/dev/null 2>&1 && break
        printf '.'; sleep 2
    done
    printf '\n'
    "${COMPOSE[@]}" run --rm manager setup || die "Manager setup failed." "Fix the error above, then run ./scripts/up.sh again."
    "${COMPOSE[@]}" run --rm manager doctor || die "Manager doctor found problems." "Fix them, then run ./scripts/up.sh again."
    : >"$SETUP_DONE"
fi

# Bash 3.2 (macOS) fails on the expansion of an empty array under set -u, so branch on its length.
if [ "${#BUILD[@]}" -eq 0 ]; then "${COMPOSE[@]}" up -d; else "${COMPOSE[@]}" up -d "${BUILD[@]}"; fi

printf 'Waiting for the Manager'
for _ in $(seq 1 90); do
    curl -fs -m 3 http://127.0.0.1:3002/ready >/dev/null 2>&1 && break
    printf '.'; sleep 2
done
printf '\n'
curl -fs -m 3 http://127.0.0.1:3002/ready >/dev/null 2>&1 \
    || die "The Manager did not become ready." "Check: ${COMPOSE[*]} logs manager"
for _ in $(seq 1 30); do
    curl -fs -m 3 -o /dev/null http://127.0.0.1:3000/login >/dev/null 2>&1 && break
    sleep 1
done
curl -fs -m 5 -o /dev/null http://127.0.0.1:3000/login \
    || die "The Console did not answer." "Check: ${COMPOSE[*]} logs console"

cat <<EOF

Everything is running.
  Console   http://127.0.0.1:3000
  Manager   http://127.0.0.1:3002
  Coder     $(env_get CODER_URL)
EOF

"${ROOT}/scripts/versions.sh" || true
