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
**     and a denied internal statement failing the module's operation;
**   - PRAGMA journal_mode=OFF on an in-memory database.
**
** Usage: api_diff DIR (a scratch directory for database files).
*/
#include "sqlite3.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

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
static int deny_auth(void *p, int code, const char *a1, const char *a2,
                     const char *db, const char *ctx) {
  (void)p; (void)db; (void)ctx;
  if (deny_name && code == deny_code &&
      ((a1 && !strcmp(a1, deny_name)) || (a2 && !strcmp(a2, deny_name))))
    return SQLITE_DENY;
  return SQLITE_OK;
}

static void fts_denied(void) {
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
  printf("fts: denied internal statements\n");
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

int main(int argc, char **argv) {
  snprintf(dir, sizeof dir, "%s", argc > 1 ? argv[1] : ".");
  collations();
  journal_mode();
  readonly();
  fts_denied();
  return 0;
}
