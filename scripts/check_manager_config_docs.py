#!/usr/bin/env python3
"""Keep the Manager's operator environment reference aligned with config.rs."""

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
SOURCE = ROOT / "crates/openflows-manager/src/config.rs"
REFERENCE = ROOT / "docs/implementation/centralized-deployment/manager-config.md"


def config_keys(source: str) -> set[str]:
    # Environment constants are the Manager's centralized startup configuration.
    constants = re.findall(r'\bconst\s+\w+_ENV\s*:\s*&str\s*=\s*"([A-Z][A-Z0-9_]+)"', source)
    # Also catch direct reads that have not been lifted into a named constant.
    direct = re.findall(r'\bstd::env::var\(\s*"([A-Z][A-Z0-9_]+)"\s*\)', source)
    return set(constants + direct)


def reference_keys(reference: str) -> list[str]:
    return re.findall(r'^\| `([A-Z][A-Z0-9_]+)` \|', reference, re.MULTILINE)


def main() -> int:
    source = config_keys(SOURCE.read_text())
    rows = reference_keys(REFERENCE.read_text())
    documented = set(rows)
    missing = sorted(source - documented)
    stale = sorted(documented - source)
    duplicates = sorted(key for key in documented if rows.count(key) > 1)
    for label, keys in (("Missing", missing), ("Stale", stale), ("Duplicate", duplicates)):
        if keys:
            print(f"{label} Manager config documentation: {', '.join(keys)}", file=sys.stderr)
    if missing or stale or duplicates:
        print(f"Update {REFERENCE.relative_to(ROOT)} alongside {SOURCE.relative_to(ROOT)}.", file=sys.stderr)
        return 1
    print(f"Manager config reference matches {len(source)} environment keys.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
