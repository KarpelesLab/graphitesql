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

State as of 2026-12-24: one engine on SQLite's bytecode; every TCL-suite case
and every grammar-sweep case on the CI seeds matches sqlite3 3.55.0; pages,
WAL frames and journals are byte-identical; SQLite's byte-range lock protocol
(through the in-house `oscall` crate) lets graphitesql and sqlite3 processes
share rollback-journal databases; the nightly multi-process Stress workflow
passes; Linux release CLIs are static, libc-free `fullrust` builds.

### 3.1 Performance

- **speedtest1** *(M)* — ≈1.0-1.1x SQLite's wall time, ≈1.4x its user
  cycles. Read-only and LIKE tests are at or near parity; bulk-write tests
  (180, 190, 230, 250, 290, 300, 520) are 2.3-2.8x SQLite's instructions:
  b-tree insert/balance, cursor seeks after writes, per-cursor free-space
  cache, journal re-reads *(in progress)*.

### 3.2 Storage

- **WAL interop with sqlite3 processes** — needs a SQLite-compatible `-shm`
  wal-index (shared header, read marks, WAL locks). Blocked on `oscall`:
  its file mappings refuse atomic views of a regular file (`as_atomic_*`
  returns `None`), and graphitesql may not use `unsafe`. Needs an opt-in
  `oscall` API for atomic access to a shared read-write file mapping.
  Until then a graphitesql WAL writer gets BUSY while a sqlite3 WAL
  connection is open, and sqlite3 cannot see graphitesql's WAL readers.
- `open` reads the schema eagerly, so it waits (up to 5 s) while another
  process holds PENDING/EXCLUSIVE; SQLite defers this to the first statement.
- macOS: whether `oscall`'s OFD locks conflict with sqlite3's POSIX record
  locks is unverified (Linux is verified).

### 3.3 Extensions

- **Sessions** — no changeset iterator API (`sqlite3changeset_start*`);
  streamed input is read whole before processing; `Changegroup` lacks
  patchsets and schema checks *(in progress)*.
- **Authorizer** — connect-time callbacks of a virtual table land after the
  outer statement's instead of among them; DENY on FTS internal statements
  is ignored *(in progress)*.
- **`unicode` feature** — opt-in full-Unicode `upper()`/`lower()`/`LIKE`
  folding (kept by decision; the default build folds ASCII only, like
  sqlite3).

### 3.4 API

- EXPLAIN listings and shared-cache statements run to completion before
  their rows are handed out (nothing observable depends on it).

### 3.5 Testing

- A coverage-guided fuzzer once a no-dependency path exists (today:
  `tests/fuzz_corruption.rs`, `tests/fuzz_sql.rs`).
- The grammar sweep on seeds outside CI's fifteen still finds ≈15
  error-order/caret divergences over 30 seeds *(in progress)*.

### 3.6 Decisions

- Huge-argument `sin`/`cos` last-ulp differences vs glibc: accepted
  (2026-12-23); graphitesql does not port glibc's libm.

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
