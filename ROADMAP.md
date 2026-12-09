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

This is the project's original design (2026-06-19 scaffold). A period of
tree-walking execution plus a custom-op VM in `src/exec` was a detour; that
legacy executor is being retired. Statements the VM does not compile yet return
`Error::Unsupported` and run on the legacy engine (`src/exec/vm_route.rs`); the
parity gates are `tests/vm_explain_parity.rs` (EXPLAIN rows vs the oracle) and
the `tests/vm_parity_*.rs` / `tests/vm_result_parity.rs` suites (results,
EXPLAIN QUERY PLAN, files, `integrity_check`).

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

### 3.1 The engine

State as of 2026-12-10: **one engine** — every statement compiles to the VDBE
program SQLite 3.55 emits and runs on the port of vdbe.c; the legacy executor
is deleted (f091ee83). Pages written are byte-identical to sqlite3's; speedtest1
runs at 0.85–0.89× SQLite's time overall.

- **Remaining `Unsupported` sites** *(S/M)* — router / pager / parser work:
  `VACUUM temp INTO`; `ANALYZE temp.x` and writing pragmas on TEMP before TEMP
  exists; per-database pragma state (`PRAGMA aux.cache_size=N`);
  `journal_mode` out of WAL on a file database (the pager cannot leave WAL);
  `wal_checkpoint(noop)` frame counts in WAL mode; `LIMIT :a, ?` parameter
  numbering (the AST drops the comma form); an authorizer IGNORE inside a
  CREATE INDEX expression.
- **Parser** *(S)* — rejects `FROM (a JOIN b)`, `FROM a, b ON …`,
  `INSERT … VALUES(1),(2) UNION SELECT …`, `INSERT INTO t AS x`,
  `ATTACH … AS 'a'||'b'`, `ANALYZE 'main'`; accepts
  `INSERT … SELECT … FROM a ON CONFLICT …` without WHERE (SQLite rejects it);
  "hex literal too big" for an ORDER BY constant SQLite never codes; a `- 1`
  ORDER BY term's caret lands one column early.
- **Connection** *(S)* — `trusted_schema` never reaches the VM;
  `ALTER TABLE … DROP COLUMN` should drop the loaded `sqlite_stat1` statistics
  (SQLite resets them); `execute_returning` fails on virtual tables.
- **FTS** *(S)* — FTS5: a schema change mid-transaction recreates the table
  object and drops pending terms (FTS3 keeps its state on the pager); FTS3:
  `SELECT optimize(t) FROM t` fails (the VM runs a SELECT without write access).
- **Authorizer** *(S)* — callbacks from a virtual-table module's internal SQL
  (fired when SQLite re-prepares the module's cached statements).
- **Empty main database** *(S)* — a script that only uses TEMP/attached
  databases writes one page into the main file where sqlite3 leaves it empty.
- **Perf** *(M)* — read-only speedtest1 tests are 1.06–1.41× SQLite's time:
  interpreter dispatch (≈21 instructions/opcode vs ≈6), OP_Column, page loads
  (a parsed-page cache like SQLite's), per-statement setup and per-row `Value`
  conversion.

### 3.2 Storage

- **C9b byte-range locks** — a cross-process writer holds an OS-exclusive lock
  for the whole transaction (blocking readers) instead of SQLite's byte-range
  RESERVED lock; `std` cannot express byte-range locks. Documented limitation
  unless an FFI path is accepted.

### 3.3 Extensions

- **zipfile / sqlar** — the shell's `zipfile` module and `zipfile()`,
  `zipfile_cds()`, `sqlar_compress()`, `sqlar_uncompress()` need a
  zlib-identical deflate *(in progress)*.
- **Collations** — SQLite refuses to replace or remove a collation while
  statements run (`SQLITE_BUSY` "unable to delete/modify collation sequence due
  to active statements"); registering a collation re-enables an index disabled
  for lacking it before the schema reloads; the C API's collation-needed
  callback fires at the first step (prepare is lazy), not at prepare.
- **`unicode` feature** — opt-in full-Unicode `upper()`/`lower()`/`LIKE`
  folding (the default build folds ASCII only, like sqlite3).

### 3.4 CLI

- Rows printed before a run-time error are dropped (the CLI collects every row
  before printing); some prepare errors are labelled `Error` instead of
  `Parse error` (e.g. `cannot UPDATE generated column`).

### 3.5 Testing

- A coverage-guided fuzzer once a no-dependency path exists (today:
  `tests/fuzz_corruption.rs`, `tests/fuzz_sql.rs`).
- Run a curated slice of SQLite's own TCL `test/` suite (the SQL-level
  assertions) as an additional oracle.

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
folding (graphitesql is ASCII-only, like documented SQLite), the
`utc`/`localtime` modifiers' timezone dependence, the read-only
`sqlite_dbpage` write refusal, and `function_list`/`collation_list` listing the
build's extensions.

Remaining divergences to close: a `DEFAULT -0x8000000000000000` column is
accepted at CREATE (SQLite errors when the expression is compiled, at INSERT);
`INSERT … RETURNING sum(a), zzz` reports the aggregate misuse before the missing
column; an unknown schema prefix on `PRAGMA x.table_list` gives no error; the
CLI's stdout/stderr interleaving differs when both go to the same stream.
