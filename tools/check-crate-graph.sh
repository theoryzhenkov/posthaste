#!/usr/bin/env bash
# Crate-graph guardrail (docs/kernel/L1-kernel §7, assertion `crate-graph`).
# Compares the workspace-internal dependency edges (normal and build, not dev)
# from `cargo metadata` with tools/crate-graph.allow, and fails on any edge
# added to or missing from the allowlist, printing the diff.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
allow="$root/tools/crate-graph.allow"

expected="$(sed -e 's/#.*//' -e 's/[[:space:]]*$//' "$allow" | grep -v '^$' | sort -u)"
actual="$(cargo metadata --format-version 1 --no-deps | python3 -I -c '
import json, sys
meta = json.load(sys.stdin)
workspace = {p["name"] for p in meta["packages"]}
edges = {
    p["name"] + " -> " + d["name"]
    for p in meta["packages"]
    for d in p["dependencies"]
    if d["name"] in workspace and d["kind"] in (None, "build")
}
print("\n".join(sorted(edges)))
')"

if [ "$expected" != "$actual" ]; then
  echo "The workspace crate graph differs from tools/crate-graph.allow." >&2
  echo "  '-' lines are allowed but missing; '+' lines exist but are not allowed." >&2
  diff -u <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
  echo "Adding an edge is a design change: update docs/kernel/L1-kernel §1, this allowlist, and the budgets together." >&2
  exit 1
fi
echo "crate graph: $(printf '%s\n' "$actual" | wc -l | tr -d ' ') workspace edges match tools/crate-graph.allow."
