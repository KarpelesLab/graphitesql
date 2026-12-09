# VM fallback census

The SQLite-port VM (`src/vm`) is the default engine. A statement it cannot
compile yet (`Error::Unsupported` from the code generator, or a router
precondition in `src/exec/vm_route.rs` / `vm_route_ddl.rs`) still runs on the
legacy executor (`src/exec`). This file lists what still falls back — the work
list for deleting the legacy executor.

## How to reproduce

```sh
mkdir -p /tmp/graphitesql/tmp
GRAPHITESQL_VM_TRACE=$PWD/target/vm-fallbacks.txt \
  TMPDIR=/tmp/graphitesql/tmp cargo test --all-features --no-fail-fast
```

`GRAPHITESQL_VM_TRACE=1` prints the lines on stderr instead (libtest captures
them, so use a file for the suite). Each top-level statement that ran on the
legacy executor appends one line:

```text
vm-fallback: [<statement kind>] <reason>\t<sql>
```

The reason is the first one recorded while the statement ran
(`src/vm/census.rs`), which can come from a nested statement the legacy
executor issues on the way. `no VM route` means the statement kind is not
routed to the VM at all (and no precondition recorded a reason). Statements
that failed before reaching either engine are not counted. Rank with e.g.

```sh
cut -f1 target/vm-fallbacks.txt | sort | uniq -c | sort -rn
```

## Census of 2026-12-09, after the PRAGMA / DDL port

3,274 tests ran (one failure in that run, `issue29_authorizer_sequence::ddl`,
fixed since: the `tblHash` mirror below). 18,985 statements fell back;
8,324 came from connections that pin the legacy engine on purpose (`VM
disabled on the connection`) and are left out below, leaving **10,636**
(from 27,821 in the previous census). The rows of the PRAGMA / DDL port:

| reason | before | after |
|--------|-------:|------:|
| `vm: PRAGMA not ported` | 10,821 | 0 |
| `no VM route` | 1,142 | 13 |
| `router: DDL with PRAGMA foreign_keys=ON` | 271 | 0 |
| `vm: DDL without its context` | 246 | 0 |
| `vm: table not modelled` | 124 | 0 |
| `vm: PRAGMA header value shape` | 17 | 0 |
| `vm: TEMP trigger on another database` | 24 | 0 |
| `vm: REINDEX shape not ported` / `attached / temp schemas` | 11 | 0 |
| `vm: ANALYZE …` (`temp`, `schema.name`, unmodelled object) | 4 | 1 |

(`table not modelled` — `PRAGMA integrity_check` over FTS5 tables — went
from 117 to 0 once FTS5 ran on the VM with `xIntegrity`, after the rebase on
2c7435c3: measured over the PRAGMA / DDL / CLI / WAL / attach / FK /
fts5-integrity / differential test files, which still show 13 `no VM route`.
`PRAGMA not ported`'s last 3 — `user_version = 5.9` — and the 22
`EXPLAIN QUERY PLAN <DDL>` of `DDL without its context` were fixed after
the run and are left out of the table below.)

What changed:

- **PRAGMA**: every pragma of pragma.c's table compiles on the VM
  (`src/vm/codegen/pragma.rs`). A setter's compile-time change to `db`
  is recorded on the program (`Vdbe::pragma_effects`) and carried out by
  the router (`exec::vm_route_ddl`); writes through `execute` run there
  too (`Connection::execute_pragma` returns their rows, which the CLI
  prints). `function_list` / `module_list` list the oracle shell's
  `sqlite3BuiltinFunctions` / `db->aFunc` / `db->aModule` in its hash
  order, less what graphitesql lacks: the FTS3/FTS4 functions and modules,
  `fts5()`/`fts5_source_id`/`fts5_locale`/`fts5_insttoken`/`fts5_get_locale`,
  `rtreenode`/`rtreedepth`/`rtreecheck`, `geopoly_debug`, `sha1b`,
  `sha1_query`, `sha3_agg`, `stmtrand`, `is_base85`, `regexpi`,
  `ieee754_to_int`/`ieee754_from_int`, `strdup`, `lsmode`, the
  zipfile/sqlar functions and the shell functions the `graphitesql` shell
  does not register (`strtod`, `dtostr`, `edit`, …); modules
  `sqlite_stmt`, `bytecode`, `tables_used`, `completion`, `fsdir`,
  `zipfile`. `page_size = N` and `encoding = …` on a database without content
  reshape it (`WritePager::reshape_if_pristine`; VACUUM applies a remembered
  page size). Divergences left: `journal_mode` out of
  WAL (declines: the pager cannot leave WAL), `temp_store_directory = <dir>`.
- **DDL with foreign keys on**: `sqlite3FkDropTable` is ported (the
  `DELETE` with triggers disabled and `sqlite3FkCheck`'s isIgnoreErrors
  path); the router no longer declines DDL while `foreign_keys` is on.
- **ANALYZE / REINDEX / VACUUM / integrity_check / table_list / optimize**
  address every database by `iDb`; their `tblHash` walks follow the
  connection's mirror of each hash (`HashMirror`: its iteration order
  depends on the history of creations and drops, not just the catalog).
