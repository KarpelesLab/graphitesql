/*
** C API behaviour, differential: this program prints a transcript of what
** the library does; tests/capi/run.sh builds it against libgraphitesql and,
** when the SQLite 3.55.0 amalgamation is cached, against the real SQLite,
** and requires the two transcripts to be identical.
**
** Covered:
**   - collations: replacing or deleting a sequence while statements run
**     (SQLITE_BUSY), an index deactivated for a missing sequence staying so
**     until the schema reloads, the collation-needed callback at prepare;
**   - the authorizer calls of the FTS3 / FTS5 modules' internal statements,
**     a denied internal statement failing the module's operation, and an
**     ignored one reading NULL / writing nothing (and what follows); the
**     errors of 'rebuild', ORDER BY rank and the integrity checks then;
**   - PRAGMA journal_mode=OFF on an in-memory database;
**   - what sqlite3_prepare does (it compiles the statement): its errors,
**     the authorizer calls it makes (and a re-prepare at step after the
**     statement expired), the column names and declared types, parameter
**     count and stmt_readonly known before the first step;
**   - the internal statements a virtual table's constructor prepares when
**     a statement being prepared first reaches it (after a rename, a
**     reopen, a failed statement, another connection's schema change),
**     their authorizer calls among the outer statement's, and a denied or
**     ignored one failing the constructor;
**   - extended result codes and messages of errors: SQLITE_CORRUPT_VTAB
**     from FTS3/4, FTS5 and R-Tree shadow-table damage, SQLITE_CORRUPT_INDEX
**     from a row whose index entry is missing, a plain SQLITE_CORRUPT b-tree
**     page reported as SQLite's bare message, SQLITE_ERROR_MISSING_COLLSEQ,
**     SQLITE_CONSTRAINT_COMMITHOOK and SQLITE_CANTOPEN from sqlite3_open_v2;
**   - a SQLITE_OPEN_READONLY connection (SQLITE_READONLY writes, TEMP and
**     BEGIN IMMEDIATE, sqlite3_db_readonly, ATTACH, WAL), missing files,
**     PRAGMA query_only;
**   - sqlite3_exec and sqlite3_get_table running every statement (row-
**     returning PRAGMAs, RETURNING), a callback stopping exec;
**   - PRAGMA writable_schema editing sqlite_schema (and DEFENSIVE, the
**     DBCONFIG, RESET), the catalog reloaded only when SQLite reloads it;
**   - SQLITE_BUSY_SNAPSHOT of a stale WAL read transaction's write;
**   - the result codes of step / reset / finalize (SQLITE_ROW / SQLITE_DONE
**     in sqlite3_errcode, the error finalize returns, legacy prepare).
**   - rows handed out as the program produces them: INSERT / UPDATE /
**     DELETE ... RETURNING halting (committing, the commit hook, changes(),
**     a deferred foreign key, the FTS modules' commit-time statements) only
**     past the last row or at reset / finalize, a pending one holding back
**     other statements' commits and COMMIT; EXPLAIN stepped (a pending
**     EXPLAIN of a write counting as a writer); shared-cache table locks
**     held while a statement is being stepped.
**
**   - file: URIs (modes, errors, immutable, nolock, memory, the
**     sqlite3_uri_* functions, ATTACH), the read-only fallback for a file
**     that cannot be written, SQLITE_READONLY_ROLLBACK;
**
** Usage: api_diff DIR (a scratch directory for database files).
*/
#include "sqlite3.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef SQLITE_OPEN_READWRITE
#define SQLITE_OPEN_READWRITE 0x00000002
#endif
#ifndef SQLITE_OPEN_CREATE
#define SQLITE_OPEN_CREATE 0x00000004
#endif

static char dir[512];

static void path(char *out, size_t n, const char *name) {
  snprintf(out, n, "%s/%s", dir, name);
  remove(out);
}

static int rev(void *a, int n1, const void *z1, int n2, const void *z2) {
  int n = n1 < n2 ? n1 : n2;
  int c = memcmp(z1, z2, n);
  (void)a;
  if (!c) c = n1 - n2;
  return -c;
}

static int ndestroy = 0;
static void destroy(void *p) {
  (void)p;
  ndestroy++;
}

/* Print every row of `sql`, columns separated by '|'. */
static void rows(sqlite3 *db, const char *sql) {
  sqlite3_stmt *s;
  int rc = sqlite3_prepare_v2(db, sql, -1, &s, 0);
  printf("  [%s]\n", sql);
  if (rc) {
    printf("    prepare rc=%d %s\n", rc, sqlite3_errmsg(db));
    return;
  }
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
    int i;
    printf("    ");
    for (i = 0; i < sqlite3_column_count(s); i++) {
      const unsigned char *t = sqlite3_column_text(s, i);
      printf("%s%s", i ? "|" : "", t ? (const char *)t : "NULL");
    }
    printf("\n");
  }
  if (rc != SQLITE_DONE) printf("    step rc=%d %s\n", rc, sqlite3_errmsg(db));
  sqlite3_finalize(s);
}

static void exec(sqlite3 *db, const char *sql) {
  char *err = 0;
  int rc = sqlite3_exec(db, sql, 0, 0, &err);
  if (rc) printf("  exec rc=%d %s\n", rc, err ? err : "");
  sqlite3_free(err);
}

static void coll(sqlite3 *db, const char *what, const char *name, int enc,
                 int remove_it) {
  int rc = sqlite3_create_collation_v2(db, name, enc, 0, remove_it ? 0 : rev,
                                       remove_it ? 0 : destroy);
  printf("  %s: rc=%d", what, rc);
  if (rc) printf(" ext=%d %s", sqlite3_extended_errcode(db), sqlite3_errmsg(db));
  printf("\n");
}

static void needed(void *a, sqlite3 *db, int enc, const char *z) {
  printf("  needed %s enc=%d\n", z, enc);
  if (a && strcmp(z, "late") == 0)
    sqlite3_create_collation(db, z, SQLITE_UTF8, 0, rev);
}

static void collations(void) {
  sqlite3 *db, *db2;
  sqlite3_stmt *s;
  int rc;
  char file[600];
  printf("collations: busy\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2), (3, 4);");
  sqlite3_prepare_v2(db, "SELECT a FROM t", -1, &s, 0);
  coll(db, "new x, idle", "x", SQLITE_UTF8, 0);
  printf("  step %d\n", sqlite3_step(s));
  coll(db, "new y", "y", SQLITE_UTF8, 0);
  coll(db, "replace x", "x", SQLITE_UTF8, 0);
  coll(db, "remove X", "X", SQLITE_UTF8, 1);
  coll(db, "x utf16le", "x", SQLITE_UTF16LE, 0);
  coll(db, "nocase", "nocase", SQLITE_UTF8, 0);
  coll(db, "binary utf16be", "binary", SQLITE_UTF16BE, 0);
  coll(db, "rtrim utf16be", "rtrim", SQLITE_UTF16BE, 0);
  coll(db, "remove missing", "zz", SQLITE_UTF8, 1);
  printf("  destroyed %d\n", ndestroy);
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) {}
  printf("  done %d\n", rc);
  coll(db, "replace x after done", "x", SQLITE_UTF8, 0);
  sqlite3_reset(s);
  printf("  step %d\n", sqlite3_step(s));
  sqlite3_reset(s);
  coll(db, "replace x after reset", "x", SQLITE_UTF8, 0);
  sqlite3_finalize(s);
  /* A statement that failed no longer counts. */
  sqlite3_prepare_v2(db, "SELECT abs(-9223372036854775807-1)", -1, &s, 0);
  printf("  step %d\n", sqlite3_step(s));
  coll(db, "replace x after error", "x", SQLITE_UTF8, 0);
  sqlite3_finalize(s);
  printf("  destroyed %d\n", ndestroy);

  printf("collations: deactivated index\n");
  coll(db, "mc", "mc", SQLITE_UTF8, 0);
  exec(db, "CREATE INDEX i ON t(a COLLATE mc)");
  rows(db, "EXPLAIN QUERY PLAN SELECT a FROM t");
  coll(db, "remove mc", "mc", SQLITE_UTF8, 1);
  rows(db, "EXPLAIN QUERY PLAN SELECT a FROM t");
  rows(db, "SELECT a FROM t ORDER BY a");
  coll(db, "mc again", "mc", SQLITE_UTF8, 0);
  rows(db, "EXPLAIN QUERY PLAN SELECT a FROM t");
  exec(db, "CREATE TABLE u(z)");
  rows(db, "EXPLAIN QUERY PLAN SELECT a FROM t");
  rows(db, "SELECT a FROM t ORDER BY a COLLATE mc");
  sqlite3_close(db);

  /* Another connection's schema change reloads the schema. */
  path(file, sizeof file, "coll.db");
  sqlite3_open(file, &db);
  sqlite3_open(file, &db2);
  coll(db, "mc", "mc", SQLITE_UTF8, 0);
  exec(db, "CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2), (3, 4);"
           "CREATE INDEX i ON t(a COLLATE mc);");
  rows(db2, "EXPLAIN QUERY PLAN SELECT a FROM t");
  coll(db2, "mc on db2", "mc", SQLITE_UTF8, 0);
  rows(db2, "EXPLAIN QUERY PLAN SELECT a FROM t");
  exec(db, "CREATE TABLE u(z)");
  rows(db2, "SELECT count(*) FROM u");
  rows(db2, "EXPLAIN QUERY PLAN SELECT a FROM t");
  sqlite3_close(db2);
  sqlite3_close(db);

  printf("collations: needed at prepare\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE TABLE t(a); INSERT INTO t VALUES('a'), ('b');");
  sqlite3_collation_needed(db, 0, needed);
  rc = sqlite3_prepare_v2(db, "SELECT a FROM t ORDER BY a COLLATE nope", -1, &s, 0);
  printf("  prepared rc=%d %s stmt=%s\n", rc, rc ? sqlite3_errmsg(db) : "",
         s ? "yes" : "no");
  if (!rc) sqlite3_finalize(s);
  rc = sqlite3_prepare_v2(db, "UPDATE t SET a = a WHERE a > 'a' COLLATE nope2", -1, &s, 0);
  printf("  prepared rc=%d %s\n", rc, rc ? sqlite3_errmsg(db) : "");
  if (!rc) sqlite3_finalize(s);
  sqlite3_collation_needed(db, (void *)1, needed);
  rc = sqlite3_prepare_v2(db, "SELECT a FROM t ORDER BY a COLLATE late", -1, &s, 0);
  printf("  prepared rc=%d\n", rc);
  if (!rc) {
    while (sqlite3_step(s) == SQLITE_ROW)
      printf("    %s\n", (const char *)sqlite3_column_text(s, 0));
    sqlite3_finalize(s);
  }
  sqlite3_close(db);
}

static void journal_mode(void) {
  sqlite3 *db;
  int on = 1;
  printf("journal_mode\n");
  sqlite3_open(":memory:", &db);
  rows(db, "PRAGMA journal_mode=OFF");
  rows(db, "PRAGMA journal_mode");
  rows(db, "PRAGMA journal_mode=wal");
  rows(db, "PRAGMA journal_mode=memory");
  sqlite3_db_config(db, SQLITE_DBCONFIG_DEFENSIVE, 1, &on);
  rows(db, "PRAGMA journal_mode=OFF");
  sqlite3_close(db);
}

static void readonly(void) {
  static const char *sqls[] = {
    "SELECT 1", "SELECT * FROM t", "VALUES(1)",
    "WITH x AS (SELECT 1) SELECT * FROM x", "INSERT INTO t VALUES(1)",
    "INSERT INTO t VALUES(1) RETURNING a", "UPDATE t SET a=1", "DELETE FROM t",
    "WITH x AS (SELECT 1) DELETE FROM t", "REPLACE INTO t VALUES(2)",
    "CREATE TABLE u(x)", "CREATE TABLE IF NOT EXISTS t(a)",
    "CREATE TEMP TABLE tt(x)", "CREATE INDEX i ON t(a)", "DROP TABLE t",
    "DROP TABLE IF EXISTS nosuch", "CREATE VIEW v AS SELECT 1",
    "ALTER TABLE t ADD COLUMN b", "BEGIN", "BEGIN IMMEDIATE", "COMMIT",
    "ROLLBACK", "SAVEPOINT s", "RELEASE s", "END", "ATTACH ':memory:' AS aux",
    "DETACH aux", "PRAGMA user_version", "PRAGMA user_version=5",
    "PRAGMA journal_mode", "PRAGMA journal_mode=delete", "PRAGMA table_info(t)",
    "PRAGMA foreign_keys=ON", "PRAGMA foreign_keys", "PRAGMA cache_size=10",
    "PRAGMA integrity_check", "PRAGMA wal_checkpoint", "PRAGMA optimize",
    "PRAGMA schema_version", "PRAGMA case_sensitive_like=1", "VACUUM",
    "ANALYZE", "REINDEX", "EXPLAIN SELECT 1", "EXPLAIN INSERT INTO t VALUES(1)",
    "EXPLAIN QUERY PLAN INSERT INTO t VALUES(1)", "EXPLAIN CREATE TABLE z(a)",
    "SELECT * FROM f", "SELECT * FROM f WHERE f MATCH 'x'",
    "INSERT INTO f VALUES('x')", "INSERT INTO f(f) VALUES('optimize')",
    "SELECT optimize(f3) FROM f3 LIMIT 1", 0};
  sqlite3 *db;
  int i;
  printf("stmt_readonly\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE TABLE t(a); CREATE VIRTUAL TABLE f USING fts5(a);"
           "CREATE VIRTUAL TABLE f3 USING fts4(a);");
  for (i = 0; sqls[i]; i++) {
    sqlite3_stmt *s = 0;
    int rc = sqlite3_prepare_v2(db, sqls[i], -1, &s, 0);
    if (rc) printf("  %s: prepare rc=%d\n", sqls[i], rc);
    else printf("  %s: %d\n", sqls[i], sqlite3_stmt_readonly(s));
    sqlite3_finalize(s);
  }
  sqlite3_close(db);
}

