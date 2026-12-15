#!/usr/bin/env bash
# Size-budget guardrail (docs/kernel/L1-kernel §7, assertion `size-budgets`).
# Fails if a crate in tools/size-budgets.toml has more non-blank, non-comment
# lines (a comment line starts with `//`) in `.rs` files under `src/` than its
# `max-lines`. Raising a budget is an explicit, reviewed change.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
budgets="${1:-$root/tools/size-budgets.toml}"

python3 -I - "$root" "$budgets" <<'PY'
import os
import sys
import tomllib

root, budgets_path = sys.argv[1], sys.argv[2]
with open(budgets_path, "rb") as handle:
    crates = tomllib.load(handle)["crates"]

def count(src):
    total = 0
    for directory, _, files in os.walk(src):
        for name in files:
            if not name.endswith(".rs"):
                continue
            with open(os.path.join(directory, name), encoding="utf-8") as handle:
                for line in handle:
                    code = line.strip()
                    if code and not code.startswith("//"):
                        total += 1
    return total

failed = False
summary = []
for name, budget in sorted(crates.items()):
    src = os.path.join(root, "crates", name, "src")
    if not os.path.isdir(src):
        sys.exit(f"{budgets_path}: crate '{name}' has no {src}")
    lines, limit = count(src), budget["max-lines"]
    summary.append(f"{name} {lines}/{limit}")
    if lines > limit:
        failed = True
        print(f"{name} has {lines} lines, over its budget of {limit}.", file=sys.stderr)
if failed:
    print("Raising a budget is an explicit, reviewed change to tools/size-budgets.toml.", file=sys.stderr)
    sys.exit(1)
print("size budgets: " + ", ".join(summary) + ".")
PY
