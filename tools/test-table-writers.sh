#!/usr/bin/env bash
# Self-test for check-table-writers.sh: the fixtures under
# tools/fixtures/table-writers/ must give a pass for an owner write and a
# failure naming the offending file for a write outside the owner.
set -euo pipefail

tools="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fixtures="$tools/fixtures/table-writers"
check="$tools/check-table-writers.sh"

if ! "$check" "$fixtures/good" "$fixtures/table-writers.map" >/dev/null; then
  echo "self-test failed: an owner write was flagged." >&2
  exit 1
fi

if output="$("$check" "$fixtures/bad" "$fixtures/table-writers.map" 2>&1)"; then
  echo "self-test failed: writes outside the owner were not caught." >&2
  exit 1
fi
for expected in "crates/other/src/rogue.rs:" "crates/other/migration.sql:" "crates/other/src/multiline.rs:"; do
  if ! grep -qF "$expected" <<<"$output"; then
    echo "self-test failed: no violation reported for $expected" >&2
    echo "$output" >&2
    exit 1
  fi
done
if grep -qE "^  crates/store/src/owner.rs:" <<<"$output"; then
  echo "self-test failed: the owner file was flagged." >&2
  echo "$output" >&2
  exit 1
fi
if grep -qF "table 'unmapped'" <<<"$output"; then
  echo "self-test failed: a write to an unmapped table was flagged." >&2
  echo "$output" >&2
  exit 1
fi
echo "table-writers self-test: owner write passes, outside writes are caught."