/* An authorizer denying action `deny_code` on the object named `deny_name`
** (its first or second argument). */
static int deny_code;
static const char *deny_name;
static int deny_answer = SQLITE_DENY;
static int deny_auth(void *p, int code, const char *a1, const char *a2,
                     const char *db, const char *ctx) {
  (void)p; (void)db; (void)ctx;
  if (deny_name && code == deny_code &&
      ((a1 && !strcmp(a1, deny_name)) || (a2 && !strcmp(a2, deny_name))))
    return deny_answer;
  return SQLITE_OK;
}

/* Each case denies (`answer` SQLITE_DENY) or ignores (SQLITE_IGNORE) one
** action of the modules' internal statements. */
static void fts_denied(int answer) {
  static const struct { const char *mod; int code; const char *name; } cases[] = {
    {"fts5", SQLITE_READ, "f_content"}, {"fts5", SQLITE_INSERT, "f_content"},
    {"fts5", SQLITE_DELETE, "f_content"}, {"fts5", SQLITE_READ, "f_docsize"},
    {"fts5", SQLITE_INSERT, "f_docsize"}, {"fts5", SQLITE_READ, "f_config"},
    {"fts5", SQLITE_READ, "f_idx"}, {"fts5", SQLITE_INSERT, "f_idx"},
    {"fts5", SQLITE_PRAGMA, "data_version"}, {"fts5", SQLITE_FUNCTION, "bm25"},
    {"fts5", SQLITE_ALTER_TABLE, "f_data"},
    {"fts4", SQLITE_READ, "f_content"}, {"fts4", SQLITE_INSERT, "f_content"},
    {"fts4", SQLITE_DELETE, "f_content"}, {"fts4", SQLITE_READ, "f_segdir"},
    {"fts4", SQLITE_INSERT, "f_segdir"}, {"fts4", SQLITE_READ, "f_segments"},
    {"fts4", SQLITE_INSERT, "f_stat"}, {"fts4", SQLITE_PRAGMA, "page_size"},
    {"fts4", SQLITE_SAVEPOINT, "fts3"}, {"fts4", SQLITE_FUNCTION, "max"},
    {"fts4", SQLITE_ALTER_TABLE, "f_segdir"}, {0, 0, 0}};
  static const char *fts5_sql[] = {
    "SELECT * FROM f WHERE f MATCH 'y'",
    "SELECT * FROM f WHERE f MATCH 'y' ORDER BY rank", "INSERT INTO f VALUES('w')",
    "SELECT * FROM f", "UPDATE f SET a='q' WHERE rowid=2",
    "DELETE FROM f WHERE rowid=1", "INSERT INTO f(f) VALUES('integrity-check')",
    "INSERT INTO f(f) VALUES('rebuild')", "ALTER TABLE f RENAME TO g", 0};
  static const char *fts4_sql[] = {
    "SELECT * FROM f WHERE f MATCH 'y'", "INSERT INTO f VALUES('w')",
    "SELECT * FROM f", "UPDATE f SET a='q' WHERE rowid=2",
    "DELETE FROM f WHERE rowid=1", "SELECT optimize(f) FROM f LIMIT 1",
    "INSERT INTO f(f) VALUES('rebuild')", "ALTER TABLE f RENAME TO g", 0};
  int i, j;
  printf("fts: %s internal statements\n",
         answer == SQLITE_DENY ? "denied" : "ignored");
  deny_answer = answer;
  for (i = 0; cases[i].mod; i++) {
    sqlite3 *db;
    char sql[200];
    const char **q = strcmp(cases[i].mod, "fts5") ? fts4_sql : fts5_sql;
    sqlite3_open(":memory:", &db);
    snprintf(sql, sizeof sql,
             "CREATE VIRTUAL TABLE f USING %s(a);"
             "INSERT INTO f VALUES('x y'); INSERT INTO f VALUES('y z');",
             cases[i].mod);
    exec(db, sql);
    printf(" %s: deny %d %s\n", cases[i].mod, cases[i].code, cases[i].name);
    deny_code = cases[i].code;
    deny_name = cases[i].name;
    sqlite3_set_authorizer(db, deny_auth, 0);
    for (j = 0; q[j]; j++) rows(db, q[j]);
    sqlite3_set_authorizer(db, 0, 0);
    rows(db, "SELECT name FROM sqlite_schema WHERE type='table' ORDER BY 1");
    sqlite3_close(db);
  }
}

/* An authorizer printing its calls (and denying `log_deny_code` on
** `log_deny_name`, answering `log_deny_rc`). */
static int log_deny_code = -1, log_deny_rc = SQLITE_DENY;
static const char *log_deny_name;
static int log_auth(void *p, int code, const char *a1, const char *a2,
                    const char *db, const char *ctx) {
  int r = SQLITE_OK;
  (void)p;
  if (code == log_deny_code &&
      (!log_deny_name || (a1 && !strcmp(a1, log_deny_name)) ||
       (a2 && !strcmp(a2, log_deny_name))))
    r = log_deny_rc;
  printf("      auth %d %s %s %s %s -> %d\n", code, a1 ? a1 : "NULL",
         a2 ? a2 : "NULL", db ? db : "NULL", ctx ? ctx : "NULL", r);
  return r;
}

/* The statement's metadata, known from its prepare. */
static void stmt_meta(sqlite3_stmt *s) {
  int i, n = sqlite3_column_count(s);
  printf("    cols=%d params=%d ro=%d:", n, sqlite3_bind_parameter_count(s),
         sqlite3_stmt_readonly(s));
  for (i = 0; i < n; i++) {
    const char *d = sqlite3_column_decltype(s, i);
    printf(" %s/%s", sqlite3_column_name(s, i), d ? d : "NULL");
  }
  printf("\n");
}

/* Prepare `sql` (printing its authorizer calls), print its metadata, then
** step it to the end. */
static void prep_step(sqlite3 *db, const char *sql) {
  sqlite3_stmt *s = 0;
  int rc;
  printf("  [%s]\n    prepare\n", sql);
  rc = sqlite3_prepare_v2(db, sql, -1, &s, 0);
  if (rc) {
    printf("    prepare rc=%d %s\n", rc, sqlite3_errmsg(db));
    return;
  }
  stmt_meta(s);
  printf("    step\n");
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
    int i;
    printf("     ");
    for (i = 0; i < sqlite3_column_count(s); i++) {
      const unsigned char *t = sqlite3_column_text(s, i);
      printf(" %s", t ? (const char *)t : "NULL");
    }
    printf("\n");
  }
  if (rc != SQLITE_DONE) printf("    step rc=%d %s\n", rc, sqlite3_errmsg(db));
  stmt_meta(s);
  sqlite3_finalize(s);
}

static void prepare_time(void) {
  static const char *sqls[] = {
    "SELECT * FROM nosuch", "SELECT nocol FROM t", "SELECT nofunc(a) FROM t",
    "SELECT a, b AS bb, a+1, ?3, :x FROM t", "SELECT 1 +", "SELEC 1",
    "SELECT * FROM t, t", "SELECT a FROM t UNION SELECT a, b FROM t",
    "SELECT count(*) FROM t", "WITH c AS (SELECT 1 AS z) SELECT * FROM c",
    "VALUES(1,2)", "INSERT INTO nosuch VALUES(1)", "INSERT INTO t(zz) VALUES(1)",
    "INSERT INTO t VALUES(?, ?)", "INSERT INTO t VALUES(1,2) RETURNING a, b*2 AS q",
    "UPDATE nosuch SET a=1", "UPDATE t SET zz=1", "UPDATE t SET a=a+1 RETURNING *",
    "DELETE FROM nosuch", "DELETE FROM t WHERE zz", "DELETE FROM t WHERE a=5 RETURNING b",
    "CREATE TABLE t(x)", "CREATE TABLE IF NOT EXISTS t(x)",
    "CREATE TABLE u(x INTEGER, y TEXT)", "CREATE INDEX i1 ON nosuch(a)",
    "CREATE INDEX i1 ON t(zz)", "CREATE INDEX i2 ON t(a)", "DROP TABLE nosuch",
    "DROP TABLE IF EXISTS nosuch", "DROP INDEX nosuch", "DROP VIEW nosuch",
    "DROP TRIGGER nosuch", "CREATE VIEW v AS SELECT * FROM nosuch",
    "CREATE VIEW v1 AS SELECT a, b FROM t", "SELECT * FROM v1",
    "CREATE TRIGGER tr AFTER INSERT ON nosuch BEGIN SELECT 1; END",
    "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
    "ALTER TABLE nosuch ADD COLUMN c", "ALTER TABLE t ADD COLUMN c",
    "ALTER TABLE u RENAME TO u2", "ALTER TABLE u2 RENAME TO u",
    "ALTER TABLE t RENAME COLUMN zz TO y", "ALTER TABLE t DROP COLUMN c",
    "DROP VIEW v", "PRAGMA table_info(t)", "PRAGMA table_info(nosuch)",
    "PRAGMA user_version", "PRAGMA user_version=3", "PRAGMA nosuchpragma",
    "PRAGMA foreign_keys", "PRAGMA integrity_check", "PRAGMA journal_mode",
    "ANALYZE", "ANALYZE nosuch", "REINDEX", "REINDEX nosuch", "VACUUM nosuch",
    "ATTACH ':memory:' AS aux", "DETACH aux", "DETACH nosuch", "BEGIN", "COMMIT",
    "COMMIT", "SAVEPOINT sp", "RELEASE sp", "RELEASE nosuch", "ROLLBACK",
    "EXPLAIN QUERY PLAN SELECT a FROM t", "EXPLAIN SELECT * FROM nosuch",
    "CREATE VIRTUAL TABLE f USING fts5(a)", "CREATE VIRTUAL TABLE g USING nosuchmod(a)",
    0};
  sqlite3 *db, *db2;
  sqlite3_stmt *s1, *s2;
  char file[600];
  int i, rc;
  printf("prepare: compile\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE TABLE t(a INTEGER, b TEXT, zz); INSERT INTO t VALUES(1,'x',0);");
  sqlite3_set_authorizer(db, log_auth, 0);
  for (i = 0; sqls[i]; i++) prep_step(db, sqls[i]);
  sqlite3_close(db);

  printf("prepare: denied\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE TABLE t(a INTEGER, b TEXT, zz); INSERT INTO t VALUES(1,'x',0);");
  sqlite3_set_authorizer(db, log_auth, 0);
  log_deny_code = SQLITE_READ;
  log_deny_name = "b";
  prep_step(db, "SELECT * FROM t");
  log_deny_rc = SQLITE_IGNORE;
  prep_step(db, "SELECT * FROM t");
  log_deny_rc = SQLITE_DENY;
  log_deny_code = SQLITE_INSERT;
  log_deny_name = "t";
  prep_step(db, "INSERT INTO t VALUES(1,2,3)");
  log_deny_code = SQLITE_CREATE_TABLE;
  log_deny_name = 0;
  prep_step(db, "CREATE TABLE q(a)");
  log_deny_code = SQLITE_PRAGMA;
  prep_step(db, "PRAGMA user_version");
  log_deny_code = SQLITE_TRANSACTION;
  prep_step(db, "BEGIN");
  log_deny_code = -1;
  sqlite3_close(db);

  printf("prepare: before the previous statement ran\n");
  sqlite3_open(":memory:", &db);
  sqlite3_set_authorizer(db, log_auth, 0);
  rc = sqlite3_prepare_v2(db, "CREATE TABLE x(a)", -1, &s1, 0);
  printf("  p1 rc=%d\n", rc);
  rc = sqlite3_prepare_v2(db, "INSERT INTO x VALUES(1)", -1, &s2, 0);
  printf("  p2 rc=%d %s\n", rc, rc ? sqlite3_errmsg(db) : "");
  printf("  step1 %d\n", sqlite3_step(s1));
  if (s2) {
    printf("  step2 %d %s\n", sqlite3_step(s2), sqlite3_errmsg(db));
    sqlite3_finalize(s2);
  }
  sqlite3_finalize(s1);
  printf(" expired by DDL\n");
  rc = sqlite3_prepare_v2(db, "SELECT a FROM x", -1, &s1, 0);
  printf("  p rc=%d\n", rc);
  exec(db, "CREATE TABLE y(b)");
  printf("  step %d\n", sqlite3_step(s1));
  sqlite3_reset(s1);
  printf("  step after reset %d\n", sqlite3_step(s1));
  sqlite3_finalize(s1);
  printf(" not expired by DDL (no schema read)\n");
  rc = sqlite3_prepare_v2(db, "SELECT 1", -1, &s1, 0);
  printf("  p rc=%d\n", rc);
  exec(db, "CREATE TABLE y2(b)");
  printf("  step %d\n", sqlite3_step(s1));
  sqlite3_finalize(s1);
  printf(" expired by set_authorizer\n");
  rc = sqlite3_prepare_v2(db, "INSERT INTO x VALUES(2)", -1, &s1, 0);
  printf("  p rc=%d\n", rc);
  sqlite3_set_authorizer(db, log_auth, 0);
  printf("  step %d\n", sqlite3_step(s1));
  sqlite3_reset(s1);
  printf("  step %d\n", sqlite3_step(s1));
  sqlite3_finalize(s1);
  printf(" table dropped before step\n");
  rc = sqlite3_prepare_v2(db, "SELECT a FROM x", -1, &s1, 0);
  printf("  p rc=%d\n", rc);
  exec(db, "DROP TABLE x");
  rc = sqlite3_step(s1);
  printf("  step %d %s\n", rc, sqlite3_errmsg(db));
  sqlite3_finalize(s1);
  sqlite3_close(db);

  printf("prepare: another connection's schema change\n");
  path(file, sizeof file, "prep.db");
  sqlite3_open(file, &db);
  sqlite3_open(file, &db2);
  exec(db, "CREATE TABLE t(a)");
  sqlite3_set_authorizer(db2, log_auth, 0);
  rc = sqlite3_prepare_v2(db2, "SELECT * FROM t", -1, &s1, 0);
  printf("  p rc=%d\n", rc);
  exec(db, "CREATE TABLE u(b)");
  rc = sqlite3_prepare_v2(db2, "SELECT * FROM u", -1, &s2, 0);
  printf("  p2 rc=%d %s\n", rc, rc ? sqlite3_errmsg(db2) : "");
  printf("  step %d\n", sqlite3_step(s1));
  sqlite3_finalize(s1);
  sqlite3_finalize(s2);
  exec(db, "CREATE TABLE w(c)");
  rc = sqlite3_prepare_v2(db2, "SELECT * FROM t", -1, &s1, 0);
  printf("  p3 rc=%d\n", rc);
  printf("  step %d\n", sqlite3_step(s1));
  sqlite3_finalize(s1);
  sqlite3_close(db2);
  sqlite3_close(db);
}

