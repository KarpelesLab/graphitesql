/*
** C API test of SELECTs running on the VM: `sqlite3_step`
** returns the rows of the VM program one at a time (no materialised result),
** `sqlite3_reset` + rebinding re-runs the cached program, and writes made by
** other statements of the same connection between two steps are seen the way
** SQLite's cursors see them (the stepping cursor re-seeks). Every expected
** value is what the real libsqlite3 returns; run.sh also runs this file
** against the real library when it is available.
*/
#include "sqlite3.h"
#include <stdio.h>
#include <string.h>

static int failures = 0;
#define CHECK(name, cond) do { \
  if (cond) { printf("  ok   %s\n", name); } \
  else { printf("  FAIL %s\n", name); failures++; } \
} while (0)

/* Counts its calls; a read of column `b` is answered SQLITE_IGNORE. */
static int auth_cb(void *arg, int op, const char *a1, const char *a2,
                   const char *db, const char *ctx) {
  (void)a1; (void)db; (void)ctx;
  ++*(int *)arg;
  return (op == SQLITE_READ && a2 && strcmp(a2, "b") == 0) ? SQLITE_IGNORE : SQLITE_OK;
}

int main(void) {
  sqlite3 *db;
  sqlite3_stmt *st, *ins, *del;
  int rc, n, i;
  long long sum;

  printf("vm_stream: %s\n", sqlite3_libversion());
  CHECK("open", sqlite3_open(":memory:", &db) == SQLITE_OK);
  rc = sqlite3_exec(db,
    "CREATE TABLE t(a INTEGER PRIMARY KEY, b INT, c TEXT);"
    "CREATE INDEX tb ON t(b);", 0, 0, 0);
  CHECK("schema", rc == SQLITE_OK);

  /* Fill through one prepared INSERT, reset and rebound each time. */
  sqlite3_exec(db, "BEGIN", 0, 0, 0);
  rc = sqlite3_prepare_v2(db, "INSERT INTO t VALUES(?1, ?2, ?3)", -1, &ins, 0);
  CHECK("prepare insert", rc == SQLITE_OK);
  for (i = 1; i <= 1000; i++) {
    char buf[32];
    snprintf(buf, sizeof buf, "row %d", i);
    sqlite3_bind_int(ins, 1, i);
    sqlite3_bind_int(ins, 2, i % 10);
    sqlite3_bind_text(ins, 3, buf, -1, SQLITE_TRANSIENT);
    if (sqlite3_step(ins) != SQLITE_DONE) break;
    sqlite3_reset(ins);
  }
  CHECK("1000 inserts", i == 1001);
  sqlite3_finalize(ins);
  sqlite3_exec(db, "COMMIT", 0, 0, 0);

  /* Point query, reset + rebind many times. */
  rc = sqlite3_prepare_v2(db, "SELECT b, c FROM t WHERE a = ?1", -1, &st, 0);
  CHECK("prepare point", rc == SQLITE_OK);
  CHECK("column_count before step", sqlite3_column_count(st) == 2);
  n = 0;
  for (i = 1; i <= 1000; i += 7) {
    sqlite3_bind_int(st, 1, i);
    if (sqlite3_step(st) == SQLITE_ROW && sqlite3_column_int(st, 0) == i % 10) {
      char want[32];
      snprintf(want, sizeof want, "row %d", i);
      if (strcmp((const char *)sqlite3_column_text(st, 1), want) == 0) n++;
    }
    if (sqlite3_step(st) != SQLITE_DONE) n = -100000;
    sqlite3_reset(st);
  }
  CHECK("point queries", n == 143);
  CHECK("column name", strcmp(sqlite3_column_name(st, 1), "c") == 0);
  sqlite3_finalize(st);

  /* Scan, stepping a row at a time. */
  rc = sqlite3_prepare_v2(db, "SELECT a, b FROM t WHERE b = ?1", -1, &st, 0);
  sqlite3_bind_int(st, 1, 3);
  n = 0; sum = 0;
  while (sqlite3_step(st) == SQLITE_ROW) {
    n++;
    sum += sqlite3_column_int64(st, 0);
    CHECK("data_count", n > 1 || sqlite3_data_count(st) == 2);
  }
  CHECK("index scan rows", n == 100);
  CHECK("index scan sum", sum == 49800);
  CHECK("data_count after done", sqlite3_data_count(st) == 0);
  /* Stepping a finished statement resets it and runs it again. */
  CHECK("auto-reset after done", sqlite3_step(st) == SQLITE_ROW &&
        sqlite3_column_int(st, 0) == 3);
  sqlite3_finalize(st);

  /* Delete rows ahead of and behind a running scan (same connection). */
  rc = sqlite3_prepare_v2(db, "SELECT a FROM t WHERE a > 0", -1, &st, 0);
  rc |= sqlite3_prepare_v2(db, "DELETE FROM t WHERE a = ?1", -1, &del, 0);
  CHECK("prepare scan+delete", rc == SQLITE_OK);
  n = 0; sum = 0;
  while (sqlite3_step(st) == SQLITE_ROW) {
    long long a = sqlite3_column_int64(st, 0);
    n++;
    sum += a;
    /* Delete the current row and the next one. */
    sqlite3_bind_int64(del, 1, a);
    sqlite3_step(del); sqlite3_reset(del);
    sqlite3_bind_int64(del, 1, a + 1);
    sqlite3_step(del); sqlite3_reset(del);
  }
  CHECK("scan while deleting visits every other row", n == 500);
  CHECK("scan while deleting sum", sum == 250000);
  sqlite3_finalize(st);
  sqlite3_finalize(del);
  rc = sqlite3_prepare_v2(db, "SELECT count(*) FROM t", -1, &st, 0);
  CHECK("count prepare", rc == SQLITE_OK);
  CHECK("count step", sqlite3_step(st) == SQLITE_ROW);
  CHECK("table empty", sqlite3_column_int(st, 0) == 0);
  sqlite3_finalize(st);

  /* A statement left mid-scan, then reset and finalized: no lock leaks. */
  sqlite3_exec(db, "INSERT INTO t VALUES(1, 1, 'x'), (2, 2, 'y')", 0, 0, 0);
  rc = sqlite3_prepare_v2(db, "SELECT a FROM t", -1, &st, 0);
  CHECK("partial step", sqlite3_step(st) == SQLITE_ROW);
  sqlite3_reset(st);
  CHECK("rerun after reset", sqlite3_step(st) == SQLITE_ROW &&
        sqlite3_column_int(st, 0) == 1);
  sqlite3_finalize(st);
  rc = sqlite3_exec(db, "CREATE TABLE after(x)", 0, 0, 0);
  CHECK("ddl after partial scans", rc == SQLITE_OK);

  /* An attached and a TEMP database: a scan of an attached table while
  ** another statement deletes from it re-seeks on that database. */
  rc = sqlite3_exec(db,
    "ATTACH ':memory:' AS aux;"
    "CREATE TABLE aux.s(a INTEGER PRIMARY KEY, b INT);"
    "CREATE TEMP TABLE tt(x);"
    "INSERT INTO tt VALUES(7);"
    "INSERT INTO aux.s SELECT i, i FROM (WITH RECURSIVE n(i) AS"
    " (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100) SELECT i FROM n);", 0, 0, 0);
  CHECK("attach + temp setup", rc == SQLITE_OK);
  if (rc != SQLITE_OK) printf("    (%s)\n", sqlite3_errmsg(db));
  rc = sqlite3_prepare_v2(db, "SELECT a, (SELECT x FROM tt) FROM aux.s", -1, &st, 0);
  CHECK("prepare attached scan", rc == SQLITE_OK);
  rc = sqlite3_prepare_v2(db, "DELETE FROM aux.s WHERE a = ?1", -1, &del, 0);
  CHECK("prepare attached delete", rc == SQLITE_OK);
  n = 0;
  sum = 0;
  while (sqlite3_step(st) == SQLITE_ROW) {
    long long a = sqlite3_column_int64(st, 0);
    n++;
    sum += a + sqlite3_column_int(st, 1);
    sqlite3_bind_int64(del, 1, a + 1);
    sqlite3_step(del); sqlite3_reset(del);
  }
  CHECK("attached scan while deleting visits every other row", n == 50);
  CHECK("attached scan while deleting sum", sum == 2500 + 50 * 7);
  sqlite3_finalize(del);
  /* Reset: the prepared program runs again. */
  sqlite3_reset(st);
  n = 0;
  while (sqlite3_step(st) == SQLITE_ROW) n++;
  CHECK("attached scan rerun", n == 50);
  sqlite3_finalize(st);

  /* The authorizer runs when the statement is prepared, not when a reset
  ** statement runs again; a column read answered SQLITE_IGNORE is NULL. */
  {
    int calls = 0, after_first;
    sqlite3_set_authorizer(db, auth_cb, &calls);
    rc = sqlite3_prepare_v2(db, "SELECT a, b FROM aux.s WHERE a < 4", -1, &st, 0);
    CHECK("prepare with authorizer", rc == SQLITE_OK);
    n = 0;
    while (sqlite3_step(st) == SQLITE_ROW) {
      if (sqlite3_column_type(st, 1) == SQLITE_NULL) n++;
    }
    CHECK("ignored column reads NULL", n == 2);
    after_first = calls;
    CHECK("authorizer consulted", after_first > 0);
    sqlite3_reset(st);
    while (sqlite3_step(st) == SQLITE_ROW) {}
    CHECK("reset statement not authorized again", calls == after_first);
    sqlite3_finalize(st);
    sqlite3_set_authorizer(db, 0, 0);
  }

  /* A SELECT whose virtual table writes: FTS3's optimize() merges the
  ** segments, and a later read of the shadow table sees the merge. */
  rc = sqlite3_exec(db,
    "CREATE VIRTUAL TABLE f USING fts3(c);"
    "INSERT INTO f VALUES('a b'); INSERT INTO f VALUES('c d');", 0, 0, 0);
  CHECK("fts3 table", rc == SQLITE_OK);
  rc = sqlite3_prepare_v2(db, "SELECT optimize(f) FROM f LIMIT 1", -1, &st, 0);
  CHECK("prepare optimize", rc == SQLITE_OK);
  rc = sqlite3_step(st);
  CHECK("optimize row", rc == SQLITE_ROW
        && strcmp((const char *)sqlite3_column_text(st, 0), "Index optimized") == 0);
  CHECK("optimize done", sqlite3_step(st) == SQLITE_DONE);
  sqlite3_finalize(st);
  rc = sqlite3_prepare_v2(db, "SELECT count(*) FROM f_segdir", -1, &st, 0);
  CHECK("one segment", rc == SQLITE_OK && sqlite3_step(st) == SQLITE_ROW
        && sqlite3_column_int(st, 0) == 1);
  sqlite3_finalize(st);

  sqlite3_close(db);
  printf("%s (%d failures)\n", failures ? "FAILED" : "PASSED", failures);
  return failures != 0;
}
