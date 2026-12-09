/* sqlite3_carray_bind / carray() and sqlite_stmt through the C API. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>
#include "sqlite3.h"

static int failures = 0;
#define CHECK(cond, msg)                                              \
  do {                                                                \
    if (!(cond)) {                                                    \
      fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, msg);   \
      failures++;                                                     \
    }                                                                 \
  } while (0)

static int n_freed = 0;
static void counting_free(void *p) {
  (void)p;
  n_freed++;
}

/* The rows of stmt's first column, as text joined with ','. */
static void collect(sqlite3_stmt *st, char *out, size_t n) {
  out[0] = 0;
  int rc;
  while ((rc = sqlite3_step(st)) == SQLITE_ROW) {
    const char *z = (const char *)sqlite3_column_text(st, 0);
    if (out[0]) strncat(out, ",", n - strlen(out) - 1);
    strncat(out, z ? z : "NULL", n - strlen(out) - 1);
  }
  CHECK(rc == SQLITE_DONE, "step did not finish");
}

int main(void) {
  sqlite3 *db;
  sqlite3_stmt *st;
  char buf[512];
  CHECK(sqlite3_open(":memory:", &db) == SQLITE_OK, "open");

  /* int32 */
  int a32[] = {3, 1, 4, 1, 5};
  CHECK(sqlite3_prepare_v2(db, "SELECT value FROM carray(?1)", -1, &st, 0) == SQLITE_OK,
        "prepare");
  CHECK(sqlite3_carray_bind(st, 1, a32, 5, SQLITE_CARRAY_INT32, SQLITE_STATIC) == SQLITE_OK,
        "bind int32");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "3,1,4,1,5") == 0, buf);
  /* A second run sees the same binding. */
  sqlite3_reset(st);
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "3,1,4,1,5") == 0, buf);
  sqlite3_finalize(st);

  /* int64, the hidden columns */
  sqlite3_int64 a64[] = {10000000000LL, -2};
  CHECK(sqlite3_prepare_v2(db,
                           "SELECT value || ':' || count || ':' || ctype FROM carray(?)",
                           -1, &st, 0) == SQLITE_OK,
        "prepare 64");
  CHECK(sqlite3_carray_bind(st, 1, a64, 2, SQLITE_CARRAY_INT64, SQLITE_TRANSIENT) == SQLITE_OK,
        "bind int64");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "10000000000:2:int64,-2:2:int64") == 0, buf);
  sqlite3_finalize(st);

  /* double */
  double ad[] = {1.5, -0.25};
  CHECK(sqlite3_prepare_v2(db, "SELECT sum(value) FROM carray(?1)", -1, &st, 0) == SQLITE_OK,
        "prepare dbl");
  CHECK(sqlite3_carray_bind(st, 1, ad, 2, SQLITE_CARRAY_DOUBLE, SQLITE_STATIC) == SQLITE_OK,
        "bind double");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "1.25") == 0, buf);
  sqlite3_finalize(st);

  /* text, with a NULL element; the destructor runs at finalize */
  const char *az[] = {"alpha", NULL, "gamma"};
  n_freed = 0;
  CHECK(sqlite3_prepare_v2(db, "SELECT quote(value) FROM carray(?1)", -1, &st, 0) == SQLITE_OK,
        "prepare text");
  CHECK(sqlite3_carray_bind(st, 1, (void *)az, 3, SQLITE_CARRAY_TEXT, counting_free) ==
            SQLITE_OK,
        "bind text");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "'alpha',NULL,'gamma'") == 0, buf);
  CHECK(n_freed == 0, "destructor ran early");
  /* Rebinding releases the first binding. */
  sqlite3_reset(st);
  CHECK(sqlite3_carray_bind(st, 1, (void *)az, 1, SQLITE_CARRAY_TEXT, counting_free) ==
            SQLITE_OK,
        "rebind text");
  CHECK(n_freed == 1, "destructor not run on rebind");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "'alpha'") == 0, buf);
  sqlite3_finalize(st);
  CHECK(n_freed == 2, "destructor not run on finalize");

  /* blob (struct iovec) */
  struct iovec iv[2];
  iv[0].iov_base = (void *)"\x01\x02";
  iv[0].iov_len = 2;
  iv[1].iov_base = (void *)"Z";
  iv[1].iov_len = 1;
  CHECK(sqlite3_prepare_v2(db, "SELECT hex(value) FROM carray(?1)", -1, &st, 0) == SQLITE_OK,
        "prepare blob");
  CHECK(sqlite3_carray_bind(st, 1, iv, 2, SQLITE_CARRAY_BLOB, SQLITE_TRANSIENT) == SQLITE_OK,
        "bind blob");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "0102,5A") == 0, buf);
  sqlite3_finalize(st);

  /* A bad type code fails and runs the destructor. */
  n_freed = 0;
  CHECK(sqlite3_prepare_v2(db, "SELECT value FROM carray(?1)", -1, &st, 0) == SQLITE_OK,
        "prepare bad");
  CHECK(sqlite3_carray_bind(st, 1, a32, 5, 9, counting_free) == SQLITE_ERROR, "bad flags");
  CHECK(n_freed == 1, "destructor not run on error");
  sqlite3_finalize(st);

  /* carray in an IN on a table. */
  CHECK(sqlite3_exec(db, "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(3),(4),(5);", 0, 0,
                     0) == SQLITE_OK,
        "setup");
  int pick[] = {2, 4, 9};
  CHECK(sqlite3_prepare_v2(db, "SELECT group_concat(a) FROM t WHERE a IN carray(?1)", -1, &st,
                           0) == SQLITE_OK,
        "prepare in");
  CHECK(sqlite3_carray_bind(st, 1, pick, 3, SQLITE_CARRAY_INT32, SQLITE_STATIC) == SQLITE_OK,
        "bind in");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf, "2,4") == 0, buf);
  sqlite3_finalize(st);

  /* sqlite_stmt lists the prepared statements, newest first. */
  sqlite3_stmt *idle;
  CHECK(sqlite3_prepare_v2(db, "SELECT 1, 2", -1, &idle, 0) == SQLITE_OK, "prepare idle");
  CHECK(sqlite3_prepare_v2(db, "SELECT sql || '|' || ncol || '|' || busy FROM sqlite_stmt", -1,
                           &st, 0) == SQLITE_OK,
        "prepare stmt");
  collect(st, buf, sizeof buf);
  CHECK(strcmp(buf,
               "SELECT sql || '|' || ncol || '|' || busy FROM sqlite_stmt|1|1,"
               "SELECT 1, 2|2|0") == 0,
        buf);
  sqlite3_finalize(st);
  sqlite3_finalize(idle);

  sqlite3_close(db);
  if (failures) {
    fprintf(stderr, "%d failure(s)\n", failures);
    return 1;
  }
  printf("carray: all checks passed\n");
  return 0;
}