/* Prepare and step `sql`, the authorizer calls printed in between. */
static void vt_run(sqlite3 *db, const char *sql) {
  sqlite3_stmt *s = 0;
  int rc;
  printf("  [%s]\n    prepare\n", sql);
  rc = sqlite3_prepare_v2(db, sql, -1, &s, 0);
  if (rc) {
    printf("    prepare rc=%d %s\n", rc, sqlite3_errmsg(db));
    return;
  }
  printf("    step\n");
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
    int i;
    printf("     ");
    for (i = 0; i < sqlite3_column_count(s); i++) {
      const unsigned char *t = sqlite3_column_text(s, i);
      printf(" %s", t ? (const char *)t : "NULL");
    }
    printf("\n");
  }
  if (rc != SQLITE_DONE) printf("    step rc=%d %s\n", rc, sqlite3_errmsg(db));
  sqlite3_finalize(s);
}

static void vtab_connect_scenario(const char *mod) {
  static const char *firsts[] = {
    "PRAGMA table_info(f)", "DELETE FROM f WHERE rowid=99",
    "UPDATE f SET a='k' WHERE rowid=99", "CREATE VIEW vf AS SELECT * FROM f",
    "SELECT * FROM vf", "SELECT * FROM (SELECT a FROM f) WHERE a='q'",
    "SELECT (SELECT count(*) FROM f)", "SELECT f.a FROM zz, f",
    "EXPLAIN QUERY PLAN SELECT * FROM f", "ALTER TABLE f RENAME TO f2",
    "DROP TABLE f2", 0};
  sqlite3 *db, *db2;
  char file[600], sql[300];
  int i;
  snprintf(sql, sizeof sql, "vt_%s.db", mod);
  path(file, sizeof file, sql);
  printf("vtab connect: %s\n", mod);
  sqlite3_open(file, &db);
  snprintf(sql, sizeof sql,
           "CREATE VIRTUAL TABLE f USING %s(a, b); INSERT INTO f VALUES('x y','z');",
           mod);
  exec(db, sql);
  sqlite3_set_authorizer(db, log_auth, 0);
  printf(" created in this connection\n");
  vt_run(db, "SELECT * FROM f WHERE f MATCH 'x'");
  printf(" rename\n");
  vt_run(db, "ALTER TABLE f RENAME TO g");
  vt_run(db, "SELECT * FROM g WHERE g MATCH 'x'");
  vt_run(db, "INSERT INTO g VALUES('p q','r')");
  vt_run(db, "ALTER TABLE g RENAME TO f");
  vt_run(db, "INSERT INTO f VALUES('p q','r')");
  printf(" failed DDL\n");
  vt_run(db, "CREATE VIRTUAL TABLE h USING nosuchmod(a)");
  vt_run(db, "SELECT * FROM f WHERE f MATCH 'x'");
  printf(" failed statement of the table\n");
  vt_run(db, "INSERT INTO f(f) VALUES('nosuchcmd')");
  vt_run(db, "SELECT * FROM f WHERE f MATCH 'x'");
  vt_run(db, "INSERT INTO f(rowid, a) VALUES(1, 'dup')");
  vt_run(db, "SELECT * FROM f WHERE f MATCH 'x'");
  printf(" another connection's schema change\n");
  sqlite3_open(file, &db2);
  exec(db2, "CREATE TABLE other(x)");
  sqlite3_close(db2);
  vt_run(db, "SELECT * FROM f WHERE f MATCH 'x'");
  printf(" own DDL\n");
  vt_run(db, "CREATE TABLE zz(a)");
  vt_run(db, "SELECT count(*) FROM f");
  sqlite3_close(db);
  for (i = 0; firsts[i]; i++) {
    sqlite3_open(file, &db);
    sqlite3_set_authorizer(db, log_auth, 0);
    printf(" first statement after open\n");
    vt_run(db, firsts[i]);
    vt_run(db, "SELECT count(*) FROM f");
    sqlite3_close(db);
  }
}

static void vtab_connect_denied(const char *decl, int code, const char *name,
                                int rc) {
  sqlite3 *db;
  char file[600], sql[300];
  path(file, sizeof file, "vt_denied.db");
  printf("vtab connect: %s, %d %s answered %d\n", decl, code, name ? name : "*", rc);
  sqlite3_open(file, &db);
  snprintf(sql, sizeof sql,
           "CREATE TABLE src(a, y); INSERT INTO src VALUES('x y','c');"
           "CREATE VIRTUAL TABLE f USING %s; INSERT INTO f(rowid, a) VALUES(1, 'x y');",
           decl);
  exec(db, sql);
  sqlite3_close(db);
  sqlite3_open(file, &db);
  sqlite3_set_authorizer(db, log_auth, 0);
  log_deny_code = code;
  log_deny_name = name;
  log_deny_rc = rc;
  vt_run(db, "SELECT * FROM f WHERE f MATCH 'x'");
  vt_run(db, "SELECT * FROM f WHERE f MATCH 'x'");
  vt_run(db, "INSERT INTO f(rowid, a) VALUES(2, 'p q')");
  log_deny_code = -1;
  log_deny_rc = SQLITE_DENY;
  vt_run(db, "SELECT rowid FROM f WHERE f MATCH 'x'");
  sqlite3_close(db);
}

static void vtab_connect(void) {
  vtab_connect_scenario("fts5");
  vtab_connect_scenario("fts4");
  vtab_connect_scenario("fts3");
  vtab_connect_denied("fts5(a)", SQLITE_READ, "f_config", SQLITE_DENY);
  vtab_connect_denied("fts5(a)", SQLITE_READ, "f_config", SQLITE_IGNORE);
  vtab_connect_denied("fts4(a)", SQLITE_PRAGMA, "page_size", SQLITE_DENY);
  vtab_connect_denied("fts4(a)", SQLITE_PRAGMA, "page_size", SQLITE_IGNORE);
  vtab_connect_denied("fts4(a, content='src')", SQLITE_READ, "src", SQLITE_DENY);
  vtab_connect_denied("fts4(a, content='src')", SQLITE_READ, "src", SQLITE_IGNORE);
  vtab_connect_denied("fts5(a)", SQLITE_SELECT, 0, SQLITE_IGNORE);
}

/* SQLITE_IGNORE on one action of FTS5's internal statements, per column
** (`name` matches either argument; "*" matches any call of `code`), for a
** table with normal content, external content (content=, content_rowid=)
** and no content. */
static const char *ign5_name;
static int ign5_code;
static int ign5_auth(void *p, int code, const char *a1, const char *a2,
                     const char *db, const char *ctx) {
  (void)p; (void)db; (void)ctx;
  if (code == ign5_code &&
      (!strcmp(ign5_name, "*") || (a1 && !strcmp(a1, ign5_name)) ||
       (a2 && !strcmp(a2, ign5_name))))
    return SQLITE_IGNORE;
  return SQLITE_OK;
}

static void fts5_ignored(void) {
  static const struct { const char *decl; int code; const char *name; } cases[] = {
    {"fts5(a, b)", SQLITE_READ, "c0"}, {"fts5(a, b)", SQLITE_READ, "c1"},
    {"fts5(a, b)", SQLITE_READ, "id"}, {"fts5(a, b)", SQLITE_READ, "sz"},
    {"fts5(a, b, locale=1)", SQLITE_READ, "l0"},
    {"fts5(a, b UNINDEXED, content='', contentless_unindexed=1)", SQLITE_READ, "c1"},
    {"fts5(a, b UNINDEXED, content='', contentless_unindexed=1)", SQLITE_READ, "id"},
    {"fts5(a, b UNINDEXED)", SQLITE_READ, "c1"},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_READ, "a"},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_READ, "b"},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_READ, "id"},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_READ, "src"},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_SELECT, "*"},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_READ, "sz"},
    {"fts5(a, b, content='src')", SQLITE_READ, "ROWID"},
    {"fts5(a, b, content='src')", SQLITE_READ, "a"},
    {"fts5(a, b, content='')", SQLITE_READ, "sz"},
    {"fts5(a, b, content='')", SQLITE_READ, "id"},
    {"fts5(a, b, content='', contentless_delete=1)", SQLITE_READ, "origin"},
    {"fts5(a, b, content='', contentless_delete=1)", SQLITE_READ, "sz"},
    {0, 0, 0}};
  static const char *sqls[] = {
    "SELECT rowid, * FROM f WHERE f MATCH 'x'",
    "SELECT rowid, highlight(f, 0, '[', ']'), snippet(f, 1, '<', '>', '.', 4) FROM f WHERE f MATCH 'x OR c'",
    "SELECT rowid, * FROM f WHERE f MATCH 'x' ORDER BY rank",
    "SELECT rowid, bm25(f) FROM f WHERE f MATCH 'y'",
    "SELECT rowid, * FROM f WHERE rowid=2",
    "SELECT rowid, * FROM f",
    "SELECT rowid, * FROM f WHERE rowid BETWEEN 1 AND 2 ORDER BY rowid DESC",
    "INSERT INTO f(rowid, a, b) VALUES(5, 'x w', 'v')",
    "UPDATE f SET b='u' WHERE rowid=5",
    "DELETE FROM f WHERE rowid=1",
    "INSERT INTO f(f) VALUES('integrity-check')",
    "INSERT INTO f(f) VALUES('rebuild')",
    0};
  int i, j;
  printf("fts5: ignored internal reads\n");
  for (i = 0; cases[i].decl; i++) {
    sqlite3 *db;
    char sql[400];
    sqlite3_open(":memory:", &db);
    snprintf(sql, sizeof sql,
             "CREATE TABLE src(id INTEGER PRIMARY KEY, a, b);"
             "INSERT INTO src VALUES(1, 'x y', 'c d'), (2, 'y z', 'x c'),"
             " (5, 'x w', 'v');"
             "CREATE VIRTUAL TABLE f USING %s;"
             "INSERT INTO f(rowid, a, b) VALUES(1, 'x y', 'c d');"
             "INSERT INTO f(rowid, a, b) VALUES(2, 'y z', 'x c');",
             cases[i].decl);
    exec(db, sql);
    printf(" %s: ignore %d %s\n", cases[i].decl, cases[i].code, cases[i].name);
    ign5_code = cases[i].code;
    ign5_name = cases[i].name;
    sqlite3_set_authorizer(db, ign5_auth, 0);
    for (j = 0; sqls[j]; j++) rows(db, sqls[j]);
    sqlite3_set_authorizer(db, 0, 0);
    rows(db, "SELECT rowid, * FROM f WHERE f MATCH 'x OR y OR w OR u'");
    rows(db, "SELECT id, hex(sz) FROM f_docsize");
    rows(db, "INSERT INTO f(f) VALUES('integrity-check')");
    sqlite3_close(db);
  }
}

