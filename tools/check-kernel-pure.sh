#!/usr/bin/env bash
# Fails unless (1) posthaste-kernel's direct normal dependencies are exactly
# DIRECT_DEPS, and (2) every package in its dependency tree is on
# crates/posthaste-kernel/pure-allowlist.txt (docs/kernel/L1-kernel §7
# `kernel-pure`). Build-script edges and every target platform are included.
set -euo pipefail

# The kernel's whole direct surface: its vocabulary, serde, and thiserror.
# Changing this is a design decision, not a build fix.
DIRECT_DEPS="posthaste-vocab serde thiserror"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
allowlist="$root/crates/posthaste-kernel/pure-allowlist.txt"

allowed="$(sed -e 's/#.*//' -e 's/[[:space:]]*$//' "$allowlist" | grep -v '^$' | sort -u)"
actual="$(cd "$root" && cargo tree -p posthaste-kernel -e normal,build --target all --prefix none \
  | awk '{print $1}' | sort -u)"

direct="$(cd "$root" && cargo tree -p posthaste-kernel -e normal --depth 1 --prefix none \
  | awk 'NR > 1 {print $1}' | sort -u)"
expected="$(printf '%s\n' $DIRECT_DEPS | sort -u)"
if [ "$direct" != "$expected" ]; then
  echo "posthaste-kernel's direct dependencies changed." >&2
  echo "  expected: $(echo $expected)" >&2
  echo "  actual:   $(echo $direct)" >&2
  exit 1
fi

forbidden="$(comm -13 <(printf '%s\n' "$allowed") <(printf '%s\n' "$actual"))"
if [ -n "$forbidden" ]; then
  echo "posthaste-kernel depends on packages outside the purity allowlist:" >&2
  printf '  %s\n' $forbidden >&2
  echo "The kernel must stay free of async runtimes, I/O, clocks, and RNGs." >&2
  echo "If a package is genuinely pure, add it to crates/posthaste-kernel/pure-allowlist.txt." >&2
  exit 1
fi
echo "posthaste-kernel dependency tree is on the purity allowlist ($(printf '%s\n' "$actual" | wc -l | tr -d ' ') packages)."
