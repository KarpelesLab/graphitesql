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

## Census of 2026-12-09 (full suite, VM default)

3220 tests passed, 0 failed. 35,560 statements fell back; 7,739 of them came
from connections that pin the legacy engine on purpose (`set_use_vm(false)`
in the VM-vs-legacy parity tests, reason `VM disabled on the connection`) and
are left out below, leaving **27,821**.

Notes on the big buckets:

- **`PRAGMA not ported`** (10,821) is almost entirely `PRAGMA function_list` /
  `PRAGMA module_list` (5,401 + 5,400), which the `graphitesql` CLI issues at
  start-up (`src/bin/graphitesql.rs`) — once per CLI run in the differential
  tests. Porting those two pragmas empties the bucket. The rest, a handful
  each: `wal_checkpoint`, `user_version`, `mmap_size`, `journal_size_limit`,
  `incremental_vacuum`, `busy_timeout`, `analysis_limit`, `optimize`,
  `application_id`, `case_sensitive_like`.
- **`table shape not ported`** (7,155) is virtual tables: FTS5 (`ft`, `f`:
  6,000+), R-Tree / geopoly and other vtabs. The virtual-table port removes it.
- **`no such table`** (5,312) is the VM catalogue not modelling
  `sqlite_schema` / `sqlite_master` / `sqlite_temp_master` (~4,600 of them),
  eponymous virtual tables (`pragma_table_list`, `pragma_table_info`,
  `dbstat`, `sqlite_dbpage`, `json_each`) and tables of TEMP/attached schemas.
- **`no VM route`** (1,142): mostly `PRAGMA` writes run through `execute`
  (`wal_checkpoint(TRUNCATE)` 484, `foreign_keys` 140, `journal_mode` 85,
  `auto_vacuum`, `query_only`, `page_size`, `secure_delete`,
  `ignore_check_constraints`, `case_sensitive_like`, `recursive_triggers`, …),
  then `CREATE TABLE` / `INDEX` / `VIEW` / `TRIGGER` and `DROP` in a TEMP or
  attached schema, and `CREATE VIRTUAL TABLE` (not routed).
- **`DDL with PRAGMA foreign_keys=ON`** (271): the DDL router declines every
  schema statement while foreign keys are on.