/* The 'rebuild' command, ORDER BY rank and the integrity checks with an
** authorizer answering `ans5_rc` for every call of `ans5_code` naming
** `ans5_name` ("*": any): the error a denied or ignored read leads to —
** the message SQLite records (`fts5: checksum mismatch …`), or the
** result code alone (a rank function's error, the nested statement of
** ORDER BY rank, a configuration reloaded after a rollback, a failed
** xIntegrity). */
static const char *ans5_name;
static int ans5_code, ans5_rc;
static int ans5_auth(void *p, int code, const char *a1, const char *a2,
                     const char *db, const char *ctx) {
  (void)p; (void)db; (void)ctx;
  if (code == ans5_code &&
      (!strcmp(ans5_name, "*") || (a1 && !strcmp(a1, ans5_name)) ||
       (a2 && !strcmp(a2, ans5_name))))
    return ans5_rc;
  return SQLITE_OK;
}

static void fts_rebuild_rank(void) {
  static const struct { const char *decl; int code; const char *name; int rc; } cases[] = {
    {"fts5(a, b)", SQLITE_READ, "*", SQLITE_DENY},
    {"fts5(a, b)", SQLITE_READ, "*", SQLITE_IGNORE},
    {"fts5(a, b)", SQLITE_SELECT, "*", SQLITE_DENY},
    {"fts5(a, b)", SQLITE_SELECT, "*", SQLITE_IGNORE},
    {"fts5(a, b)", SQLITE_READ, "f_content", SQLITE_DENY},
    {"fts5(a, b)", SQLITE_READ, "f_content", SQLITE_IGNORE},
    {"fts5(a, b)", SQLITE_READ, "id", SQLITE_IGNORE},
    {"fts5(a, b)", SQLITE_READ, "c0", SQLITE_DENY},
    {"fts5(a, b, columnsize=0)", SQLITE_READ, "id", SQLITE_IGNORE},
    {"fts5(a, b, columnsize=0)", SQLITE_READ, "ROWID", SQLITE_IGNORE},
    {"fts5(a, b, columnsize=0)", SQLITE_READ, "f_content", SQLITE_IGNORE},
    {"fts5(a, b, detail=none)", SQLITE_READ, "id", SQLITE_IGNORE},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_READ, "src", SQLITE_IGNORE},
    {"fts5(a, b, content='src', content_rowid='id')", SQLITE_READ, "*", SQLITE_DENY},
    {"fts4(a, b)", SQLITE_READ, "c0a", SQLITE_DENY},
    {"fts4(a, b)", SQLITE_READ, "*", SQLITE_IGNORE},
    {0, 0, 0, 0}};
  static const char *fts5_sql[] = {
    "INSERT INTO f(f) VALUES('rebuild')",
    "INSERT INTO f(f) VALUES('rebuild')",
    "SELECT rowid, * FROM f WHERE f MATCH 'x' ORDER BY rank",
    "SELECT rowid, rank FROM f WHERE f MATCH 'x OR y' ORDER BY rank",
    "SELECT rowid, a FROM f WHERE f MATCH 'x OR y' ORDER BY rank DESC",
    "SELECT rowid FROM f WHERE f MATCH 'x OR y' ORDER BY rank LIMIT 1",
    "SELECT rowid, bm25(f) FROM f WHERE f MATCH 'x OR y' ORDER BY bm25(f)",
    "INSERT INTO f(f) VALUES('integrity-check')",
    "PRAGMA integrity_check", 0};
  static const char *fts4_sql[] = {
    "INSERT INTO f(f) VALUES('rebuild')", "INSERT INTO f(f) VALUES('integrity-check')",
    "PRAGMA integrity_check", 0};
  int i, j;
  printf("fts: rebuild, rank and integrity checks under the authorizer\n");
  for (i = 0; cases[i].decl; i++) {
    sqlite3 *db;
    char sql[400];
    const char **q = strncmp(cases[i].decl, "fts5", 4) ? fts4_sql : fts5_sql;
    sqlite3_open(":memory:", &db);
    snprintf(sql, sizeof sql,
             "CREATE TABLE src(id INTEGER PRIMARY KEY, a, b);"
             "INSERT INTO src VALUES(1, 'x y', 'c d'), (2, 'y z', 'x c');"
             "CREATE VIRTUAL TABLE f USING %s;"
             "INSERT INTO f(rowid, a, b) VALUES(1, 'x y', 'c d');"
             "INSERT INTO f(rowid, a, b) VALUES(2, 'y z', 'x c');",
             cases[i].decl);
    exec(db, sql);
    printf(" %s: %d %s answered %d\n", cases[i].decl, cases[i].code, cases[i].name,
           cases[i].rc);
    ans5_code = cases[i].code;
    ans5_name = cases[i].name;
    ans5_rc = cases[i].rc;
    sqlite3_set_authorizer(db, ans5_auth, 0);
    for (j = 0; q[j]; j++) rows(db, q[j]);
    sqlite3_set_authorizer(db, 0, 0);
    rows(db, "SELECT rowid, * FROM f WHERE f MATCH 'x OR y'");
    rows(db, "INSERT INTO f(f) VALUES('integrity-check')");
    rows(db, "PRAGMA integrity_check");
    sqlite3_close(db);
  }
}

static int nrollback = 0;
static void on_rollback(void *a) {
  (void)a;
  nrollback++;
}

/* Step `s` once, printing the result and the connection's state. */
static void step1(sqlite3 *db, sqlite3_stmt *s, const char *what) {
  int rc = sqlite3_step(s);
  printf("  %s: step rc=%d", what, rc);
  if (rc != SQLITE_DONE && rc != SQLITE_ROW)
    printf(" errcode=%d %s", sqlite3_errcode(db), sqlite3_errmsg(db));
  printf(" changes=%d autocommit=%d rollbacks=%d\n", sqlite3_changes(db),
         sqlite3_get_autocommit(db), nrollback);
}

static void halt(void) {
  sqlite3 *a, *b;
  sqlite3_stmt *s;
  char file[600];
  int rc;
  printf("halt: autocommit write BUSY at commit\n");
  path(file, sizeof file, "halt.db");
  sqlite3_open(file, &a);
  sqlite3_open(file, &b);
  exec(a, "CREATE TABLE t(x)");
  exec(a, "INSERT INTO t VALUES(1)");
  sqlite3_rollback_hook(b, on_rollback, 0);
  exec(a, "BEGIN");
  rows(a, "SELECT * FROM t");
  sqlite3_prepare_v2(b, "INSERT INTO t VALUES(0)", -1, &s, 0);
  step1(b, s, "insert");
  step1(b, s, "insert again");
  rc = sqlite3_reset(s);
  printf("  reset rc=%d\n", rc);
  /* Another connection writes right away (no lock was left behind). */
  exec(a, "COMMIT");
  exec(a, "INSERT INTO t VALUES(9)");
  rows(a, "SELECT * FROM t");
  exec(a, "BEGIN");
  rows(a, "SELECT * FROM t");
  step1(b, s, "insert after reset");
  exec(a, "COMMIT");
  step1(b, s, "insert, reader gone");
  sqlite3_finalize(s);
  exec(b, "INSERT INTO t VALUES(2)");
  rows(b, "SELECT * FROM t");
  rows(b, "PRAGMA integrity_check");

  printf("halt: COMMIT and RELEASE BUSY\n");
  exec(a, "BEGIN");
  rows(a, "SELECT count(*) FROM t");
  exec(b, "BEGIN");
  exec(b, "INSERT INTO t VALUES(3)");
  sqlite3_prepare_v2(b, "COMMIT", -1, &s, 0);
  step1(b, s, "commit");
  step1(b, s, "commit again");
  exec(a, "COMMIT");
  step1(b, s, "commit, reader gone");
  sqlite3_finalize(s);
  exec(a, "BEGIN");
  rows(a, "SELECT count(*) FROM t");
  exec(b, "SAVEPOINT sp");
  exec(b, "INSERT INTO t VALUES(4)");
  sqlite3_prepare_v2(b, "RELEASE sp", -1, &s, 0);
  step1(b, s, "release");
  sqlite3_reset(s);
  exec(b, "INSERT INTO t VALUES(5)");
  exec(a, "COMMIT");
  step1(b, s, "release, reader gone");
  sqlite3_finalize(s);
  exec(a, "BEGIN");
  rows(a, "SELECT count(*) FROM t");
  exec(b, "BEGIN IMMEDIATE");
  sqlite3_prepare_v2(b, "COMMIT", -1, &s, 0);
  step1(b, s, "empty commit");
  exec(a, "COMMIT");
  step1(b, s, "empty commit again");
  sqlite3_finalize(s);
  exec(a, "BEGIN");
  rows(a, "SELECT count(*) FROM t");
  sqlite3_prepare_v2(b, "DELETE FROM t WHERE 0", -1, &s, 0);
  step1(b, s, "no-op delete");
  sqlite3_finalize(s);
  exec(a, "COMMIT");
  rows(b, "SELECT * FROM t");
  rows(b, "PRAGMA integrity_check");
  sqlite3_close(a);

  printf("halt: failed statements in a transaction\n");
  exec(b, "CREATE TABLE u(x UNIQUE)");
  exec(b, "CREATE VIRTUAL TABLE f USING fts5(a)");
  exec(b, "INSERT INTO f(rowid, a) VALUES(1, 'one'), (2, 'two')");
  exec(b, "BEGIN");
  exec(b, "INSERT INTO u VALUES(1)");
  exec(b, "INSERT INTO f(rowid, a) VALUES(3, 'three')");
  sqlite3_prepare_v2(b, "INSERT INTO u VALUES(2), (1)", -1, &s, 0);
  step1(b, s, "abort");
  sqlite3_finalize(s);
  sqlite3_prepare_v2(b, "INSERT OR FAIL INTO u VALUES(3), (1), (4)", -1, &s, 0);
  step1(b, s, "fail");
  sqlite3_finalize(s);
  sqlite3_prepare_v2(b, "INSERT INTO f(f) VALUES('nonsense')", -1, &s, 0);
  step1(b, s, "fts5 command");
  sqlite3_finalize(s);
  sqlite3_prepare_v2(b, "UPDATE f SET a = a || 'x', rowid = rowid + 1", -1, &s, 0);
  step1(b, s, "fts5 update");
  sqlite3_finalize(s);
  rows(b, "SELECT x FROM u");
  rows(b, "SELECT rowid, a FROM f");
  sqlite3_prepare_v2(b, "INSERT OR ROLLBACK INTO u VALUES(5), (1)", -1, &s, 0);
  step1(b, s, "rollback");
  sqlite3_finalize(s);
  rows(b, "SELECT x FROM u");
  rows(b, "SELECT rowid, a FROM f");
  exec(b, "BEGIN");
  exec(b, "INSERT INTO u VALUES(6)");
  exec(b, "INSERT INTO f(rowid, a) VALUES(7, 'seven')");
  sqlite3_prepare_v2(b, "INSERT INTO f(f, rank) VALUES('rank', 'nope(')", -1, &s, 0);
  step1(b, s, "fts5 rank");
  sqlite3_finalize(s);
  exec(b, "COMMIT");
  rows(b, "SELECT x FROM u");
  rows(b, "SELECT rowid, a FROM f WHERE f MATCH 'one OR two OR three OR seven'");
  rows(b, "INSERT INTO f(f) VALUES('integrity-check')");
  rows(b, "PRAGMA integrity_check");
  sqlite3_prepare_v2(b, "INSERT INTO u VALUES(1)", -1, &s, 0);
  step1(b, s, "autocommit abort");
  sqlite3_finalize(s);
  sqlite3_close(b);
}

