/*
** C API test of prepared statements across another connection's schema
** change: connection B prepares a SELECT and an INSERT, connection A then
** drops and re-creates the table (reusing its root pages) and adds a column;
** B's statements, reset and stepped again, must follow the new schema (the
** automatic re-prepare of sqlite3_prepare_v2 on SQLITE_SCHEMA) and every
** write must land in the new b-trees. Expected values are what the real
** libsqlite3 returns.
*/
#include "sqlite3.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int failures = 0;
#define CHECK(name, cond) do { \
  if (cond) { printf("  ok   %s\n", name); } \
  else { printf("  FAIL %s\n", name); failures++; } \
} while (0)

/* The rows of `st` as "a|b|...;" text (NULL as empty), after a reset. */
static void rows(sqlite3_stmt *st, char *out, size_t n) {
  out[0] = 0;
  sqlite3_reset(st);
  while (sqlite3_step(st) == SQLITE_ROW) {
    int i, nc = sqlite3_column_count(st);
    for (i = 0; i < nc; i++) {
      const unsigned char *t = sqlite3_column_text(st, i);
      if (i) strncat(out, "|", n - strlen(out) - 1);
      if (t) strncat(out, (const char *)t, n - strlen(out) - 1);
    }
    strncat(out, ";", n - strlen(out) - 1);
  }
}

static int insert(sqlite3_stmt *ins, int a, int b) {
  sqlite3_reset(ins);
  sqlite3_bind_int(ins, 1, a);
  sqlite3_bind_int(ins, 2, b);
  return sqlite3_step(ins);
}

int main(void) {
  sqlite3 *a, *b;
  sqlite3_stmt *sel, *ins, *chk;
  char path[512], got[512];
  const char *dir = getenv("TMPDIR");
  int i;

  snprintf(path, sizeof path, "%s/graphitesql-capi-schema-reload.db",
           dir && *dir ? dir : "/tmp");
  remove(path);
  printf("schema_reload: %s\n", sqlite3_libversion());
  CHECK("open a", sqlite3_open(path, &a) == SQLITE_OK);
  CHECK("setup", sqlite3_exec(a,
    "CREATE TABLE t(a, b); CREATE INDEX ti ON t(a);"
    "INSERT INTO t VALUES(1, 2), (3, 4);", 0, 0, 0) == SQLITE_OK);
  CHECK("open b", sqlite3_open(path, &b) == SQLITE_OK);
  CHECK("prepare select",
    sqlite3_prepare_v2(b, "SELECT * FROM t ORDER BY a", -1, &sel, 0) == SQLITE_OK);
  CHECK("prepare insert",
    sqlite3_prepare_v2(b, "INSERT INTO t(a, b) VALUES(?1, ?2)", -1, &ins, 0) == SQLITE_OK);
  for (i = 0; i < 3; i++) rows(sel, got, sizeof got);
  CHECK("select before", strcmp(got, "1|2;3|4;") == 0);
  CHECK("insert before", insert(ins, 5, 6) == SQLITE_DONE);
  rows(sel, got, sizeof got);
  CHECK("select after insert", strcmp(got, "1|2;3|4;5|6;") == 0);

  /* A drops and re-creates t, reusing the freed root pages differently. */
  CHECK("foreign ddl", sqlite3_exec(a,
    "DROP TABLE t; CREATE TABLE u(x); CREATE TABLE t(a, b, c);"
    "CREATE INDEX tc ON t(c);", 0, 0, 0) == SQLITE_OK);
  rows(sel, got, sizeof got);
  CHECK("select sees the new empty table", strcmp(got, "") == 0);
  CHECK("insert into the new table", insert(ins, 7, 8) == SQLITE_DONE);
  rows(sel, got, sizeof got);
  CHECK("select after re-create", strcmp(got, "7|8|;") == 0);

  /* A adds a column: the re-prepared SELECT * returns it. */
  CHECK("foreign alter", sqlite3_exec(a,
    "ALTER TABLE t ADD COLUMN d DEFAULT 'x'", 0, 0, 0) == SQLITE_OK);
  rows(sel, got, sizeof got);
  CHECK("select sees the added column", strcmp(got, "7|8||x;") == 0);
  CHECK("column count follows", sqlite3_column_count(sel) == 4);
  CHECK("insert after alter", insert(ins, 9, 10) == SQLITE_DONE);
  rows(sel, got, sizeof got);
  CHECK("select after alter", strcmp(got, "7|8||x;9|10||x;") == 0);

  sqlite3_finalize(sel);
  sqlite3_finalize(ins);
  CHECK("prepare integrity_check",
    sqlite3_prepare_v2(a, "PRAGMA integrity_check", -1, &chk, 0) == SQLITE_OK);
  rows(chk, got, sizeof got);
  CHECK("integrity_check", strcmp(got, "ok;") == 0);
  sqlite3_finalize(chk);
  sqlite3_close(b);
  sqlite3_close(a);
  remove(path);
  if (failures) { printf("schema_reload: %d failure(s)\n", failures); return 1; }
  printf("schema_reload: all ok\n");
  return 0;
}
