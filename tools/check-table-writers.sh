#!/usr/bin/env bash
# Single-writer guardrail (docs/kernel/L1-kernel §7, assertion `single-writer`).
# Every `INSERT [OR ...] INTO t`, `REPLACE INTO t`, `UPDATE t`, or `DELETE FROM t`
# (case-insensitive, whitespace and newlines between words allowed) in a `.rs` or
# `.sql` file under crates/ and apps/client/backend/ must sit in the file that
# owns table `t` according to tools/table-writers.map.
#
# Usage: check-table-writers.sh [root] [map]   (defaults: the repo, tools/table-writers.map)
#
# Map format: one "<table> <owner path or glob>" per line, paths relative to
# the root; `*` matches any characters including `/`. `#` starts a comment.
#
# Limitations: this is a textual scan. SQL assembled at runtime (format!,
# concatenation, a table name in a variable) is not seen, and a statement
# keyword followed by a mapped table name in a comment or string that is not
# SQL is reported as a write. Tables absent from the map are not checked.
set -euo pipefail

root="${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
map="${2:-$root/tools/table-writers.map}"

python3 -I - "$root" "$map" <<'PY'
import fnmatch
import os
import re
import sys

root, map_path = sys.argv[1], sys.argv[2]

owners = {}
with open(map_path, encoding="utf-8") as handle:
    for number, raw in enumerate(handle, 1):
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) != 2:
            sys.exit(f"{map_path}:{number}: expected '<table> <owner path or glob>'")
        owners[parts[0].lower()] = parts[1]

WRITE = re.compile(
    r"\b(?:INSERT\s+(?:OR\s+\w+\s+)?INTO|REPLACE\s+INTO|UPDATE|DELETE\s+FROM)"
    r"\s+[\"`\[]?(?:\w+\.)?(\w+)",
    re.IGNORECASE,
)

violations = []
for top in ("crates", "apps/client/backend"):
    for directory, subdirs, files in os.walk(os.path.join(root, top)):
        subdirs[:] = [d for d in subdirs if d not in ("target", "node_modules")]
        for name in files:
            if not name.endswith((".rs", ".sql")):
                continue
            path = os.path.join(directory, name)
            rel = os.path.relpath(path, root).replace(os.sep, "/")
            with open(path, encoding="utf-8", errors="replace") as handle:
                text = handle.read()
            for match in WRITE.finditer(text):
                table = match.group(1).lower()
                owner = owners.get(table)
                if owner is not None and not fnmatch.fnmatchcase(rel, owner):
                    line = text.count("\n", 0, match.start()) + 1
                    violations.append(f"{rel}:{line}: writes table '{table}' (owner: {owner})")

if violations:
    print("Tables written outside their owner module:", file=sys.stderr)
    for violation in sorted(violations):
        print(f"  {violation}", file=sys.stderr)
    print("Each table has one writer (tools/table-writers.map). Route the write through its owner.", file=sys.stderr)
    sys.exit(1)
print(f"single-writer: {len(owners)} mapped tables, no writes outside their owners.")
PY