/* Run `sql` to the end, printing the result code, the extended code and
** the message of a failure (only of a failure). */
static void ext_run(sqlite3 *db, const char *sql) {
  sqlite3_stmt *s = 0;
  int rc = sqlite3_prepare_v2(db, sql, -1, &s, 0);
  printf("  [%s]\n", sql);
  if (rc) {
    printf("    prepare rc=%d ext=%d %s\n", rc, sqlite3_extended_errcode(db),
           sqlite3_errmsg(db));
    return;
  }
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) {}
  if (rc != SQLITE_DONE)
    printf("    step rc=%d ext=%d %s\n", rc, sqlite3_extended_errcode(db),
           sqlite3_errmsg(db));
  sqlite3_finalize(s);
}

/* Overwrite the first occurrence of `from` in file `f` with `to` (of the
** same length): a byte-level edit of the stored schema SQL. */
static void patch_file(const char *f, const char *from, const char *to) {
  FILE *fp = fopen(f, "r+b");
  static char buf[1 << 16];
  size_t n, i, k = strlen(from);
  if (!fp) return;
  n = fread(buf, 1, sizeof buf, fp);
  for (i = 0; i + k <= n; i++) {
    if (memcmp(buf + i, from, k) == 0) {
      fseek(fp, (long)i, SEEK_SET);
      fwrite(to, 1, k, fp);
      break;
    }
  }
  fclose(fp);
}

static int commit_veto(void *p) {
  (void)p;
  return 1;
}

static void ext_codes(void) {
  sqlite3 *db;
  char file[600];
  int rc;
  printf("ext_codes: fts5\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE VIRTUAL TABLE f USING fts5(x);"
           "INSERT INTO f VALUES('hello world'), ('abc def');"
           "UPDATE f_data SET block = x'0000000000' WHERE id > 1;");
  ext_run(db, "INSERT INTO f(f) VALUES('integrity-check')");
  sqlite3_close(db);
  printf("ext_codes: fts4\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE VIRTUAL TABLE f USING fts4(x);"
           "INSERT INTO f VALUES('hello world'), ('abc def');"
           "UPDATE f_segments SET block = x'0000000000';"
           "UPDATE f_segdir SET root = x'05ffffff';");
  ext_run(db, "SELECT * FROM f WHERE f MATCH 'hello'");
  sqlite3_close(db);
  printf("ext_codes: rtree\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE VIRTUAL TABLE r USING rtree(id, a, b);"
           "INSERT INTO r VALUES(1, 2, 3); DELETE FROM r_node;");
  ext_run(db, "SELECT * FROM r");
  ext_run(db, "SELECT * FROM r WHERE a > 1");
  sqlite3_close(db);
  printf("ext_codes: collation, commit hook\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE TABLE t(a)");
  ext_run(db, "SELECT a FROM t ORDER BY a COLLATE nosuch");
  sqlite3_commit_hook(db, commit_veto, 0);
  ext_run(db, "INSERT INTO t VALUES(1)");
  sqlite3_commit_hook(db, 0, 0);
  sqlite3_close(db);
  printf("ext_codes: index corruption\n");
  path(file, sizeof file, "idxcorrupt.db");
  sqlite3_open(file, &db);
  exec(db, "CREATE TABLE t(a); INSERT INTO t VALUES(1), (2), (10);"
           "CREATE INDEX i ON t(a) WHERE a>5;");
  sqlite3_close(db);
  /* The partial index becomes a full one missing the rows a <= 5. */
  patch_file(file, "CREATE INDEX i ON t(a) WHERE a>5",
             "CREATE INDEX i ON t(a)          ");
  sqlite3_open(file, &db);
  ext_run(db, "DELETE FROM t WHERE rowid = 1");
  ext_run(db, "SELECT count(*) FROM t");
  sqlite3_close(db);
  printf("ext_codes: corrupt b-tree page\n");
  path(file, sizeof file, "pagecorrupt.db");
  sqlite3_open(file, &db);
  ext_run(db, "PRAGMA page_size=512");
  exec(db, "CREATE TABLE t(a); INSERT INTO t WITH RECURSIVE c(x) AS"
           " (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<40)"
           " SELECT randomblob(100) FROM c;");
  sqlite3_close(db);
  {
    /* Cell pointers of page 2 past the end of the page. */
    static const unsigned char junk[8] = {0xff, 0xff, 0xff, 0xff,
                                          0xff, 0xff, 0xff, 0xff};
    FILE *fp = fopen(file, "r+b");
    if (fp) {
      fseek(fp, 512 + 8, SEEK_SET);
      fwrite(junk, 1, sizeof junk, fp);
      fclose(fp);
    }
  }
  sqlite3_open(file, &db);
  ext_run(db, "SELECT count(*) FROM t");
  ext_run(db, "SELECT * FROM t");
  sqlite3_close(db);
  printf("ext_codes: cantopen\n");
  rc = sqlite3_open_v2(dir, &db, SQLITE_OPEN_READWRITE, 0);
  printf("  directory: rc=%d ext=%d %s\n", rc, sqlite3_extended_errcode(db),
         sqlite3_errmsg(db));
  sqlite3_close(db);
  snprintf(file, sizeof file, "%s/nosuchdir/x.db", dir);
  rc = sqlite3_open_v2(file, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                       0);
  printf("  missing directory: rc=%d ext=%d %s\n", rc,
         sqlite3_extended_errcode(db), sqlite3_errmsg(db));
  sqlite3_close(db);
}

/* sqlite3_exec with a callback printing every row it is handed. */
static int print_cb(void *a, int n, char **v, char **c) {
  int i;
  printf("    ");
  for (i = 0; i < n; i++)
    printf("%s%s=%s", i ? "|" : "", c[i], v[i] ? v[i] : "NULL");
  printf("\n");
  return a ? 1 : 0;
}

static void xexec(sqlite3 *db, const char *sql) {
  char *err = 0;
  int rc = sqlite3_exec(db, sql, print_cb, 0, &err);
  printf("  exec [%s] rc=%d", sql, rc);
  if (rc) printf(" ext=%d %s", sqlite3_extended_errcode(db), err ? err : "(null)");
  printf("\n");
  sqlite3_free(err);
}

/* The error state of the connection. */
static void errstate(sqlite3 *db, const char *what) {
  printf("  %s: errcode=%d ext=%d %s\n", what, sqlite3_errcode(db),
         sqlite3_extended_errcode(db), sqlite3_errmsg(db));
}

static void open_readonly(void) {
  sqlite3 *db, *rw;
  sqlite3_stmt *s;
  char file[600], aux[600], sql[1300];
  int rc;
  printf("open_readonly\n");
  path(file, sizeof file, "ro.db");
  path(aux, sizeof aux, "ro-aux.db");
  sqlite3_open(file, &rw);
  exec(rw, "CREATE TABLE t(a); INSERT INTO t VALUES(1)");
  rc = sqlite3_open_v2(file, &db, SQLITE_OPEN_READONLY, 0);
  printf("  open rc=%d main=%d temp=%d nosuch=%d\n", rc,
         sqlite3_db_readonly(db, "main"), sqlite3_db_readonly(db, "temp"),
         sqlite3_db_readonly(db, "nosuch"));
  printf("  read-write connection: main=%d\n", sqlite3_db_readonly(rw, "main"));
  xexec(db, "SELECT * FROM t");
  xexec(db, "INSERT INTO t VALUES(2)");
  errstate(db, "after insert");
  xexec(db, "UPDATE t SET a=3");
  xexec(db, "DELETE FROM t");
  xexec(db, "CREATE TABLE u(x)");
  xexec(db, "DROP TABLE t");
  xexec(db, "CREATE INDEX i ON t(a)");
  xexec(db, "PRAGMA user_version=5");
  xexec(db, "PRAGMA user_version");
  xexec(db, "BEGIN IMMEDIATE");
  printf("  autocommit=%d\n", sqlite3_get_autocommit(db));
  xexec(db, "BEGIN; SELECT count(*) FROM t; INSERT INTO t VALUES(4)");
  printf("  autocommit=%d\n", sqlite3_get_autocommit(db));
  xexec(db, "ROLLBACK");
  xexec(db, "VACUUM");
  xexec(db, "ANALYZE");
  xexec(db, "REINDEX");
  xexec(db, "PRAGMA journal_mode");
  xexec(db, "CREATE TEMP TABLE tt(x); INSERT INTO tt VALUES(1); SELECT * FROM tt");
  printf("  temp=%d\n", sqlite3_db_readonly(db, "temp"));
  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(5)", -1, &s, 0);
  printf("  stmt_readonly=%d\n", sqlite3_stmt_readonly(s));
  rc = sqlite3_step(s);
  printf("  step rc=%d\n", rc);
  errstate(db, "after step");
  rc = sqlite3_reset(s);
  printf("  reset rc=%d\n", rc);
  rc = sqlite3_finalize(s);
  printf("  finalize rc=%d\n", rc);
  /* Another connection's writes are seen. */
  exec(rw, "INSERT INTO t VALUES(6)");
  xexec(db, "SELECT * FROM t");
  /* An attached database is opened read-only too. */
  exec(rw, "PRAGMA user_version=1");
  snprintf(sql, sizeof sql, "ATTACH '%s' AS aux", aux);
  exec(rw, sql);
  exec(rw, "CREATE TABLE aux.x(y)");
  exec(rw, "DETACH aux");
  rc = sqlite3_exec(db, sql, 0, 0, 0);
  printf("  attach: rc=%d aux=%d\n", rc, sqlite3_db_readonly(db, "aux"));
  xexec(db, "INSERT INTO aux.x VALUES(1)");
  xexec(db, "SELECT count(*) FROM aux.x");
  xexec(db, "DETACH aux");
  /* A missing attached file is not created. */
  path(aux, sizeof aux, "ro-aux-missing.db");
  snprintf(sql, sizeof sql, "ATTACH '%s' AS aux", aux);
  rc = sqlite3_exec(db, sql, 0, 0, 0);
  printf("  attach missing: rc=%d\n", rc);
  printf("  created: %d\n", remove(aux) == 0);
  /* WAL mode, read-only. */
  sqlite3_close(db);
  xexec(rw, "PRAGMA journal_mode=WAL");
  exec(rw, "INSERT INTO t VALUES(8)");
  sqlite3_open_v2(file, &db, SQLITE_OPEN_READONLY, 0);
  xexec(db, "SELECT count(*) FROM t");
  exec(rw, "INSERT INTO t VALUES(9)");
  xexec(db, "SELECT count(*) FROM t");
  xexec(db, "INSERT INTO t VALUES(10)");
  xexec(db, "PRAGMA wal_checkpoint");
  xexec(db, "BEGIN IMMEDIATE; SELECT count(*) FROM t; COMMIT");
  sqlite3_close(db);
  xexec(rw, "PRAGMA journal_mode=DELETE");
  /* A missing file. */
  path(aux, sizeof aux, "ro-missing.db");
  rc = sqlite3_open_v2(aux, &db, SQLITE_OPEN_READONLY, 0);
  printf("  missing: open rc=%d %s\n", rc, sqlite3_errmsg(db));
  sqlite3_close(db);
  rc = sqlite3_open_v2(aux, &db, SQLITE_OPEN_READWRITE, 0);
  printf("  missing, read-write: open rc=%d %s\n", rc, sqlite3_errmsg(db));
  sqlite3_close(db);
  /* PRAGMA query_only. */
  xexec(rw, "PRAGMA query_only=1");
  xexec(rw, "PRAGMA query_only");
  printf("  query_only: main=%d\n", sqlite3_db_readonly(rw, "main"));
  xexec(rw, "INSERT INTO t VALUES(7)");
  xexec(rw, "CREATE TEMP TABLE q(x)");
  xexec(rw, "BEGIN IMMEDIATE");
  xexec(rw, "COMMIT");
  xexec(rw, "PRAGMA user_version=9");
  xexec(rw, "PRAGMA query_only=0; INSERT INTO t VALUES(7); SELECT * FROM t");
  sqlite3_close(rw);
}

