# graphitesql roadmap

**graphitesql** is a single-crate, pure, safe, `no_std` Rust implementation of
SQLite 3.55 with byte-for-byte compatibility with the SQLite 3 file format.

This file lists **only the work that remains**. Completed work lives in
`CHANGELOG.md` and git history. When every item below is done, this file is
deleted.

---

## 1. Architecture

graphitesql mirrors SQLite's layers: `vfs` → `format` → `pager` → `btree` →
`vm` (codegen + planner + vdbe) → `api`, with `func`/`collate`/`schema` beside
them. Every statement compiles to **the same VDBE program SQLite 3.55 emits**
(byte-identical `EXPLAIN`) and runs on a port of `vdbe.c` over graphitesql's
btree/pager. Rust names follow SQLite's C function names; the C reference is
`reference/sqlite-src-3550000/` (fetched by `reference/fetch.sh`).

This is the project's original design (2026-06-19 scaffold). The tree-walking
executor that once lived in `src/exec` was a detour and is deleted (f091ee83);
the parity gates are `tests/vm_explain_parity.rs` (EXPLAIN rows vs the oracle),
the `tests/vm_parity_*.rs` / `tests/vm_result_parity.rs` suites, the parse.y
grammar sweep (`tests/parser_parity.rs`) and SQLite's own TCL suite
(`tests/tcl_slice.rs`: 39,385 checked cases, 0 known divergences).

## 2. Design principles

- **No `unsafe` in the engine.** `#![deny(unsafe_code)]`; the only `unsafe` is
  in the opt-in FFI shims `src/capi.rs` and `src/wasm.rs`.
- **`no_std` + `alloc` is the baseline.** `std` is an additive feature.
- **Zero dependencies in the default build** (the opt-in in-house
  `timezone-data` crate is the one exception).
- **The VFS is the only I/O boundary.**
- **Compatibility is verified, not assumed.** Every feature lands with a
  differential test against the pinned `sqlite3` 3.55.0 CLI, and anything
  written must pass `PRAGMA integrity_check`.
- **Fail loud.** Unimplemented paths return `Error::Unsupported`, never a wrong
  result.

---

## 3. Remaining work

State as of 2026-12-22: one engine on SQLite's bytecode; every TCL-suite case
and every grammar-sweep case on the CI seeds matches sqlite3 3.55.0; pages,
WAL frames and journals are byte-identical; the nightly multi-process Stress
workflow passes.

### 3.1 Performance

- **speedtest1** *(M)* — whole run ≈0.9× SQLite's wall time but ≈1.4×
  its user-mode cycles; read-only tests are 1.07–1.23× SQLite's cycles, test
  520 (SELECT DISTINCT via an ephemeral index) 1.59×. Open: b-tree
  insert/balance (≈2× SQLite's work), `LIKE` matching, WAL-mode page lookups
  (no wal-index hash; WAL reads bypass the page cache) *(in progress)*.

### 3.2 Storage

- **C9b byte-range locks** — a cross-process writer holds an OS-exclusive lock
  for the whole transaction (blocking readers) instead of SQLite's byte-range
  RESERVED lock; `std` cannot express byte-range locks. Documented limitation
  unless an FFI path is accepted. Related: `open` waits for another process's
  writer to finish, where SQLite defers that wait to the first statement.
- A connection in another process that never opened the `-wal` does not keep
  the last closer from deleting it (SQLite would keep the log; safe, since that
  connection re-opens by path).

### 3.3 Extensions

- **Collations** — SQLite refuses to replace or remove a collation while
  statements run (`SQLITE_BUSY` "unable to delete/modify collation sequence due
  to active statements"); registering a collation re-enables an index disabled
  for lacking it before the schema reloads; the C API's collation-needed
  callback fires at the first step (prepare is lazy), not at prepare.
- **Authorizer** — callbacks from a virtual-table module's internal SQL (fired
  when SQLite re-prepares the module's cached statements).
- **`unicode` feature** — opt-in full-Unicode `upper()`/`lower()`/`LIKE`
  folding (the default build folds ASCII only, like sqlite3).

### 3.4 API

- `Statement` lacks `sqlite3_stmt_readonly`; a SELECT whose virtual table
  writes (FTS3 `optimize()`) works through `execute()` but not `query()`;
  EXPLAIN listings and shared-cache statements run to completion before
  their rows are handed out.

### 3.5 Testing

- A coverage-guided fuzzer once a no-dependency path exists (today:
  `tests/fuzz_corruption.rs`, `tests/fuzz_sql.rs`).
- The grammar sweep on seeds outside CI's seven still finds ≈3 error-order
  divergences per 3000 statements (literal-operand carets, `OVER "w"` quoted
  window names, CREATE VIEW deferred errors).

### 3.6 Open decisions

- Huge-argument `sin`/`cos` last-ulp differences vs glibc: accept, or
  reimplement glibc's libm.
- `sqlite_dbpage` INSERT past EOF (needs a no-truncate pager path): parked as
  low value.
- Session streaming `xInput`/`xOutput`: effectively won't-do.

---

## 4. Compatibility notes

Compatibility means both engines read each other's files and agree on
contents. Accepted divergences: free-page reuse order, `change_counter` /
`version_valid_for` / the embedded version number, and leftover bytes from
deletions.

Not matched on purpose (oracle-build quirks): ICU-style Unicode `LIKE` case
folding (graphitesql is ASCII-only, like documented SQLite), the read-only
`sqlite_dbpage` write refusal, and `function_list`/`collation_list` listing the
build's extensions. The `utc`/`localtime` modifiers follow the process time
zone as glibc's `localtime_r` does (`TZ`, `/etc/localtime`, TZif files and
POSIX strings) with the `std` feature; without `std` they compute in UTC.
