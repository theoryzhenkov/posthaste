#!/usr/bin/env bash
# Purity guardrail (docs/kernel/L1-kernel §7, assertion `pure-units`).
# Fails unless, for every pure crate listed in PURE_CRATES:
#   1. its direct normal and build dependencies are exactly the ones listed, and
#   2. every package in its dependency tree is on tools/pure-allowlist.txt.
# Build-script edges and every target platform are included.
set -euo pipefail

# One line per pure crate: "<crate>: <exact direct dependencies>".
# Changing a line is a design decision, not a build fix.
PURE_CRATES="
posthaste-vocab: serde thiserror time
posthaste-algebra: posthaste-vocab serde
posthaste-port: posthaste-algebra posthaste-vocab serde
posthaste-planner: posthaste-algebra posthaste-port posthaste-vocab serde
posthaste-send: posthaste-port posthaste-vocab serde
posthaste-kernel: posthaste-algebra posthaste-planner posthaste-port posthaste-send posthaste-vocab serde
"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
allowlist="$root/tools/pure-allowlist.txt"
allowed="$(sed -e 's/#.*//' -e 's/[[:space:]]*$//' "$allowlist" | grep -v '^$' | sort -u)"

status=0
checked=0
while IFS=: read -r crate deps; do
  crate="$(echo "$crate" | tr -d '[:space:]')"
  [ -n "$crate" ] || continue

  direct="$(cargo tree -p "$crate" -e normal,build --depth 1 --prefix none \
    | awk 'NR > 1 {print $1}' | sort -u)"
  expected="$(printf '%s\n' $deps | sort -u)"
  if [ "$direct" != "$expected" ]; then
    echo "$crate's direct dependencies changed." >&2
    echo "  expected: $(echo $expected)" >&2
    echo "  actual:   $(echo $direct)" >&2
    status=1
  fi

  actual="$(cargo tree -p "$crate" -e normal,build --target all --prefix none \
    | awk '{print $1}' | sort -u)"
  forbidden="$(comm -13 <(printf '%s\n' "$allowed") <(printf '%s\n' "$actual"))"
  if [ -n "$forbidden" ]; then
    echo "$crate depends on packages outside the purity allowlist:" >&2
    printf '  %s\n' $forbidden >&2
    echo "Pure crates must stay free of async runtimes, I/O, clocks, and RNGs." >&2
    echo "If a package is genuinely pure, add it to tools/pure-allowlist.txt." >&2
    status=1
  fi
  checked=$((checked + 1))
done <<EOF
$PURE_CRATES
EOF

if [ "$status" -ne 0 ]; then
  exit "$status"
fi
echo "purity: $checked pure crates match their dependency lists and the allowlist ($(printf '%s\n' "$allowed" | wc -l | tr -d ' ') packages allowed)."
