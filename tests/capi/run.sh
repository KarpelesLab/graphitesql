#!/usr/bin/env bash
# Build the C ABI as a cdylib from the merged crate, compile the C consumer test
# against it, and run it. Usage: tests/capi/run.sh
set -euo pipefail
cd "$(dirname "$0")/../.."

echo "building the libsqlite3-compatible cdylib (capi feature)..."
cargo rustc --release --lib --features capi --crate-type cdylib

LIB=${CARGO_TARGET_DIR:-target}/release
CC=${CC:-cc}

echo "compiling + linking ctest.c against libgraphitesql..."
"$CC" -Wall -Wextra -Iinclude tests/capi/ctest.c -L"$LIB" -lgraphitesql \
  -o "$LIB/ctest"

echo "running ctest..."
LD_LIBRARY_PATH="$LIB" "$LIB/ctest"

echo "compiling + running vm_stream.c (VM row-at-a-time stepping)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/vm_stream.c -L"$LIB" -lgraphitesql \
  -o "$LIB/vm_stream"
LD_LIBRARY_PATH="$LIB" "$LIB/vm_stream"

echo "compiling + running schema_reload.c (prepared statements across another connection's DDL)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/schema_reload.c -L"$LIB" -lgraphitesql \
  -o "$LIB/schema_reload"
LD_LIBRARY_PATH="$LIB" "$LIB/schema_reload"

echo "compiling + running carray.c (sqlite3_carray_bind, carray(), sqlite_stmt)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/carray.c -L"$LIB" -lgraphitesql \
  -o "$LIB/carray"
LD_LIBRARY_PATH="$LIB" "$LIB/carray"

echo "compiling + running api_diff.c (C API behaviour, differential against SQLite)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/api_diff.c -L"$LIB" -lgraphitesql \
  -o "$LIB/api_diff"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/api_diff.XXXXXX")
trap 'rm -rf "$SCRATCH"' EXIT
mkdir -p "$SCRATCH/g" "$SCRATCH/s"
LD_LIBRARY_PATH="$LIB" "$LIB/api_diff" "$SCRATCH/g" > "$SCRATCH/graphitesql.out"
AMALG="${GRAPHITESQL_ORACLE_CACHE:-$HOME/.cache/graphitesql-oracle}/sqlite-amalgamation-3550000"
if [ -f "$AMALG/sqlite3.c" ]; then
  # The oracle: the same program on SQLite 3.55.0 (the library object is
  # cached next to the cdylib).
  ORACLE_O="$LIB/sqlite3-oracle-fts-rtree.o"
  if [ ! -f "$ORACLE_O" ]; then
    "$CC" -O1 -c -I"$AMALG" -DSQLITE_ENABLE_FTS3 -DSQLITE_ENABLE_FTS5 -DSQLITE_ENABLE_RTREE \
      "$AMALG/sqlite3.c" -o "$ORACLE_O.tmp$$" && mv "$ORACLE_O.tmp$$" "$ORACLE_O"
  fi
  "$CC" -Wall -Wextra -I"$AMALG" tests/capi/api_diff.c "$ORACLE_O" -lpthread -lm \
    -o "$LIB/api_diff_oracle"
  "$LIB/api_diff_oracle" "$SCRATCH/s" > "$SCRATCH/sqlite.out"
  if ! diff -u "$SCRATCH/sqlite.out" "$SCRATCH/graphitesql.out"; then
    echo "api_diff: graphitesql differs from SQLite 3.55.0 (- sqlite, + graphitesql)"
    exit 1
  fi
  echo "api_diff: identical to SQLite 3.55.0"
else
  echo "api_diff: SQLite amalgamation not cached ($AMALG): oracle half skipped"
fi

echo "compiling + running scanstatus.c (sqlite3_stmt_scanstatus_v2, differential against SQLite)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/scanstatus.c -L"$LIB" -lgraphitesql \
  -o "$LIB/scanstatus"
LD_LIBRARY_PATH="$LIB" "$LIB/scanstatus" > "$SCRATCH/scan-graphitesql.out"
if [ -f "$AMALG/sqlite3.c" ]; then
  SCAN_O="$LIB/sqlite3-oracle-scanstatus.o"
  if [ ! -f "$SCAN_O" ]; then
    "$CC" -O1 -c -I"$AMALG" -DSQLITE_ENABLE_STMT_SCANSTATUS \
      "$AMALG/sqlite3.c" -o "$SCAN_O.tmp$$" && mv "$SCAN_O.tmp$$" "$SCAN_O"
  fi
  "$CC" -Wall -Wextra -I"$AMALG" tests/capi/scanstatus.c "$SCAN_O" -lpthread -lm \
    -o "$LIB/scanstatus_oracle"
  "$LIB/scanstatus_oracle" > "$SCRATCH/scan-sqlite.out"
  if ! diff -u "$SCRATCH/scan-sqlite.out" "$SCRATCH/scan-graphitesql.out"; then
    echo "scanstatus: graphitesql differs from SQLite 3.55.0 (- sqlite, + graphitesql)"
    exit 1
  fi
  echo "scanstatus: identical to SQLite 3.55.0"
fi