- **TEMP triggers** on another database's table merge in the TEMP trigger
  hash's iteration order whatever its size.

Still falling back in these rows: `ALTER TABLE` on a TEMP or attached table (`no VM route`:
alter.c's nested statements and the rename functions read main only),
`ANALYZE` while an attached database holds `sqlite_stat1` (its statistics
are not loaded: `vm_a_db`), `VACUUM <attached>` and `ANALYZE temp` before
TEMP exists.

| # | reason | statements | distinct SQL | kinds | example SQL |
|---|--------|-----------:|-------------:|-------|-------------|
| 1 | `vm: table shape not ported` | 7290 | 2968 | INSERT 4643, DELETE 1508, SELECT 1092 | `INSERT INTO ft(ft) VALUES('rebuild');` |
| 2 | `vm: CREATE TABLE shape not ported` | 1038 | 517 | CREATE TABLE 1036, VACUUM 1, EXPLAIN 1 | `CREATE TABLE w(x,y,z, PRIMARY KEY(x,y)) WITHOUT ROWID;` |
| 3 | `router: VM error retried on legacy: catalogue gap (no such table / app function arity)` | 603 | 96 | SELECT 586, INSERT 12, UPDATE 3 | `SELECT * FROM t` |
| 4 | `vm: CREATE VIRTUAL TABLE of this module` | 421 | 105 | CREATE VIRTUAL TABLE 421 | `CREATE VIRTUAL TABLE ft USING fts5(x)` |
| 5 | `vm: no such (built-in) function` | 248 | 214 | SELECT 227, DELETE 7, UPDATE 7 | `SELECT  capable('unsafe')` |
| 6 | `vm: EP_FixedCol` | 180 | 180 | SELECT 180 | `SELECT t0.k, (SELECT u0.k FROM e AS u0 WHERE u0.k = t0.rowid AND u0.k = 1) FROM e AS t0 ORDER BY t0.rowid` |
| 7 | `vm: VIRTUAL columns with indexes` | 123 | 15 | SELECT 120, UPDATE 2, EXPLAIN QUERY PLAN 1 | `select rowid, * from gv` |
| 8 | `vm: table not modelled` | 117 | 2 | PRAGMA 117 | `PRAGMA integrity_check` |
| 9 | `vm: trigger shape not checked` | 69 | 66 | CREATE TRIGGER 69 | `CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a=1 ORDER BY a; END;` |
| 10 | `vm: schema-qualified column` | 65 | 58 | SELECT 34, INSERT 14, UPDATE 12 | `SELECT main.t.a FROM t, t` |
| 11 | `vm: foreign keys on this table shape` | 54 | 36 | INSERT 37, DELETE 13, UPDATE 3 | `DELETE FROM p WHERE id=1;` |
| 12 | `router: session pre-update hook on a WITHOUT ROWID write` | 28 | 28 | INSERT 11, UPDATE 9, DELETE 8 | `INSERT INTO t VALUES(1,2,3),(1,4,5)` |
| 13 | `vm: PRAGMA on an unmodelled table` | 27 | 16 | PRAGMA 27 | `PRAGMA "main".table_info='v'` |
| 14 | `router: VM error retried on legacy: ambiguous column name` | 25 | 20 | SELECT 25 | `SELECT * FROM t, t` |
| 15 | `vm: ADD COLUMN shape not ported` | 22 | 21 | ALTER TABLE 22 | `ALTER TABLE t ADD COLUMN b NOT NULL` |
| 16 | `vm: expression nested too deeply` | 22 | 22 | SELECT 18, INSERT 3, UPDATE 1 | `SELECT 1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+...` |
| 17 | `vm: CREATE INDEX shape not ported` | 19 | 19 | CREATE INDEX 19 | `CREATE INDEX i ON t(rowid)` |
| 18 | `router: PRAGMA case_sensitive_like=ON` | 18 | 17 | SELECT 18 | `SELECT 'a' LIKE 'A';` |
| 19 | `vm: no such table` | 18 | 14 | CREATE TRIGGER 12, DROP 6 | `DROP TABLE nope` |
| 20 | `vm: functions / subqueries in RETURNING` | 18 | 18 | DELETE 10, UPDATE 5, INSERT 3 | `DELETE FROM t RETURNING abs(a)` |
| 21 | `vm: functions in index / generated expressions` | 17 | 17 | CREATE INDEX 17 | `CREATE INDEX ix ON t(random())` |
| 22 | `router: VM error retried on legacy: no such column` | 16 | 5 | INSERT 16 | `INSERT INTO t VALUES(1);` |
| 23 | `vm: functions / subqueries` | 15 | 12 | EXPLAIN QUERY PLAN 8, INSERT 7 | `EXPLAIN QUERY PLAN INSERT INTO t(b) VALUES((SELECT count(*) FROM u))` |
| 24 | `no VM route` | 13 | 10 | ALTER TABLE 6, ANALYZE 6, EXPLAIN 1 | `ANALYZE main.ta;` |
| 25 | `vm: row-value IN (list)` | 13 | 12 | SELECT 12, DELETE 1 | `SELECT * FROM t WHERE (a, b) IN ((1, 2), (3))` |
| 26 | `vm: INDEXED BY an unknown index` | 12 | 12 | DELETE 6, UPDATE 4, SELECT 2 | `SELECT * FROM t INDEXED BY no_such_index WHERE k = 1` |
| 27 | `vm: reserved object name` | 12 | 12 | DROP 9, CREATE INDEX 2, CREATE TRIGGER 1 | `DROP TABLE sqlite_master` |
| 28 | `vm: table functions in FROM` | 12 | 10 | SELECT 12 | `SELECT * FROM main.t()` |
| 29 | `vm: DML on internal tables` | 11 | 11 | DELETE 6, INSERT 3, UPDATE 2 | `DELETE FROM sqlite_schema` |
| 30 | `vm: subqueries in schema expressions` | 11 | 11 | CREATE INDEX 11 | `CREATE INDEX i5 ON t(x) WHERE (SELECT 1);` |
| 31 | `vm: qualified column in an index` | 10 | 6 | CREATE INDEX 10 | `CREATE INDEX i ON t(t.a)` |
| 32 | `vm: table already exists` | 8 | 6 | CREATE TABLE 8 | `CREATE TABLE x(b)` |
| 33 | `vm: DROP shape not ported` | 8 | 6 | DROP 8 | `DROP VIEW t` |
| 34 | `vm: trigger timing / target mismatch` | 7 | 5 | CREATE TRIGGER 7 | `CREATE TRIGGER t1 INSTEAD OF INSERT ON tbl BEGIN SELECT 1; END` |
| 35 | `vm: PRAGMA table_info shape not ported` | 6 | 1 | PRAGMA 6 | `PRAGMA main.table_xinfo('g')` |
| 36 | `vm: view already exists` | 6 | 4 | CREATE VIEW 6 | `CREATE VIEW x AS SELECT 1` |
| 37 | `router: vm_a_db() (TEMP/attached database not modelled)` | 5 | 3 | SELECT 5 | `SELECT * FROM aux.sqlite_stat1;` |
| 38 | `vm: CREATE INDEX target not modelled` | 5 | 5 | CREATE INDEX 5 | `CREATE INDEX i ON t2(a);` |
| 39 | `vm: there is already a table of that name` | 5 | 3 | CREATE INDEX 5 | `CREATE INDEX foo ON t(c)` |
| 40 | `vm: parameters in an index expression` | 5 | 5 | CREATE INDEX 5 | `CREATE INDEX i ON t(x) WHERE ?1;` |
| 41 | `vm: non-constant DEFAULT` | 4 | 3 | INSERT 4 | `INSERT INTO t DEFAULT VALUES` |
| 42 | `vm: unknown collation` | 4 | 4 | CREATE INDEX 4 | `CREATE INDEX i ON t(a COLLATE nope)` |
| 43 | `vm: index already exists` | 4 | 3 | CREATE INDEX 4 | `CREATE INDEX ix ON t(c)` |
| 44 | `vm: index of the same name` | 4 | 2 | CREATE TABLE 2, CREATE VIEW 2 | `CREATE TABLE ix(a)` |
| 45 | `vm: table_list of a view` | 3 | 3 | PRAGMA 3 | `PRAGMA table_list;` |
| 46 | `vm: non-literal column DEFAULT` | 2 | 2 | SELECT 2 | `SELECT (SELECT max(1)), coalesce(a, 2) FROM t WHERE a IN (SELECT round(1))` |
| 47 | `vm: no such index` | 2 | 2 | DROP 2 | `DROP INDEX nope` |
| 48 | `vm: PRAGMA on an eponymous virtual table` | 2 | 2 | PRAGMA 2 | `PRAGMA table_xinfo(dbstat)` |
| 49 | `vm: ANALYZE temp` | 1 | 1 | ANALYZE 1 | `ANALYZE temp` |
| 50 | `vm: SELECT nested too deeply` | 1 | 1 | SELECT 1 | `SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNI...` |
| 51 | `vm: DEFAULT blob/boolean` | 1 | 1 | SELECT 1 | `SELECT a, b, c, d, e FROM t` |
| 52 | `vm: xInverse of this aggregate` | 1 | 1 | SELECT 1 | `SELECT x, percentile_cont(x,0.25) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER B...` |
| 53 | `vm: no such trigger` | 1 | 1 | DROP 1 | `DROP TRIGGER main.nope` |
| 54 | `router: VM error retried on legacy: wrong number of arguments to function abs()` | 1 | 1 | INSERT 1 | `INSERT INTO t VALUES(1);` |
| 55 | `vm: VACUUM of an attached database` | 1 | 1 | VACUUM 1 | `VACUUM aux` |
| 56 | `vm: DROP of a virtual table` | 1 | 1 | DROP 1 | `DROP TABLE v` |
| 57 | `vm: trigger already exists` | 1 | 1 | CREATE TRIGGER 1 | `create trigger tr2 after delete on t begin select 1; end` |