static void exec_rows(void) {
  sqlite3 *db;
  char file[600];
  char *err = 0;
  int rc;
  printf("exec_rows\n");
  path(file, sizeof file, "exec.db");
  sqlite3_open(file, &db);
  xexec(db, "CREATE TABLE t(a, b)");
  xexec(db, "PRAGMA journal_mode=WAL");
  xexec(db, "PRAGMA journal_mode");
  xexec(db, "PRAGMA table_info(t)");
  xexec(db, "PRAGMA foreign_keys=ON; PRAGMA foreign_keys");
  xexec(db, "PRAGMA user_version=7; PRAGMA user_version");
  xexec(db, "PRAGMA cache_size=100; PRAGMA cache_size");
  xexec(db, "PRAGMA synchronous=OFF; PRAGMA synchronous");
  xexec(db, "PRAGMA locking_mode");
  xexec(db, "INSERT INTO t VALUES(1, 'x') RETURNING a, b");
  printf("  changes=%d\n", sqlite3_changes(db));
  xexec(db, "PRAGMA wal_checkpoint(TRUNCATE)");
  xexec(db, "PRAGMA integrity_check");
  xexec(db, "PRAGMA journal_mode=DELETE");
  xexec(db, "SELECT 1 AS one; VALUES(2), (3); PRAGMA journal_mode");
  xexec(db, "EXPLAIN QUERY PLAN SELECT * FROM t");
  xexec(db, ";");
  xexec(db, " ; ;SELECT 1 AS a;; -- trailing\n /* c */ ;");
  xexec(db, "-- only a comment");
  xexec(db, "SELECT 1 AS a; SELECT nosuch; SELECT 2 AS b");
  rows(db, "PRAGMA journal_mode=WAL");
  rows(db, "PRAGMA journal_mode=DELETE");
  /* The callback asks to stop. */
  rc = sqlite3_exec(db, "SELECT 1 UNION ALL SELECT 2; SELECT 3", print_cb,
                    (void *)1, &err);
  printf("  abort: rc=%d %s\n", rc, err ? err : "(null)");
  errstate(db, "after abort");
  sqlite3_free(err);
  sqlite3_close(db);
}

static void writable_schema(void) {
  sqlite3 *db, *db2;
  char file[600];
  int on = 1, v = -1;
  printf("writable_schema\n");
  path(file, sizeof file, "ws.db");
  sqlite3_open(file, &db);
  xexec(db, "CREATE TABLE t(a); INSERT INTO t VALUES(1)");
  xexec(db, "UPDATE sqlite_schema SET sql='CREATE TABLE t(a, b)' WHERE name='t'");
  xexec(db, "INSERT INTO sqlite_master VALUES('view','v','v',0,'CREATE VIEW v AS SELECT 1')");
  xexec(db, "DELETE FROM sqlite_schema");
  xexec(db, "PRAGMA writable_schema=ON");
  xexec(db, "PRAGMA writable_schema");
  xexec(db, "UPDATE sqlite_schema SET sql='CREATE TABLE t(a, b DEFAULT 9)' WHERE name='t'");
  xexec(db, "SELECT * FROM t");
  xexec(db, "INSERT INTO sqlite_schema VALUES('view','v','v',0,'CREATE VIEW v AS SELECT 42 AS x')");
  xexec(db, "SELECT * FROM v");
  xexec(db, "SELECT type, name, sql FROM sqlite_schema");
  xexec(db, "PRAGMA writable_schema=OFF");
  xexec(db, "SELECT * FROM t");
  xexec(db, "SELECT * FROM v");
  sqlite3_open(file, &db2);
  xexec(db2, "SELECT * FROM t");
  xexec(db2, "SELECT * FROM v");
  /* RESET reloads the schema. */
  xexec(db, "PRAGMA writable_schema=RESET");
  xexec(db, "SELECT * FROM t");
  xexec(db, "SELECT * FROM v");
  xexec(db, "PRAGMA writable_schema=ON; DELETE FROM sqlite_schema WHERE name='v';"
            " PRAGMA writable_schema=OFF");
  xexec(db, "SELECT * FROM v");
  xexec(db2, "SELECT * FROM v");
  xexec(db, "PRAGMA integrity_check");
  /* SQLITE_DBCONFIG_DEFENSIVE: sqlite_schema stays read-only. */
  sqlite3_db_config(db, SQLITE_DBCONFIG_DEFENSIVE, 1, &on);
  xexec(db, "PRAGMA writable_schema=ON");
  xexec(db, "PRAGMA writable_schema");
  xexec(db, "UPDATE sqlite_schema SET sql='CREATE TABLE t(a)' WHERE name='t'");
  xexec(db, "PRAGMA writable_schema=OFF");
  sqlite3_db_config(db, SQLITE_DBCONFIG_DEFENSIVE, 0, &on);
  /* SQLITE_DBCONFIG_WRITABLE_SCHEMA. */
  sqlite3_db_config(db, SQLITE_DBCONFIG_WRITABLE_SCHEMA, 1, &v);
  printf("  dbconfig writable_schema=%d\n", v);
  xexec(db, "PRAGMA writable_schema");
  xexec(db, "UPDATE sqlite_schema SET sql='CREATE TABLE t(a)' WHERE name='t'");
  sqlite3_db_config(db, SQLITE_DBCONFIG_WRITABLE_SCHEMA, 0, &v);
  printf("  dbconfig writable_schema=%d\n", v);
  xexec(db, "SELECT * FROM t");
  xexec(db, "PRAGMA integrity_check");
  sqlite3_close(db2);
  sqlite3_close(db);
}

static void busy_snapshot(void) {
  sqlite3 *a, *b;
  sqlite3_stmt *s, *q;
  char file[600];
  int rc;
  printf("busy_snapshot\n");
  path(file, sizeof file, "snap.db");
  sqlite3_open(file, &a);
  sqlite3_open(file, &b);
  xexec(a, "PRAGMA journal_mode=WAL");
  xexec(a, "CREATE TABLE t(x); INSERT INTO t VALUES(1)");
  xexec(a, "BEGIN; SELECT * FROM t");
  xexec(b, "INSERT INTO t VALUES(2)");
  xexec(a, "SELECT * FROM t");
  xexec(a, "INSERT INTO t VALUES(3)");
  errstate(a, "after insert");
  printf("  autocommit=%d\n", sqlite3_get_autocommit(a));
  xexec(a, "SELECT * FROM t");
  xexec(a, "COMMIT");
  xexec(a, "INSERT INTO t VALUES(3)");
  xexec(a, "SELECT * FROM t");
  /* Prepared statements. */
  xexec(a, "BEGIN");
  sqlite3_prepare_v2(a, "SELECT count(*) FROM t", -1, &q, 0);
  rc = sqlite3_step(q);
  printf("  select: step rc=%d %d\n", rc, sqlite3_column_int(q, 0));
  sqlite3_reset(q);
  xexec(b, "INSERT INTO t VALUES(4)");
  sqlite3_prepare_v2(a, "UPDATE t SET x = x + 10", -1, &s, 0);
  rc = sqlite3_step(s);
  printf("  update: step rc=%d\n", rc);
  errstate(a, "after update");
  rc = sqlite3_step(s);
  printf("  update again: step rc=%d\n", rc);
  rc = sqlite3_reset(s);
  printf("  reset rc=%d\n", rc);
  xexec(a, "ROLLBACK");
  rc = sqlite3_step(s);
  printf("  update, after rollback: step rc=%d changes=%d\n", rc, sqlite3_changes(a));
  sqlite3_finalize(s);
  sqlite3_finalize(q);
  /* BEGIN alone reads nothing: no snapshot yet. */
  xexec(a, "BEGIN");
  xexec(b, "INSERT INTO t VALUES(5)");
  xexec(a, "INSERT INTO t VALUES(6)");
  xexec(a, "COMMIT");
  /* A savepoint's read. */
  xexec(a, "SAVEPOINT sp; SELECT count(*) FROM t");
  xexec(b, "DELETE FROM t WHERE x = 5");
  xexec(a, "DELETE FROM t");
  xexec(a, "RELEASE sp");
  xexec(b, "SELECT * FROM t");
  xexec(b, "PRAGMA integrity_check");
  sqlite3_close(a);
  sqlite3_close(b);
}

static void step_codes(void) {
  sqlite3 *db;
  sqlite3_stmt *s, *s2;
  int rc;
  printf("step_codes\n");
  sqlite3_open(":memory:", &db);
  exec(db, "CREATE TABLE t(a UNIQUE); INSERT INTO t VALUES(1)");
  errstate(db, "after exec");
  sqlite3_prepare_v2(db, "SELECT a FROM t", -1, &s, 0);
  errstate(db, "after prepare");
  rc = sqlite3_step(s);
  printf("  step rc=%d\n", rc);
  errstate(db, "after row");
  rc = sqlite3_step(s);
  printf("  step rc=%d\n", rc);
  errstate(db, "after done");
  rc = sqlite3_reset(s);
  printf("  reset rc=%d\n", rc);
  errstate(db, "after reset");
  rc = sqlite3_step(s);
  rc = sqlite3_step(s);
  printf("  step rc=%d\n", rc);
  rc = sqlite3_finalize(s);
  printf("  finalize rc=%d\n", rc);
  errstate(db, "after finalize");

  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(2)", -1, &s, 0);
  rc = sqlite3_step(s);
  printf("  insert: step rc=%d changes=%d\n", rc, sqlite3_changes(db));
  errstate(db, "after insert");
  rc = sqlite3_finalize(s);
  printf("  finalize rc=%d\n", rc);
  errstate(db, "after finalize");

  /* A failed step: finalize returns its error. */
  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(1)", -1, &s, 0);
  rc = sqlite3_step(s);
  printf("  dup: step rc=%d\n", rc);
  errstate(db, "after dup");
  rc = sqlite3_finalize(s);
  printf("  finalize rc=%d\n", rc);
  errstate(db, "after finalize");

  /* ... unless reset already did. */
  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(1)", -1, &s, 0);
  rc = sqlite3_step(s);
  rc = sqlite3_reset(s);
  printf("  dup: reset rc=%d\n", rc);
  errstate(db, "after reset");
  rc = sqlite3_reset(s);
  printf("  reset again rc=%d\n", rc);
  rc = sqlite3_finalize(s);
  printf("  finalize rc=%d\n", rc);

  /* Another statement runs between the failure and the finalize. */
  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(1)", -1, &s, 0);
  sqlite3_prepare_v2(db, "SELECT count(*) FROM t", -1, &s2, 0);
  rc = sqlite3_step(s);
  printf("  dup: step rc=%d\n", rc);
  rc = sqlite3_step(s2);
  printf("  count: step rc=%d\n", rc);
  errstate(db, "after count row");
  rc = sqlite3_step(s2);
  errstate(db, "after count done");
  rc = sqlite3_finalize(s);
  printf("  finalize dup rc=%d\n", rc);
  errstate(db, "after finalize dup");
  rc = sqlite3_finalize(s2);
  printf("  finalize count rc=%d\n", rc);
  errstate(db, "after finalize count");

  /* A finished statement's finalize. */
  sqlite3_prepare_v2(db, "SELECT 1", -1, &s, 0);
  sqlite3_step(s);
  sqlite3_step(s);
  rc = sqlite3_finalize(s);
  printf("  finalize done rc=%d\n", rc);
  errstate(db, "after finalize done");
  /* A statement never stepped. */
  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(1)", -1, &s, 0);
  exec(db, "SELECT nosuch()");
  rc = sqlite3_finalize(s);
  printf("  finalize unstepped rc=%d\n", rc);
  errstate(db, "after finalize unstepped");
  /* A failed step stepped again. */
  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(1)", -1, &s, 0);
  sqlite3_step(s);
  rc = sqlite3_step(s);
  printf("  dup again: step rc=%d\n", rc);
  rc = sqlite3_finalize(s);
  printf("  finalize rc=%d\n", rc);
  /* A failed step, then a successful one (the value bound changed). */
  sqlite3_prepare_v2(db, "INSERT INTO t VALUES(?)", -1, &s, 0);
  sqlite3_bind_int(s, 1, 1);
  sqlite3_step(s);
  sqlite3_bind_int(s, 1, 3);
  rc = sqlite3_step(s);
  printf("  rebound: step rc=%d\n", rc);
  rc = sqlite3_finalize(s);
  printf("  finalize rc=%d\n", rc);
  /* Legacy sqlite3_prepare: the step reports SQLITE_ERROR, the reset the
  ** error itself. */
  sqlite3_prepare(db, "INSERT INTO t VALUES(1)", -1, &s, 0);
  rc = sqlite3_step(s);
  printf("  legacy: step rc=%d\n", rc);
  errstate(db, "after legacy step");
  rc = sqlite3_reset(s);
  printf("  legacy: reset rc=%d\n", rc);
  errstate(db, "after legacy reset");
  sqlite3_step(s);
  rc = sqlite3_finalize(s);
  printf("  legacy: finalize rc=%d\n", rc);
  errstate(db, "after legacy finalize");
  sqlite3_close(db);
}


static void get_table(sqlite3 *db, const char *sql) {
  char **res = 0, *err = 0;
  int nrow = -1, ncol = -1, i, rc;
  rc = sqlite3_get_table(db, sql, &res, &nrow, &ncol, &err);
  printf("  get_table [%s] rc=%d rows=%d cols=%d err=%s errcode=%d\n", sql, rc,
         nrow, ncol, err ? err : "(null)", sqlite3_errcode(db));
  for (i = 0; rc == SQLITE_OK && i < (nrow + 1) * ncol; i++)
    printf("    %s\n", res[i] ? res[i] : "NULL");
  sqlite3_free_table(res);
  sqlite3_free(err);
}

