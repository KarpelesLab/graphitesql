# VM fallback census

The SQLite-port VM (`src/vm`) is the default engine. A statement it cannot
compile (`Error::Unsupported` from the code generator, or a router
precondition in `src/exec/vm_route.rs` / `vm_route_ddl.rs`) runs on the
legacy executor (`src/exec`). This file is the census of what falls back —
the work list for deleting the legacy executor. As of the last census below,
no statement of the test suite falls back except on connections that pin the
legacy engine on purpose.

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

## Census of 2026-12-10, after the DDL / catalogue port

Two full runs of the suite (`cargo test --all-features`), before and after
the port. Before: 3,360 tests, all passing; 10,719 statements fell back, of
which 8,414 come from connections that pin the legacy engine on purpose
(`VM disabled on the connection`), leaving **2,305**. After: 3,368 tests
(one failure in that run, `compat_tails::collations_resolve_lazily`, fixed
since: a stored definition naming an unregistered collation is modelled
again); 8,779 fell back, 8,414 on purpose, leaving **365**.

| reason | before | after |
|--------|-------:|------:|
| `vm: CREATE TABLE shape not ported` | 1,038 | 0 |
| `router: VM error retried on legacy: catalogue gap (no such table / app function arity)` | 603 | 0 |
| `vm: trigger shape not checked` | 69 | 19 |
| `router: session pre-update hook on a WITHOUT ROWID write` | 28 | 0 |
| `vm: PRAGMA on an unmodelled table` | 27 | 4 |
| `vm: ADD COLUMN shape not ported` | 23 | 1 |
| `vm: CREATE INDEX shape not ported` | 19 | 0 |
| `vm: no such table` (CREATE TRIGGER / DROP) | 18 | 0 |
| `router: PRAGMA case_sensitive_like=ON` | 18 | 18 |
| `vm: functions in index / generated expressions` | 17 | 0 |
| `no VM route` | 14 | 8 |
| `vm: DML on internal tables` | 13 | 0 |
| `vm: table functions in FROM` | 12 | 0 |
| `vm: reserved object name` | 12 | 0 |
| `vm: subqueries in schema expressions` | 11 | 0 |
| `vm: qualified column in an index` | 10 | 0 |
| `vm: table already exists` / `view already exists` / `index of the same name` / `there is already a table of that name` / `index already exists` / `trigger already exists` | 28 | 0 |
| `vm: cannot locate the object name` / `DDL without its context` (EXPLAIN QUERY PLAN of DDL) | 9 | 0 |
| `vm: DROP shape not ported` / `no such index` / `no such trigger` | 11 | 0 |
| `vm: trigger timing / target mismatch` | 7 | 0 |
| `vm: PRAGMA table_info shape not ported` / `PRAGMA on an eponymous virtual table` / `table_list of a view` | 11 | 0 |
| `vm: parameters in an index expression` / `unknown collation` / `CREATE INDEX target not modelled` | 14 | 0 |
| `router: vm_a_db() (TEMP/attached database not modelled)` | 5 | 0 |

What changed:

- **CREATE TABLE** (build.c): the parse actions run in source order on the
  VM's table builder (`vm::schema::build_table`) with SQLite's errors —
  duplicate / too many columns, non-constant DEFAULT, PRIMARY KEY /
  AUTOINCREMENT / generated-column rules, collations, `foreign key on X
  should reference only one column of table %T`, the implied indexes'
  `no such column` and `conflicting ON CONFLICT clauses` — then
  `sqlite3EndTable`: STRICT datatypes, WITHOUT ROWID (BLOBKEY table
  b-tree, the PRIMARY KEY index's code skipped by its `OP_Goto`, the
  INTEGER PRIMARY KEY index authorized), CHECK and generated-column name
  resolution (`sqlite3ResolveNotValid` for subqueries, parameters, the `.`
  operator and non-deterministic functions), the non-generated column count
  and the `OP_SqlExec` `SELECT*FROM` that catches generated-column cycles;
  `unknown table option` with EndTable's precedence when it is last.
