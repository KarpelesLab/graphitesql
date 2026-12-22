/* Oracle harness for tests/query_stmt_meta.rs: prints what sqlite3 reports
 * about prepared statements before they run.
 *
 *   stmt_meta SETUP SQL...
 *
 * runs SETUP (sqlite3_exec) on an in-memory database, then for each SQL
 * prints one line per item:
 *   cols N / col I NAME|DECLTYPE / params N / param I NAME
 * (NULL prints as "-"), or "error MSG" when SQL does not prepare. Built
 * against the SQLite amalgamation by the test itself. */
#include <stdio.h>
#include "sqlite3.h"

static const char *s(const char *p) { return p ? p : "-"; }

int main(int argc, char **argv) {
  sqlite3 *db;
  char *err = 0;
  if (argc < 2) return 2;
  sqlite3_open(":memory:", &db);
  if (sqlite3_exec(db, argv[1], 0, 0, &err) != SQLITE_OK) {
    fprintf(stderr, "setup: %s\n", err);
    return 1;
  }
  for (int a = 2; a < argc; a++) {
    sqlite3_stmt *st = 0;
    printf("sql %s\n", argv[a]);
    if (sqlite3_prepare_v2(db, argv[a], -1, &st, 0) != SQLITE_OK) {
      printf("error %s\n", sqlite3_errmsg(db));
      continue;
    }
    int n = sqlite3_column_count(st);
    printf("cols %d\n", n);
    for (int i = 0; i < n; i++)
      printf("col %d %s|%s\n", i, s(sqlite3_column_name(st, i)),
             s(sqlite3_column_decltype(st, i)));
    n = sqlite3_bind_parameter_count(st);
    printf("params %d\n", n);
    for (int i = 1; i <= n; i++)
      printf("param %d %s\n", i, s(sqlite3_bind_parameter_name(st, i)));
    sqlite3_finalize(st);
  }
  sqlite3_close(db);
  return 0;
}
