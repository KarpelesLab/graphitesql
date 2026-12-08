#!/usr/bin/env bash
# Build the C ABI as a cdylib from the merged crate, compile the C consumer test
# against it, and run it. Usage: tests/capi/run.sh
set -euo pipefail
cd "$(dirname "$0")/../.."

echo "building the libsqlite3-compatible cdylib (capi feature)..."
cargo rustc --release --lib --features capi --crate-type cdylib

LIB=target/release
CC=${CC:-cc}

echo "compiling + linking ctest.c against libgraphitesql..."
"$CC" -Wall -Wextra -Iinclude tests/capi/ctest.c -L"$LIB" -lgraphitesql \
  -o target/release/ctest

echo "running ctest..."
LD_LIBRARY_PATH="$LIB" target/release/ctest
echo "running ctest with SELECTs on the VM..."
GRAPHITESQL_VM=1 LD_LIBRARY_PATH="$LIB" target/release/ctest

echo "compiling + running vm_stream.c (VM row-at-a-time stepping)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/vm_stream.c -L"$LIB" -lgraphitesql \
  -o target/release/vm_stream
GRAPHITESQL_VM=1 LD_LIBRARY_PATH="$LIB" target/release/vm_stream

echo "compiling + running schema_reload.c (prepared statements across another connection's DDL)..."
"$CC" -Wall -Wextra -Iinclude tests/capi/schema_reload.c -L"$LIB" -lgraphitesql \
  -o target/release/schema_reload
LD_LIBRARY_PATH="$LIB" target/release/schema_reload
GRAPHITESQL_VM=1 LD_LIBRARY_PATH="$LIB" target/release/schema_reload
