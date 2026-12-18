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

# An image you pinned in the env file (a tag or tag@digest of the same repository) is kept; one a kit wrote is replaced.
new_kit filepin
PINNED_FILE="ghcr.io/the-agenticflow/openflows-manager:1.9.0@sha256:$(printf 'c%.0s' $(seq 1 64))"
printf 'OPENFLOWS_MANAGER_IMAGE=%s\n' "$PINNED_FILE" >>"$WORK/filepin/.env.openflows"
run_up "$WORK/filepin" env || fail "file pin start failed"
grep -qF "OPENFLOWS_MANAGER_IMAGE=$PINNED_FILE" "$WORK/filepin/.env.openflows" || fail "an image pinned in the env file was overwritten"
printf 'OPENFLOWS_MANAGER_IMAGE=ghcr.io/the-agenticflow/openflows-manager:1.9.0\n' >>"$WORK/filepin/.env.openflows"
run_up "$WORK/filepin" env || fail "plain tag pin start failed"
grep -q '^OPENFLOWS_MANAGER_IMAGE=ghcr.io/the-agenticflow/openflows-manager:1.9.0$' "$WORK/filepin/.env.openflows" || fail "a plain tag pinned in the env file was overwritten"

# An image exported in the environment wins and is not written to the file.
new_kit override
PINNED="ghcr.io/the-agenticflow/openflows-manager:1.9.0@sha256:$(printf 'b%.0s' $(seq 1 64))"
run_up "$WORK/override" env OPENFLOWS_MANAGER_IMAGE="$PINNED" || fail "override start failed"
! grep -q '^OPENFLOWS_MANAGER_IMAGE=' "$WORK/override/.env.openflows" || fail "explicit image written to the env file"
grep -q "Manager $PINNED" "$WORK/out" || fail "explicit image not used"
# .env.openflows holds passwords: a rewrite must keep it private under a normal umask, and leave no copy.
new_kit private
chmod 600 "$WORK/private/.env.openflows"
(umask 022; run_up "$WORK/private" env) || fail "private start failed"
echo 1.11.0 >"$WORK/private/RELEASE_VERSION"
(umask 022; run_up "$WORK/private" env) || fail "private rerun failed"
[ "$(stat -c %a "$WORK/private/.env.openflows" 2>/dev/null || stat -f %Lp "$WORK/private/.env.openflows")" = 600 ] || fail "env file is no longer 0600"
[ -z "$(ls -A "$WORK/private" | grep 'env.openflows.[A-Za-z0-9]\{6\}$')" ] || fail "temporary copy left behind"

# The release's Console tag is saved so a later plain `docker compose up -d` keeps it; a tag you set is kept.
new_kit pin
echo 1.4.0 >"$WORK/pin/CONSOLE_VERSION"
run_up "$WORK/pin" env || fail "pin start failed"
grep -q '^CONSOLE_IMAGE_TAG=1.4.0$' "$WORK/pin/.env.openflows" || fail "Console tag not saved"
echo 1.5.0 >"$WORK/pin/CONSOLE_VERSION"
run_up "$WORK/pin" env || fail "pin switch failed"
grep -q '^CONSOLE_IMAGE_TAG=1.5.0$' "$WORK/pin/.env.openflows" || fail "kit's own earlier tag not replaced"
sed -i.bak 's/^CONSOLE_IMAGE_TAG=.*/CONSOLE_IMAGE_TAG=mine/' "$WORK/pin/.env.openflows"
echo 1.6.0 >"$WORK/pin/CONSOLE_VERSION"
run_up "$WORK/pin" env || fail "pin keep failed"
grep -q '^CONSOLE_IMAGE_TAG=mine$' "$WORK/pin/.env.openflows" || fail "a Console tag you set was overwritten"

# A manifest can supply the digests: an empty digest is allowed then, a placeholder never is.
new_kit manifest
sed -i.bak '/WORKSPACE_IMAGE_DIGEST/d' "$WORK/manifest/.env.openflows"
run_up "$WORK/manifest" env && fail "an empty digest without a manifest should stop"
echo 'OPENFLOWS_WORKSPACE_RUNTIME_MANIFEST=/run/openflows/secrets/runtime.json' >>"$WORK/manifest/.env.openflows"
run_up "$WORK/manifest" env || { cat "$WORK/out" >&2; fail "a manifest install should start without a digest"; }
echo 'OPENFLOWS_WORKSPACE_IMAGE_DIGEST=sha256:replace-with-your-image-digest' >>"$WORK/manifest/.env.openflows"
run_up "$WORK/manifest" env && fail "a placeholder digest should stop even with a manifest"

# From source, the Manager image is built before setup and doctor use it.
new_kit source
touch "$WORK/source/Dockerfile.manager"
run_up "$WORK/source" env || fail "source start failed"
[ "$(grep -n 'build manager' "$WORK/log" | head -1 | cut -d: -f1)" -lt "$(grep -n 'manager setup' "$WORK/log" | head -1 | cut -d: -f1)" ] || fail "Manager not built before setup"
echo 'up.sh kit tests passed'