| # | reason | statements | distinct SQL | kinds | example SQL |
|---|--------|-----------:|-------------:|-------|-------------|
| 1 | `vm: PRAGMA not ported` | 10821 | 19 | PRAGMA 10821 | `PRAGMA function_list` |
| 2 | `vm: table shape not ported` | 7155 | 2967 | INSERT 4452, DELETE 1511, SELECT 1136 | `INSERT INTO ft(ft) VALUES('rebuild');` |
| 3 | `router: VM error retried on legacy: no such table` | 5312 | 263 | SELECT 5281, INSERT 13, UPDATE 11 | `SELECT name FROM sqlite_schema` |
| 4 | `no VM route` | 1142 | 301 | PRAGMA 909, CREATE TABLE 117, CREATE VIRTUAL TABLE 38 | `PRAGMA wal_checkpoint(TRUNCATE)` |
| 5 | `vm: CREATE TABLE shape not ported` | 888 | 428 | CREATE TABLE 888 | `CREATE TABLE w(x,y,z, PRIMARY KEY(x,y)) WITHOUT ROWID;` |
| 6 | `vm: table-valued functions in FROM` | 571 | 344 | SELECT 329, INSERT 242 | `SELECT count(*) FROM pragma_table_info('t')` |
| 7 | `router: DDL with PRAGMA foreign_keys=ON` | 271 | 133 | CREATE TABLE 235, PRAGMA 15, CREATE INDEX 8 | `CREATE TABLE p(id INTEGER PRIMARY KEY);` |
| 8 | `vm: DDL without its context` | 246 | 223 | EXPLAIN 224, EXPLAIN QUERY PLAN 22 | `EXPLAIN BEGIN` |
| 9 | `vm: no such (built-in) function` | 239 | 205 | SELECT 224, UPDATE 6, CREATE INDEX 4 | `SELECT  capable('unsafe')` |
| 10 | `vm: EP_FixedCol` | 180 | 180 | SELECT 180 | `SELECT v FROM p JOIN q ON p.id = q.id WHERE q.id = 1` |
| 11 | `vm: table not modelled` | 124 | 2 | PRAGMA 124 | `PRAGMA integrity_check` |
| 12 | `vm: trigger shape not checked` | 123 | 114 | CREATE TRIGGER 123 | `CREATE TRIGGER tr AFTER INSERT ON u BEGIN UPDATE u SET c=1 WHERE c IN (SELECT a FROM t); END;` |
| 13 | `vm: VIRTUAL columns with indexes` | 123 | 15 | SELECT 120, UPDATE 2, EXPLAIN QUERY PLAN 1 | `select rowid, * from gv` |
| 14 | `vm: schema-qualified column` | 64 | 57 | SELECT 34, INSERT 14, UPDATE 11 | `SELECT bad.t.a FROM t` |
| 15 | `router: UPDATE/DELETE ... RETURNING` | 56 | 54 | DELETE 33, UPDATE 23 | `DELETE FROM t RETURNING a` |
| 16 | `vm: foreign keys on this table shape` | 54 | 36 | INSERT 37, DELETE 13, UPDATE 3 | `DELETE FROM p WHERE id=1;` |
| 17 | `vm: view SELECT not checked` | 35 | 26 | CREATE VIEW 35 | `CREATE VIEW v AS SELECT a FROM t WHERE a IN (SELECT a FROM u);` |
| 18 | `router: session pre-update hook on a WITHOUT ROWID write` | 28 | 28 | INSERT 11, UPDATE 9, DELETE 8 | `DELETE FROM t WHERE a=2` |
| 19 | `vm: PRAGMA on an unmodelled table` | 27 | 16 | PRAGMA 27 | `PRAGMA "main".table_info='v'` |
| 20 | `router: VM error retried on legacy: ambiguous column name` | 25 | 20 | SELECT 25 | `SELECT * FROM t, t` |
| 21 | `vm: TEMP trigger on another database` | 24 | 21 | INSERT 12, SELECT 8, UPDATE 2 | `SELECT 'm',* FROM m;` |
| 22 | `vm: ADD COLUMN shape not ported` | 22 | 21 | ALTER TABLE 22 | `ALTER TABLE t ADD COLUMN b NOT NULL` |
| 23 | `vm: expression nested too deeply` | 22 | 22 | SELECT 18, INSERT 3, UPDATE 1 | `INSERT INTO t VALUES(1,1)` |
| 24 | `vm: CREATE INDEX shape not ported` | 19 | 19 | CREATE INDEX 19 | `CREATE INDEX i ON t(rowid)` |
| 25 | `vm: functions in index / generated expressions` | 17 | 17 | CREATE INDEX 17 | `CREATE INDEX i ON t(sum(a));` |
| 26 | `vm: PRAGMA header value shape` | 17 | 16 | PRAGMA 17 | `PRAGMA user_version = abc` |
| 27 | `router: PRAGMA case_sensitive_like=ON` | 16 | 16 | SELECT 16 | `SELECT 'A' LIKE 'a'` |
| 28 | `router: VM error retried on legacy: no such column` | 16 | 5 | INSERT 16 | `INSERT INTO t VALUES(1);` |
| 29 | `vm: no such table` | 15 | 11 | CREATE TRIGGER 10, DROP 5 | `DROP TABLE nope` |
| 30 | `vm: functions / subqueries` | 15 | 12 | EXPLAIN QUERY PLAN 8, INSERT 7 | `EXPLAIN QUERY PLAN INSERT INTO t(b) VALUES((SELECT 5))` |
| 31 | `vm: row-value IN (list)` | 13 | 12 | SELECT 12, DELETE 1 | `SELECT * FROM t WHERE (a, b) IN ((1, 2), (3))` |
| 32 | `vm: INDEXED BY an unknown index` | 12 | 12 | DELETE 6, UPDATE 4, SELECT 2 | `DELETE FROM t INDEXED BY ux` |
| 33 | `vm: subqueries in schema expressions` | 11 | 11 | CREATE INDEX 11 | `CREATE INDEX i5 ON t(x) WHERE (SELECT 1);` |
| 34 | `vm: reserved object name` | 11 | 11 | DROP 8, CREATE INDEX 2, CREATE TRIGGER 1 | `DROP TABLE sqlite_master` |
| 35 | `vm: qualified column in an index` | 10 | 6 | CREATE INDEX 10 | `CREATE INDEX i ON t(t.a)` |
| 36 | `vm: REINDEX shape not ported` | 8 | 6 | REINDEX 8 | `REINDEX nope` |
| 37 | `vm: DROP shape not ported` | 8 | 6 | DROP 8 | `DROP VIEW t` |
| 38 | `vm: table already exists` | 7 | 5 | CREATE TABLE 7 | `CREATE TABLE x(b)` |
| 39 | `vm: trigger timing / target mismatch` | 7 | 5 | CREATE TRIGGER 7 | `CREATE TRIGGER t2 BEFORE INSERT ON vw BEGIN SELECT 1; END` |
| 40 | `vm: PRAGMA table_info shape not ported` | 6 | 1 | PRAGMA 6 | `PRAGMA main.table_xinfo('g')` |
| 41 | `vm: view already exists` | 6 | 4 | CREATE VIEW 6 | `CREATE VIEW x AS SELECT 1` |
| 42 | `vm: there is already a table of that name` | 5 | 3 | CREATE INDEX 5 | `CREATE INDEX vw ON t(c)` |
| 43 | `vm: parameters in an index expression` | 5 | 5 | CREATE INDEX 5 | `CREATE INDEX i1 ON t(x+?);` |
| 44 | `vm: non-constant DEFAULT` | 4 | 3 | INSERT 4 | `INSERT INTO t DEFAULT VALUES` |
| 45 | `vm: CREATE INDEX target not modelled` | 4 | 4 | CREATE INDEX 4 | `CREATE INDEX i ON r(a)` |
| 46 | `vm: index of the same name` | 4 | 2 | CREATE TABLE 2, CREATE VIEW 2 | `CREATE TABLE ix(a)` |
| 47 | `vm: unknown collation` | 3 | 3 | CREATE INDEX 3 | `CREATE INDEX i ON t(a COLLATE nope)` |
| 48 | `vm: index already exists` | 3 | 2 | CREATE INDEX 3 | `CREATE INDEX ix ON t(c)` |
| 49 | `vm: DML on internal tables` | 3 | 3 | DELETE 2, INSERT 1 | `delete from sqlite_stat1` |
| 50 | `vm: attached / temp schemas` | 3 | 3 | REINDEX 3 | `REINDEX temp.x` |
| 51 | `vm: ANALYZE of an unmodelled object` | 2 | 2 | ANALYZE 2 | `ANALYZE nope` |
| 52 | `vm: non-literal column DEFAULT` | 2 | 2 | SELECT 2 | `SELECT d = date('now'), ts = datetime('now') FROM t` |
| 53 | `vm: no such index` | 2 | 2 | DROP 2 | `drop index tc` |
| 54 | `vm: PRAGMA on an eponymous virtual table` | 2 | 2 | PRAGMA 2 | `PRAGMA table_info(dbstat)` |
| 55 | `vm: DROP of a table not modelled` | 2 | 2 | DROP 2 | `DROP TABLE r` |
| 56 | `vm: ANALYZE temp` | 1 | 1 | ANALYZE 1 | `ANALYZE temp` |
| 57 | `router: vm_a_db() (TEMP/attached database not modelled)` | 1 | 1 | SELECT 1 | `SELECT diskused('aux')` |
| 58 | `vm: SELECT nested too deeply` | 1 | 1 | SELECT 1 | `SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNI...` |
| 59 | `vm: DEFAULT blob/boolean` | 1 | 1 | SELECT 1 | `SELECT a, b, c, d, e FROM t` |
| 60 | `vm: SetCookie field` | 1 | 1 | CREATE TABLE 1 | `CREATE TABLE t(a, b)` |
| 61 | `vm: xInverse of this aggregate` | 1 | 1 | SELECT 1 | `SELECT x, percentile_cont(x,0.25) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER B...` |
| 62 | `vm: RENAME of a virtual table` | 1 | 1 | ALTER TABLE 1 | `ALTER TABLE r RENAME TO r2` |
| 63 | `vm: no such trigger` | 1 | 1 | DROP 1 | `DROP TRIGGER main.nope` |
| 64 | `router: VM error retried on legacy: wrong number of arguments to function abs()` | 1 | 1 | INSERT 1 | `INSERT INTO t VALUES(1);` |
| 65 | `vm: trigger already exists` | 1 | 1 | CREATE TRIGGER 1 | `create trigger tr2 after delete on t begin select 1; end` |
| 66 | `router: authorizer IGNORE answer, or a swapped TEMP/attached database` | 1 | 1 | SELECT 1 | `SELECT a, b FROM t` |
