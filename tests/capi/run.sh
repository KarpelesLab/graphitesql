#!/usr/bin/env bash
# Build the C ABI as a cdylib from the merged crate, compile the C consumer test
# against it, and run it. Usage: tests/capi/run.sh
#
# Statements run on the VM by default; the tests that do not need it also run
# with GRAPHITESQL_VM=0, which keeps the legacy fallback executor covered.
set -euo pipefail
cd "$(dirname "$0")/../.."

echo "building the libsqlite3-compatible cdylib (capi feature)..."
cargo rustc --release --lib --features capi --crate-type cdylib

LIB=${CARGO_TARGET_DIR:-target}/release
CC=${CC:-cc}

echo "compiling + linking ctest.c against libgraphitesql..."
"$CC" -Wall -Wextra -Iinclude tests/capi/ctest.c -L"$LIB" -lgraphitesql \
  -o "$LIB/ctest"

echo "running ctest (VM, the default engine)..."
LD_LIBRARY_PATH="$LIB" "$LIB/ctest"
echo "running ctest on the legacy executor (GRAPHITESQL_VM=0)..."
GRAPHITESQL_VM=0 LD_LIBRARY_PATH="$LIB" "$LIB/ctest"

echo "compiling + running vm_stream.c (VM row-at-a-time stepping)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/vm_stream.c -L"$LIB" -lgraphitesql \
  -o "$LIB/vm_stream"
LD_LIBRARY_PATH="$LIB" "$LIB/vm_stream"

echo "compiling + running schema_reload.c (prepared statements across another connection's DDL)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/schema_reload.c -L"$LIB" -lgraphitesql \
  -o "$LIB/schema_reload"
LD_LIBRARY_PATH="$LIB" "$LIB/schema_reload"
GRAPHITESQL_VM=0 LD_LIBRARY_PATH="$LIB" "$LIB/schema_reload"

echo "compiling + running carray.c (sqlite3_carray_bind, carray(), sqlite_stmt)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/carray.c -L"$LIB" -lgraphitesql \
  -o "$LIB/carray"
LD_LIBRARY_PATH="$LIB" "$LIB/carray"