- **CREATE INDEX**, **DROP TABLE / INDEX / TRIGGER / VIEW**, **CREATE VIEW**,
  **CREATE VIRTUAL TABLE**: SQLite's errors (`may not be indexed`, `views
  may not be indexed`, `unsupported use of NULLS`, `there is already a
  table named`, `index … already exists`, `may not be dropped`, `use DROP
  VIEW to delete view`, `no such index: %S`, the constraint-index refusal,
  reserved names, `%s %T already exists` with its caret).
- **CREATE TRIGGER** (trigger.c / parse.y): sqlite3BeginTrigger's errors,
  the body grammar (WITH before a DML step, DEFAULT VALUES, INDEXED BY / NOT
  INDEXED, RETURNING, ORDER BY / LIMIT, qualified targets outside TEMP) and
  SQLITE_LIMIT_TRIGGER_STEPS.
- **ALTER TABLE … ADD COLUMN** (sqlite3AlterFinishAddColumn): the column's
  parse actions on a copy of the table, `Cannot add a PRIMARY KEY / UNIQUE
  column`, `cannot add rowid alias`, and sqlite3ErrorIfNotEmpty's nested
  `SELECT sqlite_fail(…)` (new internal `sqlite_fail()`).
- **Catalogue**: the VM's `no such table` is authoritative (the router no
  longer retries it on legacy): a missing FROM table is only an error when
  selectExpander looks it up (an unused CTE is not analyzed), eponymous
  virtual tables are found under any qualifier, application functions may
  overload a built-in name at another arity, attached databases load their
  `sqlite_stat1` and reach the EXPLAIN QUERY PLAN planner.
- **DML on catalog tables**: only the schema table is read-only
  (`sqlite3IsReadOnly`); `sqlite_sequence` / `sqlite_stat1` run on the VM.
- **PRAGMA table_info / table_xinfo / table_list**: views (columns and
  declared types through `columnType`), schema tables, virtual and
  eponymous tables, generated and hidden columns; table_list's nCol
  initialization scan, `virtual` and `shadow` types.
- **Table functions**: `cannotBeFunction` (`'t' is not a function`).
- **Session**: the pre-update hook of WITHOUT ROWID tables.
- **EXPLAIN QUERY PLAN** of DDL statements (CTAS from its own program).
- **PRAGMA**: every pragma of pragma.c's table compiles on the VM
  (`src/vm/codegen/pragma.rs`). A setter's compile-time change to `db`
  is recorded on the program (`Vdbe::pragma_effects`) and carried out by
  the router (`exec::vm_route_ddl`); writes through `execute` run there
  too (`Connection::execute_pragma` returns their rows, which the CLI
  prints). `function_list` / `module_list` list the oracle shell's
  `sqlite3BuiltinFunctions` / `db->aFunc` / `db->aModule` in its hash
  order, less what graphitesql lacks: the zipfile/sqlar functions
  (`zipfile`, `zipfile_cds`, `sqlar_compress`, `sqlar_uncompress`: they need
  zlib's deflate); module `zipfile`. (The library has FTS3/FTS4 with fts4aux
  and fts3tokenize, `rtreenode`/`rtreedepth`/`rtreecheck`, `geopoly_debug`,
  the fts5 helpers, `bytecode`, `tables_used`, `sqlite_stmt` and `carray` —
  the oracle's ENABLE_FTS3/FTS4 / BYTECODE_VTAB / STMTVTAB / CARRAY — and the
  shell extensions' pure functions `sha1b`, `is_base85`, `regexpi`,
  `ieee754_to_int` / `ieee754_from_int`; the `graphitesql` shell registers
  the rest as `open_db` does: `sha1_query`, `sha3_agg`, `stmtrand`,
  `strdup`, `lsmode`, `strtod`, `dtostr`, `edit`, the `shell_*` helpers,
  and the `completion` / `fsdir` modules through
  `Connection::register_shell_modules`. `sqlite_stmt.mem` reads 0: the
  allocator figure is the oracle's own.) `page_size = N` and `encoding = …` on a database without content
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

The rows still falling back at the end of that port (case_sensitive_like,
ALTER on TEMP / attached tables, non-DML trigger steps, the ADD COLUMN
constraint scan, `sqlite_dbpage` pragmas, `ANALYZE temp`, `VACUUM
<attached>`) were ported in the next round (below).

Remaining fallbacks after this port, re-measured after the rebase on the
VM-tails / read-path work (3,379 tests, all passing; 8,726 fell back,
8,414 on purpose, leaving **312**):

| # | reason | statements | distinct SQL | kinds | example SQL |
|---|--------|-----------:|-------------:|-------|-------------|
| 1 | `vm: no such (built-in) function` | 111 | 96 | SELECT 82, CREATE TABLE 9, CREATE INDEX 6 | `CREATE TABLE t(a CHECK(unknownfn(a)))` |
| 2 | `vm: table shape not ported` | 75 | 65 | SELECT 39, INSERT 19, DELETE 8 | `INSERT INTO v VALUES(1,5)` |
| 3 | `vm: CREATE VIRTUAL TABLE of this module` | 33 | 20 | CREATE VIRTUAL TABLE 33 | `CREATE VIRTUAL TABLE v USING nomod` |
| 4 | `vm: expression nested too deeply` | 23 | 23 | SELECT 18, INSERT 3, UPDATE 1 | `SELECT 1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+...` |
| 5 | `vm: trigger shape not checked` | 19 | 19 | CREATE TRIGGER 19 | `CREATE TRIGGER tr AFTER INSERT ON t BEGIN PRAGMA foo; END;` |
| 6 | `router: PRAGMA case_sensitive_like=ON` | 18 | 17 | SELECT 18 | `SELECT 'A' LIKE 'a'` |
| 7 | `router: VM error retried on legacy: no such column` | 16 | 5 | INSERT 16 | `INSERT INTO t VALUES(1);` |
| 8 | `no VM route` | 7 | 7 | ALTER TABLE 7 | `ALTER TABLE aux.t ADD COLUMN c INT DEFAULT 7` |
| 9 | `vm: PRAGMA on an unmodelled table` | 4 | 4 | PRAGMA 4 | `PRAGMA table_info(sqlite_dbpage)` |
| 10 | `vm: ADD COLUMN shape not ported` | 1 | 1 | ALTER TABLE 1 | `ALTER TABLE t ADD COLUMN c TEXT DEFAULT 'hi' CHECK(c<>'')` |
| 11 | `vm: ANALYZE temp` | 1 | 1 | ANALYZE 1 | `ANALYZE temp` |
| 12 | `vm: SELECT nested too deeply` | 1 | 1 | SELECT 1 | `SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1 UNI...` |
| 13 | `router: VM error retried on legacy: wrong number of arguments to function abs()` | 1 | 1 | INSERT 1 | `INSERT INTO t VALUES(1);` |
| 14 | `vm: VACUUM of an attached database` | 1 | 1 | VACUUM 1 | `VACUUM aux` |
| 15 | `vm: DROP of a virtual table` | 1 | 1 | DROP 1 | `DROP TABLE v` |

## Census of 2026-12-10, after the DDL / routing / resolution round

Two full runs of the suite (`cargo test --all-features`). Before: the
312 above (3,379 tests, all passing). After: 3,385 tests (one failure in
that run, `vm_parity_tails::authorizer_residuals`, whose allowed census
reason a declined DML on a view had renamed; fixed since); 8,652 fell
back, 8,414 on purpose, leaving **238**.

| reason | before | after |
|--------|-------:|------:|
| `vm: trigger shape not checked` | 19 | 0 |
| `router: PRAGMA case_sensitive_like=ON` | 18 | 0 |
| `router: VM error retried on legacy: no such column` | 16 | 0 |
| `no VM route` (ALTER TABLE on TEMP / attached tables) | 7 | 0 |
| `vm: PRAGMA on an unmodelled table` | 4 | 1 |
| `vm: table shape not ported` (DML on a trigger-less view, the rest unchanged) | 75 | 68 |
| `vm: ADD COLUMN shape not ported` | 1 | 0 |
| `vm: ANALYZE temp` | 1 | 0 |
| `vm: VACUUM of an attached database` | 1 | 0 |
| `router: VM error retried on legacy: wrong number of arguments to function abs()` | 1 | 0 |
| `vm: no such (built-in) function` | 111 | 111 |
| `vm: CREATE VIRTUAL TABLE of this module` | 33 | 33 |
| `vm: expression nested too deeply` / `SELECT nested too deeply` | 24 | 24 |
| `vm: DROP of a virtual table` | 1 | 1 |

(The after run labelled the 10 declined DML-on-view statements `vm: DML on
a view`; they are counted under `table shape not ported` here, the reason
they carry now.)

What changed:

- **PRAGMA case_sensitive_like** (either value) re-registers `like` on the
  connection (`sqlite3RegisterLikeFunctions`): `sqlite3_find_function_db`
  finds the connection's definition first (`SQLITE_UTF8 |
  SQLITE_FUNC_LIKE [| SQLITE_FUNC_CASE]`: not constant, not built-in),
  so the call is never factored out (`Expr::conn_func` tells the
  Parse-less constant walks), is refused in index / generated
  expressions, and the LIKE optimization (`sqlite3IsLikeFunction`) takes
  the wildcards of its compareInfo and plans case-sensitively. The state
  reaches the prepare context, the statement-cache key, EXPLAIN QUERY
  PLAN, nested parses and trigger programs.
- **Trigger bodies**: a step that is not DML (`PRAGMA`, `VACUUM`,
  `EXPLAIN`, `CREATE`, transaction control, …) and an empty body are
  parse.y's `near "X": syntax error`, located.
- **ALTER TABLE ADD COLUMN**: the `pragma_quick_check` constraint scan
  and the typed STRICT DEFAULT check (internal `sqlite_check_type`).
  The statements those prepare at run time suspend the program (the
  `UDF_SUSPEND` mechanism); the router re-reads the catalogs from the
  pagers — the schema the program's `OP_ParseSchema` loaded — runs them
  on the connection and resumes. A program that reloaded a schema and
  then failed bumps the schema generations as `sqlite3RollbackAll` does.
- **ALTER TABLE on TEMP / attached tables** (all four forms): alter.c's
  nested statements address the table's database, `renameReloadSchema`
  reloads it, and the rename functions see every database (`RenameDbs`):
  an object outside TEMP resolves its unqualified names in its own
  database (`sqlite3FixSrcList`), a TEMP object searches TEMP, main,
  then the attached ones. The router runs ALTER in place.
- **Resolution**: `ON CONFLICT(target)` names carry their token offset;
  a trigger program's resolution error keeps the sub-parse's offset
  (none: schema text), so neither is retried on the legacy engine.
  INSERT / UPDATE / DELETE on a view without triggers is
  `sqlite3IsReadOnly`'s "cannot modify %s because it is a view".
- `ANALYZE temp` opens TEMP; `VACUUM <attached>` rebuilds that database,
  and every VACUUM resets all schema generations; PRAGMAs on
  `sqlite_dbpage` (eponymous tables before unknown `sqlite_` names).

Remaining in this area: DML on views with INSTEAD OF triggers (10, the
`table shape not ported` INSERT / UPDATE / DELETE rows on `v` / `vw`),
`PRAGMA table_info` and `DROP TABLE` of a virtual table of an unported
module (2), and an ALTER TABLE that fails inside an explicit transaction
after its schema reload (SQLite keeps the reloaded in-memory schema until
the next reset; graphitesql reloads from the rolled-back pages). The rest
of the table belongs to the missing functions / modules and to the native
stack budget of the code generator.

## Census of 2026-12-10, final round: zero

Two full runs of the suite (`cargo test --all-features`). Before: 3,437
tests, all passing; 8,655 statements fell back, 8,414 of them on
connections that pin the legacy engine (`VM disabled on the connection`),
leaving **241**. After: 3,444 tests (two failures in that run, fixed
since: `soundex` — a function the library has always provided and the
VM now resolves — and a test asserting the legacy engine's silence on an
unknown function in a compound subquery, which SQLite and the VM report);
8,414 statements fell back, every one of them on a pinned connection,
leaving **0**.

| reason | statements | distinct SQL | kinds | after |
|--------|-----------:|-------------:|-------|------:|
| `vm: no such (built-in) function` | 114 | 99 | SELECT 85, CREATE TABLE 9, CREATE INDEX 6, DELETE 6 | 0 |
| `vm: table shape not ported` | 68 | 62 | SELECT 39, INSERT 16, DELETE 6, UPDATE 5 | 0 |
| `vm: CREATE VIRTUAL TABLE of this module` | 33 | 20 | CREATE VIRTUAL TABLE 33 | 0 |
| `vm: expression nested too deeply` | 23 | 23 | SELECT 18, INSERT 3, UPDATE 1, CREATE TABLE 1 | 0 |
| `vm: SELECT nested too deeply` | 1 | 1 | SELECT 1 | 0 |
| `vm: PRAGMA on an unmodelled table` | 1 | 1 | PRAGMA 1 | 0 |
| `vm: DROP of a virtual table` | 1 | 1 | DROP 1 | 0 |

What the rows were, and what changed:

- **Unknown functions** (most of the 114): resolve.c's `no such function:
  X` (with its offset) is the VM's own error (`soundex`, which the
  library provides beyond the oracle's build, resolves); `SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION`
  still lets `EXPLAIN` compile them. The rest were **aggregates registered
  with `Connection::register_aggregate_function`** (`product`, `s`,
  `mysum`, the shell's `sha3_agg`): the code generator finds them after
  the built-ins (`VarList::app_aggs`), `OP_AggStep` / `OP_AggFinal` call
  the accumulator through the function host
  (`Subqueries::new_app_aggregate`), and used as window functions
  (a graphitesql extension: they have no `xValue` / `xInverse`) they take
  window.c's full-scan frame path (`eExclude = TK_NO`), recomputing each
  frame with a fresh accumulator.
- **`table shape not ported`**: DML on views through INSTEAD OF triggers
  (insert.c / update.c / delete.c view paths: `sqlite3ViewGetColumnNames`
  after `sqlite3TriggersExist`, `sqlite3IsReadOnly` with the trigger list,
  `sqlite3MaterializeView` into the ephemeral table — `UPDATE … FROM`
  through `updateFromSelect`'s `SRT_Table` rows of every view column —,
  the view authorization context, `cannot UPSERT a view`, RETURNING; the
  INSTEAD OF triggers are loaded as BEFORE triggers of the view, TEMP ones
  included), and reads / writes of **virtual tables of modules registered
  on the connection** (`VTabModule`: the built-in `series`, the tests'
  `mem` / `kv`).
- **Registered modules** (`crate::vtab::vm_app`): `db->aModule` beside the
  VM's own modules. `CREATE VIRTUAL TABLE` is compiled whatever the module
  (an unknown one is `OP_VCreate`'s `no such module: X`; the program
  carries the connection's modules for it); the schema's virtual tables of
  a registered module are connected when a statement is prepared
  (`VmSchema::with_app_vtabs`). The adapter maps `xBestIndex` (the
  `= > <= < >= MATCH LIKE GLOB` constraints, the plan's `argvIndex` /
  `omit` / `idxNum` / `idxStr` / cost), scans (a `persistent()` module's
  rows are its `<name>_data` table's), `xUpdate` (with a `VTabStore` over
  that table), and `xCreate` / `xDestroy` / `xRename` of the backing
  table. A schema virtual table whose module is missing, or whose
  constructor fails, is `sqlite3VtabCallConnect`'s error wherever SQLite
  calls it (a FROM term, `PRAGMA table_info`, `DROP TABLE`).
- **Deep expressions**: the code generator no longer declines a statement
  past the native-stack budget: it fails it with `Expression tree is too
  large (native stack limit reached)` itself, as the legacy engine did.
  The recursive passes use much less stack per level (debug build: name
  resolution 2.2 KB → 0.95 KB, the expression builder's right-deep chains
  9.8 KB → 1.1 KB, binary-operator code generation 5.9 KB → 1.7 KB,
  BETWEEN chains 6.3 KB → 2.2 KB, UNION ALL arms 9 KB → 2.4 KB; BETWEEN's
  operand copy no longer clones its subtree at every level). In a release
  build every shape of `tests/deep_expr_limits.rs` that the parser accepts
  now compiles on the VM up to SQLite's limits (the five that fail there —
  `subqfrom`, `abs`, `caseelse`, `in`, `cast` — run out of the parser's
  budget first, on either engine); SQLite's own `Expression tree is too
  large (maximum depth 1000)` is the parser's.
- **A failed ALTER TABLE inside a transaction**: SQLite keeps the schema
  its `OP_ParseSchema` reloaded after the statement rollback, so a
  prepare-time check still sees the change (`duplicate column name`) until
  a statement's schema-cookie check (`SQLITE_SCHEMA`) resets it and
  reprepares; the connection does the same (`vm_stale_main`).

The census is zero for the suite. 137 `Unsupported("vm: …")` decline
reasons remain in the code generator and router for shapes the suite does
not exercise (WITHOUT ROWID transfers, `DELETE … LIMIT` — a syntax error in
the oracle —, RETURNING on virtual tables, a virtual table read from a view
or trigger body, …); `GRAPHITESQL_VM_TRACE` reports any that a workload
hits.

Known differences left in this area: the `sqlite3` shell sizes a SELECT's
output from its first prepare, so after the stale schema a `SELECT *` that
SQLite reprepares prints the stale column count there (graphitesql prints
the reprepared one), and an error raised by such a reprepare is a step-time
`Error` in the shell where graphitesql's shell prints `Parse error`.