static void get_tables(void) {
  sqlite3 *db;
  char file[600];
  printf("get_table\n");
  path(file, sizeof file, "gt.db");
  sqlite3_open(file, &db);
  get_table(db, "CREATE TABLE t(a, b); INSERT INTO t VALUES(1, NULL), (2, 'x')");
  get_table(db, "SELECT * FROM t");
  get_table(db, "PRAGMA journal_mode=WAL");
  get_table(db, "PRAGMA user_version=3; PRAGMA user_version");
  get_table(db, "SELECT a FROM t; SELECT b FROM t");
  get_table(db, "SELECT a FROM t; SELECT a, b FROM t");
  get_table(db, "SELECT * FROM t WHERE 0");
  get_table(db, "SELECT * FROM nosuch");
  get_table(db, "INSERT INTO t VALUES(3, 3) RETURNING *");
  get_table(db, "PRAGMA journal_mode=DELETE");
  sqlite3_close(db);
}

/* SQLITE_CORRUPT_SEQUENCE: an AUTOINCREMENT insert when sqlite_sequence
** is not the expected two-column rowid table (autoIncBegin). */
static void seq_corrupt(void) {
  sqlite3 *db;
  char file[600];
  printf("seq_corrupt\n");
  path(file, sizeof file, "seqcorrupt.db");
  sqlite3_open(file, &db);
  exec(db, "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b);"
           "INSERT INTO t(b) VALUES(1);");
  sqlite3_close(db);
  patch_file(file, "sqlite_sequence(name,seq)", "sqlite_sequence(name_seq)");
  sqlite3_open(file, &db);
  ext_run(db, "INSERT INTO t(b) VALUES(2)");
  ext_run(db, "SELECT a, b FROM t");
  sqlite3_close(db);
}

/* ---- Rows handed out as the program produces them ---------------------- */

static int on_commit_print(void *p) {
  (void)p;
  printf("      commit hook\n");
  return 0;
}

/* Printed by ret_step: the columns from `ret_col0` up to before `ret_ncol`,
** and whether the change counts. */
static int ret_col0 = 0, ret_ncol = 99, ret_counts = 1;

/* One step of `s`, printing the result code, the row, and the connection's
** state then. */
static int ret_step(sqlite3 *db, sqlite3_stmt *s, const char *what) {
  int rc = sqlite3_step(s), i;
  printf("    %s: rc=%d", what, rc);
  if (rc == SQLITE_ROW) {
    printf(" row=");
    for (i = ret_col0; i < sqlite3_column_count(s) && i < ret_ncol; i++) {
      const unsigned char *t = sqlite3_column_text(s, i);
      printf("%s%s", i > ret_col0 ? "|" : "", t ? (const char *)t : "NULL");
    }
  } else if (rc != SQLITE_DONE) {
    printf(" %s", sqlite3_errmsg(db));
  }
  printf(" autocommit=%d", sqlite3_get_autocommit(db));
  if (ret_counts)
    printf(" changes=%d total=%d", sqlite3_changes(db), sqlite3_total_changes(db));
  printf("\n");
  return rc;
}

static void returning_steps(void) {
  sqlite3 *db, *db2;
  sqlite3_stmt *s, *s2;
  char file[600];
  int rc;
  printf("returning: rows stepped\n");
  path(file, sizeof file, "ret.db");
  sqlite3_open(file, &db);
  sqlite3_open(file, &db2);
  exec(db, "CREATE TABLE t(a INTEGER PRIMARY KEY, b)");
  sqlite3_commit_hook(db, on_commit_print, 0);
  sqlite3_prepare_v2(db, "INSERT INTO t(b) VALUES('x'), ('y'), ('z') RETURNING a, b",
                     -1, &s, 0);
  ret_step(db, s, "insert");
  rows(db, "SELECT count(*) FROM t");
  rows(db2, "SELECT count(*) FROM t");
  ret_step(db, s, "insert");
  ret_step(db, s, "insert");
  ret_step(db, s, "insert");
  rows(db2, "SELECT count(*) FROM t");
  sqlite3_finalize(s);

  printf("  reset after the first row\n");
  sqlite3_prepare_v2(db, "UPDATE t SET b = b || '!' RETURNING b", -1, &s, 0);
  ret_step(db, s, "update");
  rc = sqlite3_reset(s);
  printf("    reset rc=%d autocommit=%d changes=%d total=%d\n", rc,
         sqlite3_get_autocommit(db), sqlite3_changes(db),
         sqlite3_total_changes(db));
  rows(db2, "SELECT b FROM t");
  printf("  finalize after the first row\n");
  ret_step(db, s, "update again");
  rc = sqlite3_finalize(s);
  printf("    finalize rc=%d changes=%d\n", rc, sqlite3_changes(db));
  rows(db2, "SELECT b FROM t");

  printf("  another write between the rows\n");
  sqlite3_prepare_v2(db, "DELETE FROM t WHERE a < 3 RETURNING a", -1, &s, 0);
  ret_step(db, s, "delete");
  exec(db, "INSERT INTO t(b) VALUES('w')");
  printf("    after insert: changes=%d autocommit=%d\n", sqlite3_changes(db),
         sqlite3_get_autocommit(db));
  rows(db2, "SELECT count(*) FROM t");
  exec(db, "INSERT INTO t(a) VALUES(3)");
  printf("    after failed insert: changes=%d\n", sqlite3_changes(db));
  ret_step(db, s, "delete");
  ret_step(db, s, "delete");
  sqlite3_finalize(s);
  rows(db2, "SELECT a, b FROM t");

  printf("  a read between the rows\n");
  sqlite3_prepare_v2(db, "INSERT INTO t(b) VALUES('p'), ('q') RETURNING b", -1, &s, 0);
  sqlite3_prepare_v2(db, "SELECT b FROM t ORDER BY a", -1, &s2, 0);
  ret_step(db, s, "insert");
  ret_step(db, s2, "select");
  ret_step(db, s, "insert");
  ret_step(db, s, "insert");
  ret_step(db, s2, "select");
  sqlite3_finalize(s2);
  sqlite3_finalize(s);

  printf("  inside a transaction\n");
  exec(db, "BEGIN");
  sqlite3_prepare_v2(db, "INSERT INTO t(b) VALUES('r'), ('s') RETURNING b", -1, &s, 0);
  ret_step(db, s, "insert");
  exec(db, "COMMIT");
  printf("    autocommit=%d\n", sqlite3_get_autocommit(db));
  ret_step(db, s, "insert");
  ret_step(db, s, "insert");
  exec(db, "COMMIT");
  sqlite3_finalize(s);
  printf("  rollback while rows are pending\n");
  exec(db, "BEGIN");
  sqlite3_prepare_v2(db, "INSERT INTO t(b) VALUES('u') RETURNING b", -1, &s, 0);
  ret_step(db, s, "insert");
  exec(db, "ROLLBACK");
  ret_step(db, s, "insert");
  sqlite3_finalize(s);
  rows(db, "SELECT count(*) FROM t");

  printf("  a commit-hook veto at the last step\n");
  sqlite3_commit_hook(db, commit_veto, 0);
  sqlite3_prepare_v2(db, "INSERT INTO t(b) VALUES('v') RETURNING b", -1, &s, 0);
  ret_step(db, s, "insert");
  ret_step(db, s, "insert");
  rc = sqlite3_reset(s);
  printf("    reset rc=%d\n", rc);
  ret_step(db, s, "insert");
  rc = sqlite3_finalize(s);
  printf("    finalize rc=%d\n", rc);
  sqlite3_commit_hook(db, 0, 0);
  rows(db, "SELECT count(*) FROM t");

  printf("  no rows\n");
  sqlite3_commit_hook(db, on_commit_print, 0);
  sqlite3_prepare_v2(db, "DELETE FROM t WHERE a > 100 RETURNING a", -1, &s, 0);
  ret_step(db, s, "delete");
  sqlite3_finalize(s);

  printf("  foreign keys\n");
  exec(db, "PRAGMA foreign_keys=ON; CREATE TABLE p(id PRIMARY KEY);"
           "CREATE TABLE c(x REFERENCES p DEFERRABLE INITIALLY DEFERRED);"
           "CREATE TABLE c2(x REFERENCES p);");
  sqlite3_prepare_v2(db, "INSERT INTO c VALUES(1), (2) RETURNING x", -1, &s, 0);
  ret_step(db, s, "deferred");
  ret_step(db, s, "deferred");
  ret_step(db, s, "deferred");
  rc = sqlite3_reset(s);
  printf("    reset rc=%d\n", rc);
  ret_step(db, s, "deferred again");
  rc = sqlite3_finalize(s);
  printf("    finalize rc=%d %s\n", rc, sqlite3_errmsg(db));
  sqlite3_prepare_v2(db, "INSERT INTO c2 VALUES(1) RETURNING x", -1, &s, 0);
  ret_step(db, s, "immediate");
  sqlite3_finalize(s);
  rows(db, "SELECT (SELECT count(*) FROM c), (SELECT count(*) FROM c2)");
  sqlite3_close(db2);
  sqlite3_close(db);
}

static void returning_fts(void) {
  static const char *mods[] = {"fts5", "fts4", 0};
  int i;
  for (i = 0; mods[i]; i++) {
    sqlite3 *db;
    sqlite3_stmt *s;
    char sql[200];
    printf("returning: %s authorizer order\n", mods[i]);
    ret_counts = 0;
    sqlite3_open(":memory:", &db);
    snprintf(sql, sizeof sql, "CREATE VIRTUAL TABLE f USING %s(a)", mods[i]);
    exec(db, sql);
    exec(db, "INSERT INTO f VALUES('x y')");
    sqlite3_commit_hook(db, on_commit_print, 0);
    sqlite3_set_authorizer(db, log_auth, 0);
    printf("    prepare\n");
    sqlite3_prepare_v2(db, "INSERT INTO f VALUES('a b'), ('c d') RETURNING a, rowid",
                       -1, &s, 0);
    ret_step(db, s, "insert");
    ret_step(db, s, "insert");
    ret_step(db, s, "insert");
    printf("    reset after the first row\n");
    sqlite3_reset(s);
    ret_step(db, s, "insert");
    sqlite3_reset(s);
    printf("    reset done\n");
    sqlite3_finalize(s);
    printf("    update\n");
    sqlite3_prepare_v2(db, "UPDATE f SET a = 'e' WHERE rowid = 1 RETURNING a", -1, &s, 0);
    ret_step(db, s, "update");
    ret_step(db, s, "update");
    sqlite3_finalize(s);
    sqlite3_set_authorizer(db, 0, 0);
    rows(db, "SELECT rowid, a FROM f");
    sqlite3_close(db);
    ret_counts = 1;
  }
}

static void explain_steps(void) {
  sqlite3 *db, *db2;
  sqlite3_stmt *s;
  char file[600];
  printf("explain: stepped\n");
  path(file, sizeof file, "explain.db");
  sqlite3_open(file, &db);
  sqlite3_open(file, &db2);
  exec(db, "CREATE TABLE t(a)");
  sqlite3_commit_hook(db, on_commit_print, 0);
  /* (Not the comment column: the oracle's library has no EXPLAIN comments.) */
  ret_ncol = 7;
  sqlite3_prepare_v2(db, "EXPLAIN INSERT INTO t VALUES(1)", -1, &s, 0);
  ret_step(db, s, "explain");
  ret_step(db, s, "explain");
  exec(db, "INSERT INTO t VALUES(5)");
  rows(db2, "SELECT count(*) FROM t");
  ret_step(db, s, "explain");
  sqlite3_reset(s);
  rows(db2, "SELECT count(*) FROM t");
  ret_step(db, s, "explain");
  while (sqlite3_step(s) == SQLITE_ROW) {}
  printf("    done: changes=%d\n", sqlite3_changes(db));
  sqlite3_finalize(s);
  exec(db, "INSERT INTO t VALUES(6)");
  sqlite3_prepare_v2(db, "EXPLAIN CREATE TABLE u(x)", -1, &s, 0);
  ret_col0 = 1;
  ret_ncol = 2;
  ret_step(db, s, "explain create");
  ret_col0 = 0;
  ret_ncol = 7;
  sqlite3_finalize(s);
  sqlite3_prepare_v2(db, "EXPLAIN SELECT * FROM t", -1, &s, 0);
  ret_step(db, s, "explain select");
  exec(db, "INSERT INTO t VALUES(7)");
  rows(db2, "SELECT count(*) FROM t");
  sqlite3_finalize(s);
  ret_ncol = 99;
  ret_col0 = 3;
  sqlite3_prepare_v2(db, "EXPLAIN QUERY PLAN DELETE FROM t WHERE a IN (SELECT a FROM t)",
                     -1, &s, 0);
  ret_step(db, s, "eqp");
  ret_step(db, s, "eqp");
  sqlite3_reset(s);
  ret_step(db, s, "eqp");
  sqlite3_finalize(s);
  ret_col0 = 0;
  /* Never stepped: no halt. */
  exec(db, "INSERT INTO t VALUES(8)");
  sqlite3_prepare_v2(db, "EXPLAIN INSERT INTO t VALUES(1)", -1, &s, 0);
  sqlite3_finalize(s);
  printf("    unstepped: changes=%d\n", sqlite3_changes(db));
  sqlite3_close(db2);
  sqlite3_close(db);
}

