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

### 3.1 The VM — finish the port, then delete the legacy executor

State as of 2026-12-09: SELECT (joins, subqueries/views/CTEs, aggregates, window
functions, compounds), INSERT/UPDATE/DELETE (UPSERT, RETURNING, triggers, FKs,
`UPDATE … FROM`), all DDL incl. ALTER and ANALYZE, pragma.c, transactions,
attached/TEMP databases, shared-cache locks, sessions and the built-in
table-valued functions run on the VM. The full test suite passes with the VM on.

- **VM-default** *(S)* — run on the VM unless disabled (`GRAPHITESQL_VM=0`);
  CI keeps a legacy job until deletion. *(in progress)*
- **VM-vtab** *(M)* — FTS5 and geopoly as VM modules *(in progress)*; R-Tree
  `sqlite_stat1`-aware costs and geometry-callback MATCH; R-Tree shadow writes
  counted in `total_changes()`. (CREATE/DROP VIRTUAL TABLE, vtab DML, R-Tree,
  dbstat, sqlite_dbpage and the eponymous TVFs already run on the VM.)
- **VM-declines** *(L)* — every remaining `Error::Unsupported("vm: …")` site
  ported or turned into SQLite's real error. Notable: UTF-16 databases,
  `UPDATE/DELETE … ORDER BY/LIMIT`, xInverse of some window aggregates, indexes
  on VIRTUAL generated columns, some `INDEXED BY` shapes, `sqlite_offset()`,
  parameters/subqueries in CHECK/DEFAULT/generated/index expressions, some FK /
  trigger / DEFAULT shapes, `integrity_check(N)`, ANALYZE/VACUUM on TEMP or
  `schema.name`, ALTER/REINDEX/ANALYZE on TEMP/attached, schema-prefixed pragmas
  beyond the introspection ones, planning when `sqlite_stat1` exists but is not
  loaded, transaction control on shared-cache connections, TEMP-trigger
  hash-bucket order. `docs/vm-fallbacks.md` (the fallback census) is the work
  list.
- **VM-auth** *(M)* — the VM itself makes the authorizer callbacks (auth.c
  checks for every statement kind, SELECT per subquery/compound arm, view and
  trigger contexts, per-column UPDATE), replacing the legacy up-front sequence
  generator; IGNORE on a statement-level action is a silent no-op like SQLite.
- **VM-cache** *(S)* — key the prepared-program cache on every attached schema's
  cookie (TEMP/attached programs are recompiled today); the C-API step-at-a-time
  and prepared fast paths with TEMP/attached databases or an authorizer.
- **VM-perf** *(M)* — speedtest1 is ≈0.95–1.0× SQLite's time overall
  (2026-12-09); remaining slower spots: inserts re-read the page header and
  free space per call (SQLite caches page state), per-opcode dispatch and the
  OP_Column header parse, per-statement overhead in `src/exec`, CREATE INDEX
  (150), SELECT DISTINCT (520) and `integrity_check` (980, 3.4× slower than the
  legacy engine).
- **Legacy deletion** *(M/L)* — delete the tree-walker and the custom-op VM
  (`src/exec/vdbe.rs`); move the still-needed non-executor modules out of
  `src/exec` (json, func, eval, integrity, window_agg, stat4, datetime, backup,
  blob, shared_cache, schema_reload, auth, defensive, caret, …).
- **Re-check on the VM** *(S each)*, then close: the ALTER rename residuals
  (qualified `t.old` in a NATURAL/USING `UPDATE … FROM` inside a trigger; a
  rename that breaks a trigger only through a subquery in UPDATE/DELETE/VALUES/
  WHEN), the row-arity vs "no such column" error order on doubly-malformed
  input, unqualified names in cross-database writes binding to the active
  database instead of `main` (Track E), the C API's per-column READ / FUNCTION
  authorizer codes.

### 3.2 Storage

- **C9b byte-range locks** — a cross-process writer holds an OS-exclusive lock
  for the whole transaction (blocking readers) instead of SQLite's byte-range
  RESERVED lock; `std` cannot express byte-range locks. Documented limitation
  unless an FFI path is accepted.
- **`PRAGMA page_size` on a fresh file** is ignored through the CLI and
  `Connection::create` (page 1 is written at 4096 bytes on creation); SQLite
  applies it until the first write.
- **Legacy index page layout** differs from SQLite's (only the VM's writes are
  byte-identical, `tests/btree_byte_parity.rs`); goes away with legacy deletion.

### 3.3 Extensions

- **FTS5**: NEAR with ≥3 phrases falls back to a `_content` scan (perf);
  single-level merges over the page budget and prefix-index automerge past 64
  leaves use the bulk rebuild; in-transaction delete/update of committed docs
  and out-of-order rowid inserts are correct but not byte-identical (needs the
  `Fts5Hash` incremental-flush model); spanning (dlidx) segments bail to the
  bulk rebuild until a large-corpus differential exists.
- **Collations**: custom collations are std-only and process-global; make them
  per-connection and available in `no_std` (the collation type must carry its
  comparator — easiest after the legacy executor is deleted). Unregistered
  schema collations already behave like SQLite on the VM.
- **`sqlite_dbpage`**: `WHERE schema='aux'` is not redirected on reads.

### 3.4 CLI

- The "no such column" caret uses a text search (no known divergence), and the
  script path uses the error offset only for single-line statements.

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
