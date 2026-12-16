#!/usr/bin/env bash
# scripts/up.sh from a release setup kit, with docker and curl stubbed: reruns, a failed first
# setup, and an explicit Manager image. Run it under macOS's /bin/bash 3.2 as well when changing up.sh.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
DIGEST="sha256:$(printf 'a%.0s' $(seq 1 64))"
fail() { echo "FAIL: $1" >&2; exit 1; }

mkdir -p "$WORK/bin"
cat >"$WORK/bin/docker" <<'STUB'
#!/usr/bin/env bash
echo "docker $*" >>"$STUB_LOG"
case "$*" in
    *"manager setup"*) [ -z "${STUB_SETUP_FAIL:-}" ] || exit 1 ;;
esac
exit 0
STUB
printf '#!/usr/bin/env bash\nexit 0\n' >"$WORK/bin/curl"
chmod +x "$WORK/bin/docker" "$WORK/bin/curl"

new_kit() { # new_kit NAME: an extracted kit with a filled-in env file
    local kit="$WORK/$1"
    mkdir -p "$kit/scripts" "$kit/.openflows/secrets"
    cp "$REPO_ROOT/scripts/up.sh" "$kit/scripts/"
    printf '#!/usr/bin/env bash\nexit 0\n' >"$kit/scripts/versions.sh"
    chmod +x "$kit/scripts/"*.sh
    : >"$kit/deployment.compose.yml"
    echo 1.10.0 >"$kit/RELEASE_VERSION"; echo develop >"$kit/CONSOLE_VERSION"
    printf 'x' >"$kit/.openflows/secrets/coder-hook-secret"
    printf 'x' >"$kit/.openflows/secrets/coder-github-client-secret"
    printf 'OPENFLOWS_WORKSPACE_IMAGE_DIGEST=%s\nCODER_URL=http://localhost:7080\n' "$DIGEST" >"$kit/.env.openflows"
    : >"$WORK/log"
}
run_up() { (cd "$1" && env PATH="$WORK/bin:$PATH" STUB_LOG="$WORK/log" "${@:2}" bash scripts/up.sh >"$WORK/out" 2>&1); }

# A rerun against an env file the first run already filled in (this broke on macOS's sed -i).
new_kit rerun
run_up "$WORK/rerun" env || { cat "$WORK/out" >&2; fail "first start failed"; }
run_up "$WORK/rerun" env || { cat "$WORK/out" >&2; fail "second start failed"; }
grep -q '^OPENFLOWS_MANAGER_IMAGE=ghcr.io/the-agenticflow/openflows-manager:1.10.0$' "$WORK/rerun/.env.openflows" || fail "kit image not saved"
echo 1.11.0 >"$WORK/rerun/RELEASE_VERSION"; : >"$WORK/log"
run_up "$WORK/rerun" env || fail "version switch failed"
[ "$(grep -c '^OPENFLOWS_MANAGER_IMAGE=' "$WORK/rerun/.env.openflows")" = 1 ] || fail "image line duplicated"
grep -q ':1.11.0$' <(grep '^OPENFLOWS_MANAGER_IMAGE=' "$WORK/rerun/.env.openflows") || fail "image not updated on switch"
[ "$(grep -c 'manager setup' "$WORK/log")" = 0 ] || fail "setup ran again after it completed"

# A failed first setup is retried, not skipped because a master key exists.
new_kit retry
printf 'key' >"$WORK/retry/.openflows/secrets/master-key"
run_up "$WORK/retry" env STUB_SETUP_FAIL=1 && fail "a failing setup should stop up.sh"
[ ! -e "$WORK/retry/.openflows/secrets/.up-setup-complete" ] || fail "marker written after a failed setup"
: >"$WORK/log"
run_up "$WORK/retry" env || { cat "$WORK/out" >&2; fail "retry failed"; }
grep -q 'manager setup' "$WORK/log" || fail "setup not retried"
grep -q 'manager doctor' "$WORK/log" || fail "doctor not retried"
[ -e "$WORK/retry/.openflows/secrets/.up-setup-complete" ] || fail "marker missing after success"

# An image exported in the environment wins and is not written to the file.
new_kit override
PINNED="ghcr.io/the-agenticflow/openflows-manager:1.9.0@sha256:$(printf 'b%.0s' $(seq 1 64))"
run_up "$WORK/override" env OPENFLOWS_MANAGER_IMAGE="$PINNED" || fail "override start failed"
! grep -q '^OPENFLOWS_MANAGER_IMAGE=' "$WORK/override/.env.openflows" || fail "explicit image written to the env file"
grep -q "Manager $PINNED" "$WORK/out" || fail "explicit image not used"
echo 'up.sh kit tests passed'
