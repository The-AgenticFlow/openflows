#!/usr/bin/env bash
# Exercise the Docker and Kubernetes startup prefixes through the bootstrap call.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
templates="${TEMPLATES_DIR:-$root/crates/coder-client/templates}"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/bin"

cat >"$scratch/bootstrap.sh" <<'STUB'
OF_RUNTIME_API=1
of_hosted() { [ "${OF_HOSTED:-false}" = true ]; }
bootstrap_stub() {
    if command -v openflows-runtime >/dev/null 2>&1; then
        OPENFLOWS_ROLE="$1" openflows-runtime install
    elif of_hosted; then
        printf 'legacy hosted bootstrap reached\n'
    fi
    printf 'bootstrap complete\n'
}
of_bootstrap_controller() { bootstrap_stub nexus; }
of_bootstrap_worker() { bootstrap_stub "$OF_ROLE"; }
STUB

render_startup() {
    # Substitute only template placeholders in the prefix, then stop after
    # its real bootstrap call. No Coder deployment or network is needed.
    python3 - "$1" "$2" "$3" "$scratch/bootstrap.sh" <<'PY'
from pathlib import Path
import re
import sys

template, hosted, role, bootstrap = sys.argv[1:]
source = Path(template).read_text().split("startup_script = <<-EOT\n", 1)[1]
startup = re.search(r"(?ms)\A.*?^[ \t]+of_bootstrap_(?:worker|controller)[^\n]*", source).group()
startup = startup.replace("/opt/openflows/runtime/lib/bootstrap.sh", bootstrap)
startup = startup.replace("/opt/openflows-dev/runtime/lib/bootstrap.sh", bootstrap + ".absent")
startup = startup.replace("${data.coder_parameter.hosted.value}", hosted)
startup = startup.replace("${data.coder_parameter.role.value}", role)
startup = startup.replace("${local.role}", role)
startup = re.sub(r"\$\{(?:data\.coder_parameter\.\w+\.value|var\.\w+|local\.\w+)\}", "", startup)
print(startup.replace("$${", "${"))
PY
}

run_startup() {
    render_startup "$@" >"$scratch/startup.sh" || return
    PATH="$scratch/bin" BASH_ENV=/dev/null /bin/bash "$scratch/startup.sh"
}

roles=(nexus forge sentinel vessel lore)
for backend in '' kubernetes/; do
    for role in "${roles[@]}"; do
        template="$templates/${backend}openflows-$role/main.tf"
        if run_startup "$template" true "$role" >"$scratch/out" 2>"$scratch/log"; then
            echo "$template: hosted startup accepted an image without the asset installer" >&2
            exit 1
        fi
        if ! grep -Fq 'FATAL: hosted workspace without openflows-runtime' "$scratch/log" ||
            [ -s "$scratch/out" ]; then
            cat "$scratch/log" >&2
            exit 1
        fi
        if [ -z "$backend" ]; then
            test "$(run_startup "$template" false "$role")" = 'bootstrap complete'
        fi
    done
done

cat >"$scratch/bin/openflows-runtime" <<'STUB'
#!/bin/bash
[ "$#" = 1 ] && [ "$1" = install ] || exit 90
printf 'image install: %s\n' "$OPENFLOWS_ROLE"
STUB
chmod +x "$scratch/bin/openflows-runtime"

for backend in '' kubernetes/; do
    for role in "${roles[@]}"; do
        template="$templates/${backend}openflows-$role/main.tf"
        test "$(run_startup "$template" true "$role")" = "$(printf 'image install: %s\nbootstrap complete' "$role")"
    done
done

echo "All ten hosted templates require the image asset installer; standalone Docker remains compatible."