static void shared_cache_steps(void) {
  sqlite3 *a, *b;
  sqlite3_stmt *s;
  printf("shared cache: rows stepped\n");
  sqlite3_open_v2("file:sc?mode=memory&cache=shared", &a,
                  SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI, 0);
  sqlite3_open_v2("file:sc?mode=memory&cache=shared", &b,
                  SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI, 0);
  exec(a, "CREATE TABLE t(x); INSERT INTO t VALUES(1), (2), (3)");
  sqlite3_prepare_v2(a, "SELECT x FROM t", -1, &s, 0);
  ret_step(a, s, "select");
  exec(b, "INSERT INTO t VALUES(4)");
  ret_step(a, s, "select");
  ret_step(a, s, "select");
  ret_step(a, s, "select");
  exec(b, "INSERT INTO t VALUES(5)");
  sqlite3_reset(s);
  ret_step(a, s, "select");
  sqlite3_reset(s);
  exec(b, "INSERT INTO t VALUES(6)");
  sqlite3_finalize(s);
  sqlite3_prepare_v2(a, "INSERT INTO t VALUES(7), (8) RETURNING x", -1, &s, 0);
  ret_step(a, s, "insert");
  rows(b, "SELECT count(*) FROM t");
  ret_step(a, s, "insert");
  ret_step(a, s, "insert");
  rows(b, "SELECT count(*) FROM t");
  sqlite3_finalize(s);
  sqlite3_close(b);
  sqlite3_close(a);
}

/* ---- open_uri: file: URIs, the read-only fallback, a hot journal found by
** a read-only connection (SQLITE_READONLY_ROLLBACK). ---- */
#include <sys/stat.h>

static void uri_put32(unsigned char *p, unsigned v) {
  p[0] = v >> 24; p[1] = v >> 16; p[2] = v >> 8; p[3] = v;
}

/* The last path component of sqlite3_db_filename (the scratch directory
** differs between the two runs), or (null). */
static const char *uri_base(sqlite3 *db) {
  const char *f = sqlite3_db_filename(db, "main");
  const char *b;
  if (!f) return "(null)";
  b = strrchr(f, '/');
  return b ? b + 1 : f;
}

/* xexec without the SQL text (it holds the scratch directory). */
static void uri_exec(sqlite3 *db, const char *label, const char *sql) {
  char *err = 0;
  int rc = sqlite3_exec(db, sql, print_cb, 0, &err);
  printf("  exec %s rc=%d", label, rc);
  if (rc) printf(" ext=%d %s", sqlite3_extended_errcode(db), err ? err : "(null)");
  printf("\n");
  sqlite3_free(err);
}

static void uri_open(const char *label, const char *name, int flags) {
  sqlite3 *db = 0;
  int rc = sqlite3_open_v2(name, &db, flags, 0);
  printf("  %s: rc=%d ext=%d %s file=%s ro=%d\n", label, rc,
         sqlite3_extended_errcode(db), sqlite3_errmsg(db), uri_base(db),
         sqlite3_db_readonly(db, "main"));
  if (rc == SQLITE_OK) {
    xexec(db, "CREATE TABLE IF NOT EXISTS t(a, b); INSERT INTO t VALUES(1, 0)");
  }
  sqlite3_close(db);
}

/* A hot journal, written by hand: the database is committed with t's rows
** changed, and a journal holding pages 1 and 2 as they were before, as a
** writer that died mid-commit leaves it. */
static void uri_make_hot(const char *f) {
  char j[700];
  unsigned char pg[2][4096], hdr[512], b[4];
  static const unsigned char magic[8] = {0xd9, 0xd5, 0x05, 0xf9,
                                         0x20, 0xa1, 0x63, 0xd7};
  sqlite3 *db;
  FILE *fp;
  long sz;
  int k, i;
  snprintf(j, sizeof j, "%s-journal", f);
  chmod(f, 0644);
  remove(f);
  remove(j);
  sqlite3_open(f, &db);
  exec(db, "PRAGMA page_size=4096; CREATE TABLE t(a, b); "
           "INSERT INTO t VALUES(1, 0), (2, 0)");
  sqlite3_close(db);
  fp = fopen(f, "rb");
  fseek(fp, 0, SEEK_END);
  sz = ftell(fp);
  fseek(fp, 0, SEEK_SET);
  if (fread(pg[0], 1, 4096, fp) != 4096 || fread(pg[1], 1, 4096, fp) != 4096) {
    printf("  short read\n");
  }
  fclose(fp);
  sqlite3_open(f, &db);
  exec(db, "UPDATE t SET a = a + 10");
  sqlite3_close(db);
  memset(hdr, 0, sizeof hdr);
  memcpy(hdr, magic, 8);
  uri_put32(hdr + 8, 2);
  uri_put32(hdr + 12, 0x1234);
  uri_put32(hdr + 16, (unsigned)(sz / 4096));
  uri_put32(hdr + 20, 512);
  uri_put32(hdr + 24, 4096);
  fp = fopen(j, "wb");
  fwrite(hdr, 1, sizeof hdr, fp);
  for (k = 0; k < 2; k++) {
    unsigned ck = 0x1234;
    uri_put32(b, k + 1);
    fwrite(b, 1, 4, fp);
    fwrite(pg[k], 1, 4096, fp);
    for (i = 4096 - 200; i > 0; i -= 200) ck += pg[k][i];
    uri_put32(b, ck);
    fwrite(b, 1, 4, fp);
  }
  fclose(fp);
}

static void open_uri(void) {
  sqlite3 *db;
  char file[600], name[1400], sql[1500];
  const int RWC = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE;
  const int U = 0x40; /* SQLITE_OPEN_URI */
  printf("open_uri\n");
  path(file, sizeof file, "uri.db");
  snprintf(name, sizeof name, "file:%s", file);
  uri_open("plain", name, RWC | U);
  snprintf(name, sizeof name, "file:%s?mode=ro", file);
  uri_open("mode=ro", name, RWC | U);
  uri_open("mode=ro, no URI flag", name, SQLITE_OPEN_READWRITE);
  snprintf(name, sizeof name, "file:%s?mode=x", file);
  uri_open("mode=x", name, RWC | U);
  snprintf(name, sizeof name, "file:%s?mode=rwc", file);
  uri_open("mode=rwc of RW", name, SQLITE_OPEN_READWRITE | U);
  snprintf(name, sizeof name, "file:%s?mode=ro&mode=rw", file);
  uri_open("ro then rw", name, RWC | U);
  snprintf(name, sizeof name, "file:%s?cache=x", file);
  uri_open("cache=x", name, RWC | U);
  snprintf(name, sizeof name, "file:%s?vfs=nope", file);
  uri_open("vfs=nope", name, RWC | U);
  snprintf(name, sizeof name, "file:%s?vfs=unix-none", file);
  uri_open("vfs=unix-none", name, RWC | U);
  uri_open("authority", "file://host/x.db", RWC | U);
  snprintf(name, sizeof name, "file://localhost%s?immutable=1", file);
  uri_open("localhost, immutable", name, RWC | U);
  snprintf(name, sizeof name, "file:%s?nolock=1#frag", file);
  uri_open("nolock", name, RWC | U);
  snprintf(name, sizeof name, "file:%s-missing?mode=ro", file);
  uri_open("missing, mode=ro", name, RWC | U);
  uri_open("memory", "file:urimem?mode=memory", RWC | U);
  uri_open("memory ro", "file::memory:?mode=ro", RWC | U);
  uri_open(":memory: ro", ":memory:", SQLITE_OPEN_READONLY);
  uri_open("SQLITE_OPEN_MEMORY", "whatever", RWC | 0x80);
  uri_open("bad flags", "x.db", 0);
  /* sqlite3_uri_parameter & co. */
  snprintf(name, sizeof name, "file:%s?a=1&b=yes&c=%%41x&d", file);
  sqlite3_open_v2(name, &db, RWC | U, 0);
  {
    const char *f = sqlite3_db_filename(db, "main");
    printf("  params: a=%s b=%d c=%s d=[%s] e=%s n=%lld key1=%s key9=%s\n",
           sqlite3_uri_parameter(f, "a"), sqlite3_uri_boolean(f, "b", 0),
           sqlite3_uri_parameter(f, "c"), sqlite3_uri_parameter(f, "d"),
           sqlite3_uri_parameter(f, "e") ? "set" : "(null)",
           sqlite3_uri_int64(f, "a", -1), sqlite3_uri_key(f, 1),
           sqlite3_uri_key(f, 9) ? "set" : "(null)");
  }
  /* ATTACH reads URIs on a URI connection. */
  snprintf(sql, sizeof sql, "ATTACH 'file:%s?mode=ro' AS r", file);
  uri_exec(db, "attach mode=ro", sql);
  printf("  r ro=%d\n", sqlite3_db_readonly(db, "r"));
  xexec(db, "INSERT INTO r.t VALUES(2, 0)");
  xexec(db, "ATTACH 'file:x.db?mode=nope' AS q");
  snprintf(sql, sizeof sql, "ATTACH 'file:%s-nodir/x.db?mode=rw' AS q", file);
  if (sqlite3_exec(db, sql, 0, 0, 0)) {
    printf("  attach missing: ext=%d\n", sqlite3_extended_errcode(db));
  }
  xexec(db, "ATTACH 'file:urimem2?mode=memory' AS m; CREATE TABLE m.x(y)");
  sqlite3_close(db);

  /* The read-only fallback: a file that cannot be written. */
  chmod(file, 0444);
  sqlite3_open_v2(file, &db, RWC, 0);
  printf("  0444: ro=%d\n", sqlite3_db_readonly(db, "main"));
  xexec(db, "SELECT count(*) FROM t");
  xexec(db, "INSERT INTO t VALUES(3, 0)");
  xexec(db, "BEGIN IMMEDIATE; COMMIT");
  xexec(db, "PRAGMA user_version=3");
  xexec(db, "CREATE TEMP TABLE tt(x)");
  snprintf(sql, sizeof sql, "ATTACH '%s' AS a2", file);
  uri_exec(db, "attach 0444", sql);
  printf("  a2 ro=%d\n", sqlite3_db_readonly(db, "a2"));
  sqlite3_close(db);
  chmod(file, 0644);

  /* A hot journal found by a read-only connection. */
  uri_make_hot(file);
  sqlite3_open_v2(file, &db, SQLITE_OPEN_READONLY, 0);
  xexec(db, "SELECT sum(a) FROM t");
  xexec(db, "SELECT sum(a) FROM t");
  sqlite3_close(db);
  snprintf(name, sizeof name, "file:%s?mode=ro", file);
  sqlite3_open_v2(name, &db, RWC | U, 0);
  xexec(db, "SELECT sum(a) FROM t");
  sqlite3_close(db);
  snprintf(name, sizeof name, "file:%s?immutable=1", file);
  sqlite3_open_v2(name, &db, RWC | U, 0);
  xexec(db, "SELECT sum(a) FROM t");
  sqlite3_close(db);
  sqlite3_open_v2(":memory:", &db, SQLITE_OPEN_READONLY, 0);
  snprintf(sql, sizeof sql, "ATTACH '%s' AS h", file);
  uri_exec(db, "attach hot", sql);
  sqlite3_close(db);
  chmod(file, 0444);
  sqlite3_open_v2(file, &db, RWC, 0);
  xexec(db, "SELECT sum(a) FROM t");
  sqlite3_close(db);
  chmod(file, 0644);
  /* A read-write connection rolls it back. */
  sqlite3_open(file, &db);
  xexec(db, "SELECT sum(a) FROM t; PRAGMA integrity_check");
  sqlite3_close(db);
  snprintf(name, sizeof name, "%s-journal", file);
  printf("  journal left: %d\n", remove(name) == 0);
}

int main(int argc, char **argv) {
  snprintf(dir, sizeof dir, "%s", argc > 1 ? argv[1] : ".");
  collations();
  journal_mode();
  readonly();
  fts_denied(SQLITE_DENY);
  fts_denied(SQLITE_IGNORE);
  prepare_time();
  vtab_connect();
  fts5_ignored();
  fts_rebuild_rank();
  halt();
  ext_codes();
  open_readonly();
  exec_rows();
  writable_schema();
  busy_snapshot();
  step_codes();
  get_tables();
  seq_corrupt();
  returning_steps();
  returning_fts();
  explain_steps();
  shared_cache_steps();
  open_uri();
  return 0;
}
