/*
** End-to-end C test for graphitesql's `capi` feature: drives the library exactly as a real
** libsqlite3 consumer would (open, exec, prepare/bind/step/column, finalize,
** close) and checks results. Compiled and run by tests/run.sh against both this
** shim and (when present) the real libsqlite3 to confirm behavioural parity.
*/
#include "sqlite3.h"
#include <stdio.h>
#include <string.h>
#include <stdlib.h>
#include <ctype.h>

static int failures = 0;
#define CHECK(name, cond) do { \
  if (cond) { printf("  ok   %s\n", name); } \
  else { printf("  FAIL %s\n", name); failures++; } \
} while (0)

static int count_cb(void *arg, int ncol, char **vals, char **names) {
  (void)ncol; (void)names;
  int *sum = (int *)arg;
  *sum += atoi(vals[0]);
  return 0;
}

/* A user-defined scalar: times_k(x) = x * k, where k is the app pointer. */
static void times_k(sqlite3_context *ctx, int argc, sqlite3_value **argv) {
  (void)argc;
  long long k = *(long long *)sqlite3_user_data(ctx);
  sqlite3_result_int64(ctx, sqlite3_value_int64(argv[0]) * k);
}

/* A UDF that returns an N-byte all-zeroes blob via sqlite3_result_zeroblob. */
static void zb(sqlite3_context *ctx, int argc, sqlite3_value **argv) {
  (void)argc;
  sqlite3_result_zeroblob(ctx, (int)sqlite3_value_int64(argv[0]));
}

/* A UDF that echoes its argument back via sqlite3_result_value. */
static void echo_fn(sqlite3_context *ctx, int argc, sqlite3_value **argv) {
  (void)argc;
  sqlite3_result_value(ctx, argv[0]);
}

/* A UDF that concatenates its two text args. */
static void concat2(sqlite3_context *ctx, int argc, sqlite3_value **argv) {
  (void)argc;
  char buf[128];
  snprintf(buf, sizeof buf, "%s%s",
           (const char *)sqlite3_value_text(argv[0]),
           (const char *)sqlite3_value_text(argv[1]));
  sqlite3_result_text(ctx, buf, -1, SQLITE_TRANSIENT);
}

/* A user-defined aggregate: sum_sq(x) = sum of x*x, accumulated in per-group
   state obtained from sqlite3_aggregate_context. */
struct sumsq { long long total; };
static void sumsq_step(sqlite3_context *ctx, int argc, sqlite3_value **argv) {
  (void)argc;
  struct sumsq *st = (struct sumsq *)sqlite3_aggregate_context(ctx, sizeof(struct sumsq));
  long long x = sqlite3_value_int64(argv[0]);
  st->total += x * x;
}
static void sumsq_final(sqlite3_context *ctx) {
  struct sumsq *st = (struct sumsq *)sqlite3_aggregate_context(ctx, sizeof(struct sumsq));
  sqlite3_result_int64(ctx, st ? st->total : 0);
}

/* A no-op step with a mismatched final signature is an invalid combination. */
static void lone_step(sqlite3_context *c, int n, sqlite3_value **v) { (void)c; (void)n; (void)v; }

/* Custom collation: reverse of BINARY (memcmp negated). */
static int rev_collation(void *arg, int nx, const void *x, int ny, const void *y) {
  (void)arg;
  int n = nx < ny ? nx : ny;
  int c = memcmp(x, y, (size_t)n);
  if (c == 0) c = nx - ny;
  return -c; /* reverse */
}

/* Custom collation equal to NOCASE (ASCII case-insensitive). */
static int nocase_collation(void *arg, int nx, const void *x, int ny, const void *y) {
  (void)arg;
  const unsigned char *a = x, *b = y;
  int n = nx < ny ? nx : ny;
  for (int i = 0; i < n; i++) {
    int ca = toupper(a[i]), cb = toupper(b[i]);
    if (ca != cb) return ca - cb;
  }
  return nx - ny;
}

/* sqlite3_create_collation_v2 destructor: counts calls on an int app pointer. */
static void count_destroy(void *arg) { (*(int *)arg)++; }

/* A UTF-16 collation: memcmp of the operands, and records that every operand
   arrived as an even number of bytes (UTF-16). */
static int utf16_odd = 0, utf16_calls = 0;
static int memcmp16_collation(void *arg, int nx, const void *x, int ny, const void *y) {
  (void)arg;
  utf16_calls++;
  if ((nx & 1) || (ny & 1)) utf16_odd = 1;
  int n = nx < ny ? nx : ny;
  int c = memcmp(x, y, (size_t)n);
  return c ? c : nx - ny;
}

/* Collation-needed callbacks: register the requested name as REV. */
static int needed_calls = 0, needed16_calls = 0;
static char needed_name[64];
static void coll_needed(void *arg, sqlite3 *db, int enc, const char *name) {
  (void)arg; (void)enc;
  needed_calls++;
  snprintf(needed_name, sizeof needed_name, "%s", name);
  if (strcmp(name, "lazyrev") == 0)
    sqlite3_create_collation(db, name, SQLITE_UTF8, NULL, rev_collation);
}
static void coll_needed16(void *arg, sqlite3 *db, int enc, const void *name) {
  (void)arg; (void)enc;
  needed16_calls++;
  /* Re-register under the same (UTF-16) name. */
  sqlite3_create_collation16(db, name, SQLITE_UTF8, NULL, rev_collation);
}

/* Update-hook accounting for the test below. */
static int uh_inserts = 0, uh_updates = 0, uh_deletes = 0;
static long long uh_last_rowid = 0;
static void update_cb(void *arg, int op, const char *db, const char *tbl, long long rowid) {
  (void)arg; (void)db; (void)tbl;
  if (op == SQLITE_INSERT) uh_inserts++;
  else if (op == SQLITE_UPDATE) uh_updates++;
  else if (op == SQLITE_DELETE) uh_deletes++;
  uh_last_rowid = rowid;
}

static int ch_commits = 0, rh_rollbacks = 0, ch_veto = 0;
static int commit_cb(void *arg) { (void)arg; ch_commits++; return ch_veto; }
static void rollback_cb(void *arg) { (void)arg; rh_rollbacks++; }

/* Authorizer: deny every write action (a read-only sandbox). */
static int deny_writes_cb(void *arg, int action, const char *a1, const char *a2,
                          const char *db, const char *trig) {
  (void)arg; (void)a1; (void)a2; (void)db; (void)trig;
  if (action == SQLITE_INSERT || action == SQLITE_UPDATE ||
      action == SQLITE_DELETE || action == SQLITE_DROP_TABLE ||
      action == SQLITE_CREATE_TABLE)
    return SQLITE_DENY;
  return SQLITE_OK;
}

/* Per-column / per-call authorizer codes: deny reading column `k`, deny the
** function `random`, ignore reads of column `b`, and log the codes seen. */
static int seen_read = 0, seen_func = 0, seen_update_col = 0;
static int column_auth_cb(void *arg, int action, const char *a1, const char *a2,
                          const char *db, const char *trig) {
  (void)arg; (void)a1; (void)db; (void)trig;
  if (action == SQLITE_READ) {
    seen_read++;
    if (a2 && strcmp(a2, "k") == 0) return SQLITE_DENY;
    if (a2 && strcmp(a2, "b") == 0) return SQLITE_IGNORE;
  }
  if (action == SQLITE_FUNCTION) {
    seen_func++;
    if (a2 && strcmp(a2, "random") == 0) return SQLITE_DENY;
  }
  if (action == SQLITE_UPDATE && a2) seen_update_col++;
  return SQLITE_OK;
}

/* A UDF returning "<arg>" built with sqlite3_str + sqlite3_result_str. */
static void str_fn(sqlite3_context *ctx, int argc, sqlite3_value **argv) {
  (void)argc;
  sqlite3_str *p = sqlite3_str_new(NULL);
  sqlite3_str_appendchar(p, 1, '<');
  sqlite3_str_appendall(p, (const char *)sqlite3_value_text(argv[0]));
  sqlite3_str_appendchar(p, 1, '>');
  sqlite3_result_str(ctx, p, SQLITE_FINISH);
}

/* The first column of the first row of `sql` as text (static buffer). */
static const char *scalar_text(sqlite3 *db, const char *sql) {
  static char buf[256];
  sqlite3_stmt *st = NULL;
  buf[0] = 0;
  if (sqlite3_prepare_v2(db, sql, -1, &st, NULL) == SQLITE_OK && sqlite3_step(st) == SQLITE_ROW) {
    const unsigned char *t = sqlite3_column_text(st, 0);
    snprintf(buf, sizeof buf, "%s", t ? (const char *)t : "");
  }
  sqlite3_finalize(st);
  return buf;
}

int main(void) {
  sqlite3 *db = NULL;
  int rc = sqlite3_open(":memory:", &db);
  CHECK("open :memory:", rc == SQLITE_OK && db != NULL);

  rc = sqlite3_exec(db,
      "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, score REAL, data BLOB)",
      NULL, NULL, NULL);
  CHECK("create table", rc == SQLITE_OK);

  /* Parameterized inserts via prepare/bind/step. */
  sqlite3_stmt *ins = NULL;
  rc = sqlite3_prepare_v2(db, "INSERT INTO t(name, score) VALUES(?1, ?2)", -1, &ins, NULL);
  CHECK("prepare insert", rc == SQLITE_OK && ins != NULL);

  const char *names[] = {"alice", "bob", "carol"};
  double scores[]     = {1.5,     2.25,  3.0};
  for (int i = 0; i < 3; i++) {
    sqlite3_reset(ins);
    sqlite3_clear_bindings(ins);
    sqlite3_bind_text(ins, 1, names[i], -1, SQLITE_TRANSIENT);
    sqlite3_bind_double(ins, 2, scores[i]);
    rc = sqlite3_step(ins);
    CHECK("insert step -> DONE", rc == SQLITE_DONE);
  }
  CHECK("last_insert_rowid == 3", sqlite3_last_insert_rowid(db) == 3);
  sqlite3_finalize(ins);

  /* Query back with a bound filter. */
  sqlite3_stmt *sel = NULL;
  rc = sqlite3_prepare_v2(db,
      "SELECT id, name, score FROM t WHERE score >= ?1 ORDER BY id", -1, &sel, NULL);
  CHECK("prepare select", rc == SQLITE_OK);
  sqlite3_bind_double(sel, 1, 2.0);

  CHECK("column_count == 3", sqlite3_column_count(sel) == 3);

  int rows = 0;
  long long ids = 0;
  char last_name[64] = {0};
  double last_score = 0;
  while ((rc = sqlite3_step(sel)) == SQLITE_ROW) {
    ids += sqlite3_column_int64(sel, 0);
    strncpy(last_name, (const char *)sqlite3_column_text(sel, 1), sizeof last_name - 1);
    last_score = sqlite3_column_double(sel, 2);
    CHECK("col0 type INTEGER", sqlite3_column_type(sel, 0) == SQLITE_INTEGER);
    CHECK("col1 type TEXT", sqlite3_column_type(sel, 1) == SQLITE_TEXT);
    CHECK("col2 type FLOAT", sqlite3_column_type(sel, 2) == SQLITE_FLOAT);
    rows++;
  }
  CHECK("select returned DONE", rc == SQLITE_DONE);
  CHECK("two rows matched (bob, carol)", rows == 2);
  CHECK("id sum 2+3", ids == 5);
  CHECK("last row name carol", strcmp(last_name, "carol") == 0);
  CHECK("last row score 3.0", last_score == 3.0);

  /* Column name introspection. */
  CHECK("column_name(1) == name", strcmp(sqlite3_column_name(sel, 1), "name") == 0);
  sqlite3_finalize(sel);

  /* UPDATE reports changes. */
  rc = sqlite3_exec(db, "UPDATE t SET score = score + 1", NULL, NULL, NULL);
  CHECK("update ok", rc == SQLITE_OK);
  CHECK("changes == 3", sqlite3_changes(db) == 3);

  /* exec + callback aggregation. */
  int total = 0;
  rc = sqlite3_exec(db, "SELECT count(*) FROM t", count_cb, &total, NULL);
  CHECK("exec callback ok", rc == SQLITE_OK);
  CHECK("callback saw count 3", total == 3);

  /* Error reporting. */
  char *emsg = NULL;
  rc = sqlite3_exec(db, "SELECT * FROM nope", NULL, NULL, &emsg);
  CHECK("bad query -> error", rc == SQLITE_ERROR);
  CHECK("errmsg mentions table", emsg && strstr(emsg, "no such table: nope"));
  sqlite3_free(emsg);

  /* sqlite3_error_offset: a syntax error reports the offending token's byte
   * offset (the repeated `=` in `===`); a resolution error reports the offset
   * of the unresolved name (as SQLite does since 3.41). The shim
   * parses lazily, so the error surfaces at step. */
  const char *serr_sql = "SELECT 1 FROM t WHERE score === 1";
  sqlite3_stmt *serr = NULL;
  rc = sqlite3_prepare_v2(db, serr_sql, -1, &serr, NULL);
  CHECK("syntax error prepares (lazy)", rc == SQLITE_OK && serr != NULL);
  CHECK("syntax error -> ERROR at step", sqlite3_step(serr) == SQLITE_ERROR);
  int erroff = sqlite3_error_offset(db);
  CHECK("error_offset points at a '=' token", erroff >= 0 && serr_sql[erroff] == '=');
  sqlite3_finalize(serr);
  sqlite3_stmt *rerr = NULL;
  rc = sqlite3_prepare_v2(db, "SELECT nope FROM t", -1, &rerr, NULL);
  CHECK("resolution error prepares (lazy)", rc == SQLITE_OK && rerr != NULL);
  CHECK("no-such-column -> ERROR at step", sqlite3_step(rerr) == SQLITE_ERROR);
  CHECK("error_offset points at the unresolved column", sqlite3_error_offset(db) == 7);
  sqlite3_finalize(rerr);

  /* Blob round-trip. */
  sqlite3_stmt *bstmt = NULL;
  sqlite3_prepare_v2(db, "SELECT ?1", -1, &bstmt, NULL);
  unsigned char raw[] = {0x00, 0x01, 0xff, 0x7f};
  sqlite3_bind_blob(bstmt, 1, raw, sizeof raw, SQLITE_TRANSIENT);
  CHECK("blob step -> ROW", sqlite3_step(bstmt) == SQLITE_ROW);
  CHECK("blob type", sqlite3_column_type(bstmt, 0) == SQLITE_BLOB);
  CHECK("blob length 4", sqlite3_column_bytes(bstmt, 0) == 4);
  const unsigned char *got = (const unsigned char *)sqlite3_column_blob(bstmt, 0);
  CHECK("blob bytes match", got && memcmp(got, raw, 4) == 0);
  sqlite3_finalize(bstmt);

  /* sqlite3_bind_zeroblob: a 5-byte zero blob binds and reads back correctly. */
  sqlite3_stmt *zbs = NULL;
  sqlite3_prepare_v2(db, "SELECT length(?1), hex(?1)", -1, &zbs, NULL);
  CHECK("bind_zeroblob ok", sqlite3_bind_zeroblob(zbs, 1, 5) == SQLITE_OK);
  CHECK("zeroblob step -> ROW", sqlite3_step(zbs) == SQLITE_ROW);
  CHECK("zeroblob length 5", sqlite3_column_int(zbs, 0) == 5);
  CHECK("zeroblob hex 0000000000",
        strcmp((const char *)sqlite3_column_text(zbs, 1), "0000000000") == 0);
  sqlite3_finalize(zbs);

  /* INSERT ... RETURNING drives the row path (step -> ROW), not just DONE. */
  sqlite3_stmt *ret = NULL;
  rc = sqlite3_prepare_v2(db,
      "INSERT INTO t(name, score) VALUES('dave', 9.0) RETURNING id, name", -1, &ret, NULL);
  CHECK("prepare insert-returning", rc == SQLITE_OK);
  CHECK("returning step -> ROW", sqlite3_step(ret) == SQLITE_ROW);
  CHECK("returning col count 2", sqlite3_column_count(ret) == 2);
  CHECK("returning id == 4", sqlite3_column_int64(ret, 0) == 4);
  CHECK("returning name dave", strcmp((const char *)sqlite3_column_text(ret, 1), "dave") == 0);
  CHECK("returning then DONE", sqlite3_step(ret) == SQLITE_DONE);
  CHECK("returning changed 1 row", sqlite3_changes(db) == 1);
  sqlite3_finalize(ret);

  /* The word "returning" inside a string literal must not trigger the row path
     (structural detection, not a text scan). */
  rc = sqlite3_exec(db, "INSERT INTO t(name) VALUES('returning home')", NULL, NULL, NULL);
  CHECK("'returning' in a string is a plain insert", rc == SQLITE_OK && sqlite3_changes(db) == 1);

  /* Named parameters: count, name<->index, and value binding by looked-up index. */
  sqlite3_stmt *np = NULL;
  sqlite3_prepare_v2(db, "SELECT :who, ?2, @n", -1, &np, NULL);
  CHECK("param count 3", sqlite3_bind_parameter_count(np) == 3);
  CHECK("param 1 name :who", strcmp(sqlite3_bind_parameter_name(np, 1), ":who") == 0);
  /* A numbered parameter is named after its token, as in SQLite. */
  CHECK("param 2 name ?2", strcmp(sqlite3_bind_parameter_name(np, 2), "?2") == 0);
  CHECK("index of ?2 is 2", sqlite3_bind_parameter_index(np, "?2") == 2);
  CHECK("param 3 name @n", strcmp(sqlite3_bind_parameter_name(np, 3), "@n") == 0);
  CHECK("index of :who is 1", sqlite3_bind_parameter_index(np, ":who") == 1);
  CHECK("index of @n is 3", sqlite3_bind_parameter_index(np, "@n") == 3);
  CHECK("index of missing is 0", sqlite3_bind_parameter_index(np, ":nope") == 0);
  sqlite3_bind_text(np, sqlite3_bind_parameter_index(np, ":who"), "eve", -1, SQLITE_TRANSIENT);
  sqlite3_bind_int64(np, 2, 77);
  sqlite3_bind_int64(np, sqlite3_bind_parameter_index(np, "@n"), 88);
  CHECK("named step -> ROW", sqlite3_step(np) == SQLITE_ROW);
  CHECK("data_count 3", sqlite3_data_count(np) == 3);
  CHECK("named who=eve", strcmp((const char *)sqlite3_column_text(np, 0), "eve") == 0);
  CHECK("named ?2=77", sqlite3_column_int64(np, 1) == 77);
  CHECK("named @n=88", sqlite3_column_int64(np, 2) == 88);
  CHECK("out-of-range bind -> RANGE", sqlite3_bind_int64(np, 4, 0) == SQLITE_RANGE);
  sqlite3_finalize(np);

  /* An anonymous `?` has no name; `?NNN` sets the count. */
  sqlite3_prepare_v2(db, "SELECT ?, ?3, :x, ?", -1, &np, NULL);
  CHECK("param count 5", sqlite3_bind_parameter_count(np) == 5);
  CHECK("param 1 anonymous", sqlite3_bind_parameter_name(np, 1) == NULL);
  CHECK("param 2 unused", sqlite3_bind_parameter_name(np, 2) == NULL);
  CHECK("param 3 name ?3", strcmp(sqlite3_bind_parameter_name(np, 3), "?3") == 0);
  CHECK("index of :x is 4", sqlite3_bind_parameter_index(np, ":x") == 4);
  sqlite3_bind_int64(np, 1, 1);
  sqlite3_bind_int64(np, 3, 3);
  sqlite3_bind_int64(np, 4, 4);
  sqlite3_bind_int64(np, 5, 5);
  CHECK("numbered step -> ROW", sqlite3_step(np) == SQLITE_ROW);
  CHECK("numbered values", sqlite3_column_int64(np, 0) == 1 && sqlite3_column_int64(np, 1) == 3
                               && sqlite3_column_int64(np, 2) == 4 && sqlite3_column_int64(np, 3) == 5);
  sqlite3_finalize(np);

  /* User-defined scalar functions callable from SQL. */
  static long long k = 10;
  rc = sqlite3_create_function(db, "times_k", 1, SQLITE_UTF8, &k, times_k, NULL, NULL);
  CHECK("create_function times_k", rc == SQLITE_OK);
  rc = sqlite3_create_function(db, "concat2", 2, SQLITE_UTF8, NULL, concat2, NULL, NULL);
  CHECK("create_function concat2", rc == SQLITE_OK);
  rc = sqlite3_create_function(db, "zb", 1, SQLITE_UTF8, NULL, zb, NULL, NULL);
  CHECK("create_function zb", rc == SQLITE_OK);

  sqlite3_stmt *ufn = NULL;
  sqlite3_prepare_v2(db, "SELECT times_k(5), concat2('foo','bar'), length(zb(3)), typeof(zb(3))",
                     -1, &ufn, NULL);
  CHECK("udf step -> ROW", sqlite3_step(ufn) == SQLITE_ROW);
  CHECK("times_k(5) == 50", sqlite3_column_int64(ufn, 0) == 50);
  CHECK("concat2 == foobar", strcmp((const char *)sqlite3_column_text(ufn, 1), "foobar") == 0);
  CHECK("result_zeroblob length 3", sqlite3_column_int(ufn, 2) == 3);
  CHECK("result_zeroblob is blob", strcmp((const char *)sqlite3_column_text(ufn, 3), "blob") == 0);
  sqlite3_finalize(ufn);

  /* A UDF used inside a WHERE clause over table rows. */
  sqlite3_stmt *ufw = NULL;
  sqlite3_prepare_v2(db, "SELECT count(*) FROM t WHERE times_k(id) <= 20", -1, &ufw, NULL);
  CHECK("udf-in-where step", sqlite3_step(ufw) == SQLITE_ROW);
  CHECK("times_k(id)<=20 matches id 1,2", sqlite3_column_int64(ufw, 0) == 2);
  sqlite3_finalize(ufw);

  /* User-defined aggregate over table rows: sum of id*id. `t` holds ids 1..5
     (alice/bob/carol, dave via RETURNING, 'returning home'), so 1+4+9+16+25=55.
     Cross-check against the builtin so the test is robust to earlier inserts. */
  rc = sqlite3_create_function(db, "sum_sq", 1, SQLITE_UTF8, NULL, NULL,
                               sumsq_step, sumsq_final);
  CHECK("create aggregate sum_sq", rc == SQLITE_OK);
  sqlite3_stmt *ag = NULL;
  sqlite3_prepare_v2(db, "SELECT sum_sq(id), sum(id*id) FROM t", -1, &ag, NULL);
  CHECK("aggregate step", sqlite3_step(ag) == SQLITE_ROW);
  CHECK("sum_sq matches builtin sum(id*id)",
        sqlite3_column_int64(ag, 0) == sqlite3_column_int64(ag, 1));
  sqlite3_finalize(ag);

  /* A GROUP BY exercises fresh per-group accumulator state. */
  sqlite3_exec(db, "CREATE TABLE g(k INT, v INT)", NULL, NULL, NULL);
  sqlite3_exec(db, "INSERT INTO g VALUES(1,2),(1,3),(2,5)", NULL, NULL, NULL);
  sqlite3_stmt *ag2 = NULL;
  sqlite3_prepare_v2(db, "SELECT k, sum_sq(v) FROM g GROUP BY k ORDER BY k", -1, &ag2, NULL);
  CHECK("group row 1", sqlite3_step(ag2) == SQLITE_ROW && sqlite3_column_int64(ag2, 1) == 13); /* 4+9 */
  CHECK("group row 2", sqlite3_step(ag2) == SQLITE_ROW && sqlite3_column_int64(ag2, 1) == 25); /* 25 */
  sqlite3_finalize(ag2);

  /* An invalid callback combination (step without final) -> SQLITE_ERROR. */
  CHECK("step-without-final -> ERROR",
        sqlite3_create_function(db, "bad", 1, SQLITE_UTF8, NULL, NULL,
                                lone_step, NULL) == SQLITE_ERROR);

  /* Connection/statement introspection + prepare_v3. */
  CHECK("errstr(SQLITE_RANGE)", strcmp(sqlite3_errstr(SQLITE_RANGE), "column index out of range") == 0);
  CHECK("busy_timeout no-op OK", sqlite3_busy_timeout(db, 1000) == SQLITE_OK);
  CHECK("autocommit on by default", sqlite3_get_autocommit(db) == 1);
  sqlite3_exec(db, "BEGIN", NULL, NULL, NULL);
  CHECK("autocommit off in transaction", sqlite3_get_autocommit(db) == 0);
  sqlite3_exec(db, "COMMIT", NULL, NULL, NULL);
  CHECK("autocommit on after commit", sqlite3_get_autocommit(db) == 1);
  CHECK("total_changes accumulates", sqlite3_total_changes(db) > 0);

  sqlite3_stmt *v3 = NULL;
  int prc = sqlite3_prepare_v3(db, "SELECT 42", -1, 0, &v3, NULL);
  CHECK("prepare_v3 ok", prc == SQLITE_OK);
  CHECK("sql() echoes text", strcmp(sqlite3_sql(v3), "SELECT 42") == 0);
  CHECK("db_handle round-trips", sqlite3_db_handle(v3) == db);
  CHECK("v3 step", sqlite3_step(v3) == SQLITE_ROW && sqlite3_column_int64(v3, 0) == 42);
  sqlite3_finalize(v3);

  /* Custom collating sequences via sqlite3_create_collation. */
  rc = sqlite3_create_collation(db, "REV", SQLITE_UTF8, NULL, rev_collation);
  CHECK("create_collation REV", rc == SQLITE_OK);
  rc = sqlite3_create_collation(db, "MYNOCASE", SQLITE_UTF8, NULL, nocase_collation);
  CHECK("create_collation MYNOCASE", rc == SQLITE_OK);

  sqlite3_exec(db, "CREATE TABLE c(s TEXT)", NULL, NULL, NULL);
  sqlite3_exec(db, "INSERT INTO c VALUES('apple'),('Cherry'),('banana')", NULL, NULL, NULL);

  /* ORDER BY ... COLLATE REV: reverse-binary order -> banana, apple, Cherry
     (lowercase 'a'/'b' > uppercase 'C' in BINARY, reversed). */
  sqlite3_stmt *cr = NULL;
  sqlite3_prepare_v2(db, "SELECT s FROM c ORDER BY s COLLATE REV", -1, &cr, NULL);
  sqlite3_step(cr);
  CHECK("REV row0 banana", strcmp((const char *)sqlite3_column_text(cr, 0), "banana") == 0);
  sqlite3_step(cr);
  CHECK("REV row1 apple", strcmp((const char *)sqlite3_column_text(cr, 0), "apple") == 0);
  sqlite3_step(cr);
  CHECK("REV row2 Cherry", strcmp((const char *)sqlite3_column_text(cr, 0), "Cherry") == 0);
  sqlite3_finalize(cr);

  /* A custom collation defined to equal NOCASE must order like built-in NOCASE:
     apple, banana, Cherry. */
  const char *want[] = {"apple", "banana", "Cherry"};
  sqlite3_stmt *cn = NULL, *bn = NULL;
  sqlite3_prepare_v2(db, "SELECT s FROM c ORDER BY s COLLATE MYNOCASE", -1, &cn, NULL);
  sqlite3_prepare_v2(db, "SELECT s FROM c ORDER BY s COLLATE NOCASE", -1, &bn, NULL);
  int match = 1;
  for (int i = 0; i < 3; i++) {
    sqlite3_step(cn); sqlite3_step(bn);
    const char *a = (const char *)sqlite3_column_text(cn, 0);
    const char *b = (const char *)sqlite3_column_text(bn, 0);
    if (strcmp(a, want[i]) != 0 || strcmp(a, b) != 0) match = 0;
  }
  CHECK("MYNOCASE matches built-in NOCASE ordering", match);
  sqlite3_finalize(cn); sqlite3_finalize(bn);

  /* A custom collation works in a UNIQUE index (case-insensitive dedup). */
  rc = sqlite3_exec(db, "CREATE TABLE ci(k TEXT COLLATE MYNOCASE)", NULL, NULL, NULL);
  CHECK("create table with custom collation column", rc == SQLITE_OK);
  sqlite3_exec(db, "CREATE UNIQUE INDEX ci_k ON ci(k)", NULL, NULL, NULL);
  sqlite3_exec(db, "INSERT INTO ci VALUES('Hello')", NULL, NULL, NULL);
  rc = sqlite3_exec(db, "INSERT INTO ci VALUES('HELLO')", NULL, NULL, NULL);
  CHECK("custom-collation UNIQUE rejects case-variant dup", rc != SQLITE_OK);

  /* An unknown collation name still errors. */
  rc = sqlite3_exec(db, "SELECT 1 FROM c ORDER BY s COLLATE nope", NULL, NULL, NULL);
  CHECK("unknown collation still errors", rc == SQLITE_ERROR);
  CHECK("unknown collation message",
        strcmp(sqlite3_errmsg(db), "no such collation sequence: nope") == 0);

  /* Collations are per connection: a second connection does not see REV. */
  {
    sqlite3 *db2 = NULL;
    sqlite3_open(":memory:", &db2);
    rc = sqlite3_exec(db2, "SELECT 'a' < 'b' COLLATE REV", NULL, NULL, NULL);
    CHECK("collation is per connection", rc == SQLITE_ERROR);
    /* The same name may mean something else there. */
    sqlite3_create_collation(db2, "REV", SQLITE_UTF8, NULL, nocase_collation);
    sqlite3_stmt *q = NULL;
    sqlite3_prepare_v2(db2, "SELECT 'a' = 'A' COLLATE REV", -1, &q, NULL);
    CHECK("same name, other comparator",
          sqlite3_step(q) == SQLITE_ROW && sqlite3_column_int(q, 0) == 1);
    sqlite3_finalize(q);
    sqlite3_close(db2);
  }

  /* Bad encodings are misuse; a NULL xCompare removes the registration and
     the v2 destructor runs when it goes. */
  {
    static int destroyed = 0;
    CHECK("create_collation SQLITE_ANY is misuse",
          sqlite3_create_collation(db, "X", SQLITE_ANY, NULL, rev_collation) == SQLITE_MISUSE);
    rc = sqlite3_create_collation_v2(db, "TMPREV", SQLITE_UTF8, &destroyed,
                                     rev_collation, count_destroy);
    CHECK("create_collation_v2", rc == SQLITE_OK);
    rc = sqlite3_exec(db, "SELECT 1 FROM c ORDER BY s COLLATE TMPREV", NULL, NULL, NULL);
    CHECK("v2 collation usable", rc == SQLITE_OK);
    rc = sqlite3_create_collation(db, "TMPREV", SQLITE_UTF8, NULL, NULL);
    CHECK("NULL xCompare removes", rc == SQLITE_OK);
    CHECK("v2 destructor ran on removal", destroyed == 1);
    rc = sqlite3_exec(db, "SELECT 1 FROM c ORDER BY s COLLATE TMPREV", NULL, NULL, NULL);
    CHECK("removed collation errors", rc == SQLITE_ERROR);
  }

  /* A UTF-16 comparator is called with UTF-16 text. */
  {
    rc = sqlite3_create_collation(db, "M16", SQLITE_UTF16, NULL, memcmp16_collation);
    CHECK("create_collation SQLITE_UTF16", rc == SQLITE_OK);
    sqlite3_stmt *q = NULL;
    /* UTF-16LE memcmp: 'a' = 61 00 sorts after U+0100 = 00 01. */
    sqlite3_prepare_v2(db, "SELECT 'a' > char(256) COLLATE M16", -1, &q, NULL);
    CHECK("UTF-16 comparator order",
          sqlite3_step(q) == SQLITE_ROW && sqlite3_column_int(q, 0) == 1);
    sqlite3_finalize(q);
    CHECK("UTF-16 comparator saw UTF-16", utf16_calls > 0 && !utf16_odd);
  }

  /* sqlite3_collation_needed: asked only for unknown names, and may register. */
  {
    sqlite3_collation_needed(db, NULL, coll_needed);
    rc = sqlite3_exec(db, "SELECT 1 FROM c ORDER BY s COLLATE NOCASE", NULL, NULL, NULL);
    CHECK("collation_needed not called for built-ins", rc == SQLITE_OK && needed_calls == 0);
    sqlite3_stmt *q = NULL;
    rc = sqlite3_prepare_v2(db, "SELECT s FROM c ORDER BY s COLLATE lazyrev", -1, &q, NULL);
    CHECK("lazy collation orders",
          rc == SQLITE_OK && sqlite3_step(q) == SQLITE_ROW
          && strcmp((const char *)sqlite3_column_text(q, 0), "banana") == 0);
    CHECK("collation_needed registers on demand", needed_calls == 1
          && strcmp(needed_name, "lazyrev") == 0);
    sqlite3_finalize(q);
    rc = sqlite3_exec(db, "SELECT 1 FROM c ORDER BY s COLLATE stillmissing", NULL, NULL, NULL);
    CHECK("collation_needed miss still errors", rc == SQLITE_ERROR && needed_calls == 2);

    sqlite3_collation_needed16(db, NULL, coll_needed16);
    q = NULL;
    rc = sqlite3_prepare_v2(db, "SELECT s FROM c ORDER BY s COLLATE lazy16", -1, &q, NULL);
    CHECK("lazy16 collation orders",
          rc == SQLITE_OK && sqlite3_step(q) == SQLITE_ROW
          && strcmp((const char *)sqlite3_column_text(q, 0), "banana") == 0);
    CHECK("collation_needed16 + create_collation16", needed16_calls == 1
          && needed_calls == 2);
    sqlite3_finalize(q);
    sqlite3_collation_needed(db, NULL, NULL);
  }

  /* A user-defined aggregate registered as a window function: running sum of
     squares over an ORDER BY frame. Reuses sumsq_step/sumsq_final. */
  rc = sqlite3_create_window_function(db, "wsumsq", 1, SQLITE_UTF8, NULL,
                                      sumsq_step, sumsq_final, NULL, NULL, NULL);
  CHECK("create_window_function wsumsq", rc == SQLITE_OK);
  sqlite3_exec(db, "CREATE TABLE w(i INTEGER)", NULL, NULL, NULL);
  sqlite3_exec(db, "INSERT INTO w VALUES(1),(2),(3)", NULL, NULL, NULL);
  sqlite3_stmt *ws = NULL;
  sqlite3_prepare_v2(db, "SELECT wsumsq(i) OVER (ORDER BY i) FROM w ORDER BY i", -1, &ws, NULL);
  long long wexp[] = {1, 5, 14}; /* 1, 1+4, 1+4+9 */
  int wok = 1;
  for (int i = 0; i < 3; i++) {
    if (sqlite3_step(ws) != SQLITE_ROW || sqlite3_column_int64(ws, 0) != wexp[i]) wok = 0;
  }
  CHECK("window UDF running sum-of-squares 1,5,14", wok);
  sqlite3_finalize(ws);

  /* UTF-16 path: prepare16 + bind_text16 + column_text16 round-trip. Build
     UTF-16 (native-endian, ASCII so 1 unit/char) buffers by hand. */
  {
    /* "SELECT ?1" */
    const char *q = "SELECT ?1";
    unsigned short q16[16];
    int qi = 0;
    for (const char *p = q; *p; p++) q16[qi++] = (unsigned char)*p;
    q16[qi] = 0;
    /* bind value "wide" */
    const char *val = "wide";
    unsigned short v16[8];
    int vi = 0;
    for (const char *p = val; *p; p++) v16[vi++] = (unsigned char)*p;
    v16[vi] = 0;

    sqlite3_stmt *u16 = NULL;
    rc = sqlite3_prepare16_v2(db, q16, -1, &u16, NULL);
    CHECK("prepare16_v2 ok", rc == SQLITE_OK && u16 != NULL);
    sqlite3_bind_text16(u16, 1, v16, -1, SQLITE_TRANSIENT);
    CHECK("utf16 step -> ROW", sqlite3_step(u16) == SQLITE_ROW);
    CHECK("column_bytes16 == 8", sqlite3_column_bytes16(u16, 0) == 8); /* 4 chars * 2 */
    const unsigned short *out = (const unsigned short *)sqlite3_column_text16(u16, 0);
    int u16ok = out && out[0] == 'w' && out[1] == 'i' && out[2] == 'd' && out[3] == 'e' && out[4] == 0;
    CHECK("column_text16 round-trips 'wide'", u16ok);
    /* And the UTF-8 view agrees. */
    CHECK("utf8 view agrees", strcmp((const char *)sqlite3_column_text(u16, 0), "wide") == 0);
    sqlite3_finalize(u16);
  }

  /* Data-change notification via sqlite3_update_hook. */
  sqlite3_update_hook(db, update_cb, NULL);
  sqlite3_exec(db, "CREATE TABLE h(a)", NULL, NULL, NULL);
  sqlite3_exec(db, "INSERT INTO h VALUES (1),(2),(3)", NULL, NULL, NULL);
  sqlite3_exec(db, "UPDATE h SET a=a+1 WHERE a=1", NULL, NULL, NULL);
  sqlite3_exec(db, "DELETE FROM h WHERE a=3", NULL, NULL, NULL);
  CHECK("update hook saw 3 inserts", uh_inserts == 3);
  CHECK("update hook saw 1 update", uh_updates == 1);
  CHECK("update hook saw 1 delete", uh_deletes == 1);
  CHECK("update hook last rowid (delete of rowid 3)", uh_last_rowid == 3);
  /* Removing the hook stops notifications. */
  sqlite3_update_hook(db, NULL, NULL);
  sqlite3_exec(db, "INSERT INTO h VALUES (9)", NULL, NULL, NULL);
  CHECK("removed hook: still 3 inserts", uh_inserts == 3);

  /* Commit / rollback hooks (sqlite3_commit_hook / sqlite3_rollback_hook). */
  sqlite3_commit_hook(db, commit_cb, NULL);
  sqlite3_rollback_hook(db, rollback_cb, NULL);
  ch_commits = 0; rh_rollbacks = 0; ch_veto = 0;
  sqlite3_exec(db, "CREATE TABLE ct(x)", NULL, NULL, NULL);   /* autocommit write */
  sqlite3_exec(db, "INSERT INTO ct VALUES(1)", NULL, NULL, NULL);
  CHECK("commit hook fired on autocommit writes", ch_commits == 2);
  sqlite3_exec(db, "BEGIN", NULL, NULL, NULL);
  sqlite3_exec(db, "INSERT INTO ct VALUES(2)", NULL, NULL, NULL);
  sqlite3_exec(db, "ROLLBACK", NULL, NULL, NULL);
  CHECK("rollback hook fired on ROLLBACK", rh_rollbacks == 1);
  /* Veto: a non-zero commit hook converts the commit into a rollback. */
  ch_veto = 1;
  sqlite3_exec(db, "INSERT INTO ct VALUES(3)", NULL, NULL, NULL);
  {
    sqlite3_stmt *cs = NULL;
    sqlite3_prepare_v2(db, "SELECT count(*) FROM ct", -1, &cs, NULL);
    sqlite3_step(cs);
    CHECK("commit veto rolled the write back", sqlite3_column_int(cs, 0) == 1);
    sqlite3_finalize(cs);
  }
  CHECK("commit veto fired the rollback hook", rh_rollbacks == 2);
  sqlite3_commit_hook(db, NULL, NULL);
  sqlite3_rollback_hook(db, NULL, NULL);

  /* Online backup: copy a populated source into a fresh destination. */
  {
    sqlite3 *src = NULL, *dst = NULL;
    sqlite3_open(":memory:", &src);
    sqlite3_exec(src, "CREATE TABLE bak(a); INSERT INTO bak VALUES(10),(20),(30)", NULL, NULL, NULL);
    sqlite3_open(":memory:", &dst);
    sqlite3_backup *bk = sqlite3_backup_init(dst, "main", src, "main");
    CHECK("backup_init non-NULL", bk != NULL);
    /* Like SQLite, the counts are only known after the first step. */
    CHECK("backup_pagecount 0 before step", sqlite3_backup_pagecount(bk) == 0);
    int rc = sqlite3_backup_step(bk, -1);
    CHECK("backup_step -> DONE", rc == SQLITE_DONE);
    CHECK("backup_pagecount positive", sqlite3_backup_pagecount(bk) > 0);
    CHECK("backup_remaining 0 when done", sqlite3_backup_remaining(bk) == 0);
    CHECK("backup_finish OK", sqlite3_backup_finish(bk) == SQLITE_OK);
    /* The destination now holds the source's table. */
    sqlite3_stmt *bs = NULL;
    sqlite3_prepare_v2(dst, "SELECT count(*), sum(a) FROM bak", -1, &bs, NULL);
    sqlite3_step(bs);
    CHECK("backup copied 3 rows", sqlite3_column_int(bs, 0) == 3);
    CHECK("backup copied values (sum 60)", sqlite3_column_int(bs, 1) == 60);
    sqlite3_finalize(bs);
    /* Incremental: one page per step, then a same-connection error. */
    sqlite3_exec(src, "CREATE TABLE big(x); INSERT INTO big SELECT randomblob(100) FROM "
                 "(WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<500) "
                 "SELECT i FROM n)",
                 NULL, NULL, NULL);
    bk = sqlite3_backup_init(dst, "main", src, "main");
    int steps = 0;
    while ((rc = sqlite3_backup_step(bk, 1)) == SQLITE_OK) steps++;
    CHECK("incremental backup DONE", rc == SQLITE_DONE);
    CHECK("incremental backup stepped per page", steps + 1 == sqlite3_backup_pagecount(bk));
    CHECK("incremental backup_finish OK", sqlite3_backup_finish(bk) == SQLITE_OK);
    CHECK("incremental backup content", strcmp(scalar_text(dst, "SELECT count(*) FROM big"), "500") == 0);
    CHECK("backup to self refused", sqlite3_backup_init(src, "main", src, "main") == NULL);
    CHECK("backup unknown db refused", sqlite3_backup_init(dst, "nosuch", src, "main") == NULL);
    sqlite3_close(src);
    sqlite3_close(dst);
  }

  /* Authorizer: a read-only sandbox denies writes but allows reads. */
  {
    sqlite3 *az = NULL;
    sqlite3_open(":memory:", &az);
    sqlite3_exec(az, "CREATE TABLE s(a); INSERT INTO s VALUES(1),(2)", NULL, NULL, NULL);
    sqlite3_set_authorizer(az, deny_writes_cb, NULL);
    int rd = sqlite3_exec(az, "SELECT * FROM s", NULL, NULL, NULL);
    CHECK("authorizer allows SELECT", rd == SQLITE_OK);
    int wr = sqlite3_exec(az, "INSERT INTO s VALUES(3)", NULL, NULL, NULL);
    CHECK("authorizer denies INSERT", wr != SQLITE_OK);
    int dr = sqlite3_exec(az, "DROP TABLE s", NULL, NULL, NULL);
    CHECK("authorizer denies DROP", dr != SQLITE_OK);
    /* Clearing the authorizer re-allows writes. */
    sqlite3_set_authorizer(az, NULL, NULL);
    int wr2 = sqlite3_exec(az, "INSERT INTO s VALUES(3)", NULL, NULL, NULL);
    CHECK("cleared authorizer allows INSERT", wr2 == SQLITE_OK);
    sqlite3_stmt *cs = NULL;
    sqlite3_prepare_v2(az, "SELECT count(*) FROM s", -1, &cs, NULL);
    sqlite3_step(cs);
    CHECK("only the allowed insert landed (3 rows)", sqlite3_column_int(cs, 0) == 3);
    sqlite3_finalize(cs);
    /* SQLITE_READ per column, SQLITE_FUNCTION per call, SQLITE_UPDATE per
    ** assigned column (sqlite3.h codes). */
    sqlite3_exec(az, "CREATE TABLE kv(k, b, c); INSERT INTO kv VALUES(1, 2, 3)", NULL, NULL, NULL);
    sqlite3_set_authorizer(az, column_auth_cb, NULL);
    char *err = NULL;
    int kr = sqlite3_exec(az, "SELECT k FROM kv", NULL, NULL, &err);
    CHECK("READ denied -> SQLITE_AUTH", kr == SQLITE_AUTH);
    CHECK("READ denied message", err && strcmp(err, "access to kv.k is prohibited") == 0);
    sqlite3_free(err);
    err = NULL;
    int fr = sqlite3_exec(az, "SELECT random()", NULL, NULL, &err);
    CHECK("FUNCTION denied -> SQLITE_ERROR", fr == SQLITE_ERROR);
    CHECK("FUNCTION denied message",
          err && strcmp(err, "not authorized to use function: random") == 0);
    sqlite3_free(err);
    sqlite3_stmt *bs2 = NULL;
    sqlite3_prepare_v2(az, "SELECT b, c, abs(c) FROM kv", -1, &bs2, NULL);
    CHECK("IGNORE read steps", sqlite3_step(bs2) == SQLITE_ROW);
    CHECK("IGNORE read is NULL", sqlite3_column_type(bs2, 0) == SQLITE_NULL);
    CHECK("other column read", sqlite3_column_int(bs2, 1) == 3);
    sqlite3_finalize(bs2);
    CHECK("SQLITE_READ codes seen", seen_read >= 4);
    CHECK("SQLITE_FUNCTION codes seen", seen_func >= 2);
    int ur = sqlite3_exec(az, "UPDATE kv SET c = 4, b = 5", NULL, NULL, NULL);
    CHECK("UPDATE allowed", ur == SQLITE_OK);
    CHECK("SQLITE_UPDATE per column", seen_update_col == 2);
    sqlite3_set_authorizer(az, NULL, NULL);
    sqlite3_close(az);
  }

  /* Incremental BLOB I/O: open a cell, read it, overwrite a byte, verify. */
  sqlite3_exec(db, "CREATE TABLE blobs(id INTEGER PRIMARY KEY, data BLOB)", NULL, NULL, NULL);
  {
    sqlite3_stmt *bi = NULL;
    sqlite3_prepare_v2(db, "INSERT INTO blobs(id,data) VALUES(1, ?1)", -1, &bi, NULL);
    unsigned char init[] = {0xaa, 0xbb, 0xcc, 0xdd};
    sqlite3_bind_blob(bi, 1, init, 4, SQLITE_TRANSIENT);
    sqlite3_step(bi);
    sqlite3_finalize(bi);
  }
  sqlite3_blob *blob = NULL;
  rc = sqlite3_blob_open(db, "main", "blobs", "data", 1, 1 /* rw */, &blob);
  CHECK("blob_open ok", rc == SQLITE_OK && blob != NULL);
  CHECK("blob_bytes == 4", sqlite3_blob_bytes(blob) == 4);
  unsigned char rb[4] = {0};
  CHECK("blob_read ok", sqlite3_blob_read(blob, rb, 4, 0) == SQLITE_OK);
  CHECK("blob_read bytes", rb[0] == 0xaa && rb[3] == 0xdd);
  /* out-of-range read fails */
  CHECK("blob_read oob -> ERROR", sqlite3_blob_read(blob, rb, 4, 2) == SQLITE_ERROR);
  /* overwrite byte 1 */
  unsigned char nb = 0x55;
  CHECK("blob_write ok", sqlite3_blob_write(blob, &nb, 1, 1) == SQLITE_OK);
  sqlite3_blob_close(blob); /* flushes */

  /* Read back via SQL to confirm the write persisted. */
  {
    sqlite3_stmt *chk = NULL;
    sqlite3_prepare_v2(db, "SELECT data FROM blobs WHERE id=1", -1, &chk, NULL);
    sqlite3_step(chk);
    const unsigned char *got = (const unsigned char *)sqlite3_column_blob(chk, 0);
    CHECK("blob write persisted", sqlite3_column_bytes(chk, 0) == 4 && got[1] == 0x55 && got[0] == 0xaa);
    sqlite3_finalize(chk);
  }

  /* Issue #29: vdbeblob.c semantics — read-only writes, expiry, open errors. */
  {
    sqlite3_blob *ro = NULL;
    CHECK("blob_open ro", sqlite3_blob_open(db, "main", "blobs", "data", 1, 0, &ro) == SQLITE_OK);
    unsigned char x = 1;
    CHECK("blob_write ro -> READONLY", sqlite3_blob_write(ro, &x, 1, 0) == SQLITE_READONLY);
    sqlite3_exec(db, "UPDATE blobs SET data = data WHERE id = 1", NULL, NULL, NULL);
    CHECK("blob_read after row update -> ABORT", sqlite3_blob_read(ro, rb, 1, 0) == SQLITE_ABORT);
    CHECK("blob_bytes 0 when aborted", sqlite3_blob_bytes(ro) == 0);
    CHECK("blob_reopen revives", sqlite3_blob_reopen(ro, 1) == SQLITE_OK && sqlite3_blob_bytes(ro) == 4);
    CHECK("blob_reopen missing row", sqlite3_blob_reopen(ro, 99) == SQLITE_ERROR &&
          strcmp(sqlite3_errmsg(db), "no such rowid: 99") == 0);
    sqlite3_blob_close(ro);
    sqlite3_blob *bad = NULL;
    CHECK("blob_open null value", sqlite3_blob_open(db, "main", "blobs", "id", 1, 0, &bad) == SQLITE_ERROR);
    CHECK("blob_open missing column msg", sqlite3_blob_open(db, "main", "blobs", "nope", 1, 0, &bad) == SQLITE_ERROR &&
          strcmp(sqlite3_errmsg(db), "no such column: \"nope\"") == 0);
  }

  /* sqlite3_complete: statement-completeness for REPL-style consumers. */
  CHECK("complete: 'SELECT 1;'", sqlite3_complete("SELECT 1;") == 1);
  CHECK("complete: trailing ws/comment", sqlite3_complete("SELECT 1;  -- done\n") == 1);
  CHECK("incomplete: no semicolon", sqlite3_complete("SELECT 1") == 0);
  CHECK("incomplete: semicolon in string only", sqlite3_complete("SELECT ';'") == 0);
  CHECK("complete: two statements", sqlite3_complete("SELECT 1; SELECT 2;") == 1);

  /* sqlite3_stmt_readonly. */
  {
    sqlite3_stmt *ro = NULL, *rw = NULL;
    sqlite3_prepare_v2(db, "SELECT 1", -1, &ro, NULL);
    sqlite3_prepare_v2(db, "INSERT INTO t(name) VALUES('x')", -1, &rw, NULL);
    CHECK("SELECT is readonly", sqlite3_stmt_readonly(ro) != 0);
    CHECK("INSERT is not readonly", sqlite3_stmt_readonly(rw) == 0);
    sqlite3_finalize(ro);
    sqlite3_finalize(rw);
  }

  CHECK("version string", strcmp(sqlite3_libversion(), "3.55.0") == 0);
  CHECK("version number", sqlite3_libversion_number() == 3055000);
  CHECK("version macro", strcmp(SQLITE_VERSION, sqlite3_libversion()) == 0);
  CHECK("source id macro", strcmp(SQLITE_SOURCE_ID, sqlite3_sourceid()) == 0);

  /* Library info / lifecycle. */
  CHECK("sourceid prefix", strncmp(sqlite3_sourceid(), "2026-12-07 14:18:39", 19) == 0);
  CHECK("threadsafe nonzero", sqlite3_threadsafe() != 0);
  CHECK("initialize OK", sqlite3_initialize() == SQLITE_OK);
  CHECK("shutdown OK", sqlite3_shutdown() == SQLITE_OK);

  /* Case-insensitive string helpers. */
  CHECK("stricmp equal", sqlite3_stricmp("Hello", "hELLo") == 0);
  CHECK("stricmp less", sqlite3_stricmp("abc", "abd") < 0);
  CHECK("stricmp greater", sqlite3_stricmp("abd", "abc") > 0);
  CHECK("stricmp prefix", sqlite3_stricmp("abc", "abcd") < 0);
  CHECK("strnicmp equal-n", sqlite3_strnicmp("ABCxyz", "abcQQQ", 3) == 0);
  CHECK("strnicmp diff-n", sqlite3_strnicmp("ABCxyz", "abd", 3) != 0);
  CHECK("strlike match", sqlite3_strlike("h_llo", "HELLO", 0) == 0);
  CHECK("strlike percent", sqlite3_strlike("h%o", "hello", 0) == 0);
  CHECK("strlike no-match", sqlite3_strlike("h_llo", "hxxlo", 0) != 0);
  CHECK("strlike escape", sqlite3_strlike("50\\%", "50%", '\\') == 0);
  CHECK("strglob match", sqlite3_strglob("h[aeiou]llo", "hello") == 0);
  CHECK("strglob star", sqlite3_strglob("h*o", "hello") == 0);
  CHECK("strglob no-match", sqlite3_strglob("h[aeiou]llo", "hyllo") != 0);

  /* set_last_insert_rowid / changes64. */
  sqlite3_set_last_insert_rowid(db, 4242);
  CHECK("set_last_insert_rowid", sqlite3_last_insert_rowid(db) == 4242);
  CHECK("total_changes64 nonneg", sqlite3_total_changes64(db) >= 0);

  /* 64-bit bind + value_numeric_type. */
  {
    sqlite3_stmt *s = NULL;
    sqlite3_prepare_v2(db, "SELECT length(?1), typeof(?1)", -1, &s, NULL);
    sqlite3_bind_text64(s, 1, "hello", 5, SQLITE_TRANSIENT, SQLITE_UTF8);
    CHECK("bind_text64 step", sqlite3_step(s) == SQLITE_ROW);
    CHECK("bind_text64 length", sqlite3_column_int(s, 0) == 5);
    sqlite3_finalize(s);

    sqlite3_prepare_v2(db, "SELECT length(?1)", -1, &s, NULL);
    sqlite3_bind_zeroblob64(s, 1, 7);
    CHECK("bind_zeroblob64 step", sqlite3_step(s) == SQLITE_ROW);
    CHECK("bind_zeroblob64 length", sqlite3_column_int(s, 0) == 7);
    sqlite3_finalize(s);
  }

  /* sqlite3_get_table / sqlite3_free_table. */
  {
    sqlite3_exec(db,
      "CREATE TABLE gt(a,b); INSERT INTO gt VALUES(1,'x'),(2,NULL);", 0, 0, 0);
    char **az = NULL; int nr = -1, nc = -1; char *gerr = NULL;
    int grc = sqlite3_get_table(db, "SELECT a,b FROM gt ORDER BY a",
                                &az, &nr, &nc, &gerr);
    CHECK("get_table rc", grc == SQLITE_OK);
    CHECK("get_table nRow", nr == 2);
    CHECK("get_table nColumn", nc == 2);
    /* Layout: [a, b, "1", "x", "2", NULL]. */
    CHECK("get_table colname0", az && strcmp(az[0], "a") == 0);
    CHECK("get_table colname1", az && strcmp(az[1], "b") == 0);
    CHECK("get_table cell00", az && strcmp(az[2], "1") == 0);
    CHECK("get_table cell01", az && strcmp(az[3], "x") == 0);
    CHECK("get_table cell10", az && strcmp(az[4], "2") == 0);
    CHECK("get_table NULL cell", az && az[5] == NULL);
    sqlite3_free_table(az);

    /* Zero-rows quirk: nRow=0 AND nColumn=0, non-NULL result, rc OK. */
    az = NULL; nr = -1; nc = -1;
    grc = sqlite3_get_table(db, "SELECT a,b FROM gt WHERE a > 100",
                            &az, &nr, &nc, &gerr);
    CHECK("get_table empty rc", grc == SQLITE_OK);
    CHECK("get_table empty nRow", nr == 0);
    CHECK("get_table empty nColumn", nc == 0);
    CHECK("get_table empty non-null", az != NULL);
    sqlite3_free_table(az);

    /* Incompatible queries → SQLITE_ERROR, classic message, *paz=0. */
    az = NULL; nr = -1; nc = -1; gerr = NULL;
    grc = sqlite3_get_table(db, "SELECT a FROM gt; SELECT a,b FROM gt;",
                            &az, &nr, &nc, &gerr);
    CHECK("get_table incompat rc", grc == SQLITE_ERROR);
    CHECK("get_table incompat null", az == NULL);
    CHECK("get_table incompat msg",
          gerr && strcmp(gerr,
            "sqlite3_get_table() called with two or more incompatible queries") == 0);
    sqlite3_free(gerr);
  }

  /* SQL keyword introspection. */
  CHECK("keyword_count positive", sqlite3_keyword_count() > 0);
  CHECK("keyword_check SELECT", sqlite3_keyword_check("SELECT", 6) == 1);
  CHECK("keyword_check lower", sqlite3_keyword_check("select", 6) == 1);
  CHECK("keyword_check non-kw", sqlite3_keyword_check("notakw", 6) == 0);
  CHECK("keyword_check partial", sqlite3_keyword_check("SEL", 3) == 0);
  {
    const char *kn = NULL; int kl = 0;
    CHECK("keyword_name[0] ok", sqlite3_keyword_name(0, &kn, &kl) == SQLITE_OK);
    CHECK("keyword_name[0] REINDEX", kn && kl == 7 && strncmp(kn, "REINDEX", 7) == 0);
    /* Every reported name must round-trip through keyword_check. */
    int all_kw = 1, n = sqlite3_keyword_count();
    for (int i = 0; i < n; i++) {
      const char *z = NULL; int l = 0;
      if (sqlite3_keyword_name(i, &z, &l) != SQLITE_OK || !sqlite3_keyword_check(z, l))
        all_kw = 0;
    }
    CHECK("keyword_name all round-trip", all_kw);
    CHECK("keyword_name out-of-range", sqlite3_keyword_name(n, &kn, &kl) == SQLITE_ERROR);
    CHECK("keyword_name negative", sqlite3_keyword_name(-1, &kn, &kl) == SQLITE_ERROR);
  }

  /* prepare (v1) + prepare16 / prepare16_v3 + complete16. */
  {
    sqlite3_stmt *s = NULL;
    CHECK("prepare v1", sqlite3_prepare(db, "SELECT 7", -1, &s, NULL) == SQLITE_OK);
    CHECK("prepare v1 step", sqlite3_step(s) == SQLITE_ROW);
    CHECK("prepare v1 value", sqlite3_column_int(s, 0) == 7);
    sqlite3_finalize(s);

    /* UTF-16 (native order) "SELECT 9". */
    unsigned short u16[] = {'S','E','L','E','C','T',' ','9', 0};
    s = NULL;
    CHECK("prepare16", sqlite3_prepare16(db, u16, -1, &s, NULL) == SQLITE_OK);
    CHECK("prepare16 step", sqlite3_step(s) == SQLITE_ROW);
    CHECK("prepare16 value", sqlite3_column_int(s, 0) == 9);
    sqlite3_finalize(s);

    s = NULL;
    CHECK("prepare16_v3", sqlite3_prepare16_v3(db, u16, -1, 0, &s, NULL) == SQLITE_OK);
    CHECK("prepare16_v3 step", sqlite3_step(s) == SQLITE_ROW);
    sqlite3_finalize(s);

    /* complete16 on "SELECT 1;" (complete) and "SELECT 1" (incomplete). */
    unsigned short c1[] = {'S','E','L','E','C','T',' ','1',';', 0};
    unsigned short c2[] = {'S','E','L','E','C','T',' ','1', 0};
    CHECK("complete16 true", sqlite3_complete16(c1) == 1);
    CHECK("complete16 false", sqlite3_complete16(c2) == 0);
  }

  /* sqlite3_expanded_sql: bound parameters substituted as SQL literals; an
     unbound parameter becomes NULL. Cross-checks byte-for-byte vs the oracle. */
  {
    sqlite3_stmt *ex = NULL;
    sqlite3_prepare_v2(db, "SELECT ?1, ?2, ?3, ?4, ?5", -1, &ex, NULL);
    sqlite3_bind_int64(ex, 1, 42);
    sqlite3_bind_double(ex, 2, 2.5);
    sqlite3_bind_text(ex, 3, "O'Reilly", -1, SQLITE_TRANSIENT);
    unsigned char eb[] = {0x01, 0xff};
    sqlite3_bind_blob(ex, 4, eb, 2, SQLITE_TRANSIENT);
    /* ?5 left unbound -> NULL */
    char *xs = sqlite3_expanded_sql(ex);
    CHECK("expanded_sql substitutes literals",
          xs && strcmp(xs, "SELECT 42, 2.5, 'O''Reilly', x'01ff', NULL") == 0);
    sqlite3_free(xs);
    sqlite3_finalize(ex);
  }

  /* Named-parameter expansion (each occurrence substituted). */
  {
    sqlite3_stmt *ex = NULL;
    sqlite3_prepare_v2(db, "SELECT :a, :a, @b", -1, &ex, NULL);
    sqlite3_bind_int64(ex, sqlite3_bind_parameter_index(ex, ":a"), 7);
    sqlite3_bind_text(ex, sqlite3_bind_parameter_index(ex, "@b"), "hi", -1, SQLITE_TRANSIENT);
    char *xs = sqlite3_expanded_sql(ex);
    CHECK("expanded_sql named params", xs && strcmp(xs, "SELECT 7, 7, 'hi'") == 0);
    sqlite3_free(xs);
    sqlite3_finalize(ex);
  }

  /* sqlite3_stmt_isexplain: 0 / 1 / 2. */
  {
    sqlite3_stmt *s0 = NULL, *s1 = NULL, *s2 = NULL;
    sqlite3_prepare_v2(db, "SELECT 1", -1, &s0, NULL);
    sqlite3_prepare_v2(db, "EXPLAIN SELECT 1", -1, &s1, NULL);
    sqlite3_prepare_v2(db, "EXPLAIN QUERY PLAN SELECT 1", -1, &s2, NULL);
    CHECK("isexplain plain 0", sqlite3_stmt_isexplain(s0) == 0);
    CHECK("isexplain EXPLAIN 1", sqlite3_stmt_isexplain(s1) == 1);
    CHECK("isexplain EXPLAIN QUERY PLAN 2", sqlite3_stmt_isexplain(s2) == 2);
    sqlite3_finalize(s0);
    sqlite3_finalize(s1);
    sqlite3_finalize(s2);
  }

  /* sqlite3_column_value + sqlite3_value_dup/free + sqlite3_bind_value. */
  {
    sqlite3_stmt *cv = NULL;
    sqlite3_prepare_v2(db, "SELECT 42, 'hi'", -1, &cv, NULL);
    CHECK("column_value step", sqlite3_step(cv) == SQLITE_ROW);
    sqlite3_value *v0 = sqlite3_column_value(cv, 0);
    sqlite3_value *v1 = sqlite3_column_value(cv, 1);
    CHECK("column_value int", v0 && sqlite3_value_int64(v0) == 42);
    CHECK("column_value text", v1 && strcmp((const char *)sqlite3_value_text(v1), "hi") == 0);
    CHECK("column_value type", sqlite3_value_type(v0) == SQLITE_INTEGER);
    /* Dup survives the source statement being finalized. */
    sqlite3_value *dup = sqlite3_value_dup(v0);
    CHECK("value_dup non-null", dup != NULL);
    /* Bind the live column value into a second statement. */
    sqlite3_stmt *bv = NULL;
    sqlite3_prepare_v2(db, "SELECT ?1 + 1", -1, &bv, NULL);
    CHECK("bind_value ok", sqlite3_bind_value(bv, 1, v0) == SQLITE_OK);
    CHECK("bind_value step", sqlite3_step(bv) == SQLITE_ROW);
    CHECK("bind_value result", sqlite3_column_int64(bv, 0) == 43);
    sqlite3_finalize(bv);
    sqlite3_finalize(cv);
    CHECK("value_dup usable after source finalize", sqlite3_value_int64(dup) == 42);
    CHECK("value_dup NULL arg", sqlite3_value_dup(NULL) == NULL);
    sqlite3_value_free(dup);
    sqlite3_value_free(NULL); /* no-op */
  }

  /* sqlite3_result_value: a UDF that echoes its argument. */
  {
    sqlite3_create_function(db, "echo", 1, SQLITE_UTF8, NULL, echo_fn, NULL, NULL);
    sqlite3_stmt *es = NULL;
    sqlite3_prepare_v2(db, "SELECT echo(123), echo('yo')", -1, &es, NULL);
    CHECK("result_value step", sqlite3_step(es) == SQLITE_ROW);
    CHECK("result_value int", sqlite3_column_int64(es, 0) == 123);
    CHECK("result_value text", strcmp((const char *)sqlite3_column_text(es, 1), "yo") == 0);
    sqlite3_finalize(es);
  }

  /* sqlite3_next_stmt / db_filename / db_readonly / txn_state on a fresh conn. */
  {
    sqlite3 *ns = NULL;
    sqlite3_open(":memory:", &ns);
    CHECK("next_stmt empty conn", sqlite3_next_stmt(ns, NULL) == NULL);
    sqlite3_stmt *a = NULL, *b = NULL;
    sqlite3_prepare_v2(ns, "SELECT 1", -1, &a, NULL);
    sqlite3_prepare_v2(ns, "SELECT 2", -1, &b, NULL);
    int cnt = 0, saw_a = 0, saw_b = 0;
    for (sqlite3_stmt *s = sqlite3_next_stmt(ns, NULL); s; s = sqlite3_next_stmt(ns, s)) {
      cnt++;
      if (s == a) saw_a = 1;
      if (s == b) saw_b = 1;
    }
    CHECK("next_stmt lists both live stmts", cnt == 2 && saw_a && saw_b);
    sqlite3_finalize(a);
    cnt = 0; saw_b = 0;
    for (sqlite3_stmt *s = sqlite3_next_stmt(ns, NULL); s; s = sqlite3_next_stmt(ns, s)) {
      cnt++;
      if (s == b) saw_b = 1;
    }
    CHECK("next_stmt after finalize one", cnt == 1 && saw_b);
    sqlite3_finalize(b);
    CHECK("next_stmt empty after all finalized", sqlite3_next_stmt(ns, NULL) == NULL);

    /* db_filename: "" for in-memory main; NULL for unknown schema. */
    CHECK("db_filename main empty (memory)", strcmp(sqlite3_db_filename(ns, "main"), "") == 0);
    CHECK("db_filename NULL name == main", sqlite3_db_filename(ns, NULL) != NULL);
    CHECK("db_filename unknown -> NULL", sqlite3_db_filename(ns, "nope") == NULL);
    /* db_readonly: rw memory db -> 0; unknown schema -> -1. */
    CHECK("db_readonly main rw", sqlite3_db_readonly(ns, "main") == 0);
    CHECK("db_readonly unknown -> -1", sqlite3_db_readonly(ns, "nope") == -1);
    /* txn_state: NONE in autocommit, WRITE inside a writing transaction. */
    CHECK("txn_state NONE autocommit", sqlite3_txn_state(ns, NULL) == SQLITE_TXN_NONE);
    sqlite3_exec(ns, "CREATE TABLE tx(x)", NULL, NULL, NULL);
    sqlite3_exec(ns, "BEGIN", NULL, NULL, NULL);
    sqlite3_exec(ns, "INSERT INTO tx VALUES(1)", NULL, NULL, NULL);
    CHECK("txn_state WRITE in transaction", sqlite3_txn_state(ns, NULL) == SQLITE_TXN_WRITE);
    sqlite3_exec(ns, "ROLLBACK", NULL, NULL, NULL);
    sqlite3_close(ns);
  }

  /* sqlite3_limit: reports SQLite defaults (the setter is checked below). */
  CHECK("limit LENGTH default", sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1) == 1000000000);
  CHECK("limit VARIABLE_NUMBER default", sqlite3_limit(db, SQLITE_LIMIT_VARIABLE_NUMBER, -1) == 32766);
  CHECK("limit ATTACHED default", sqlite3_limit(db, SQLITE_LIMIT_ATTACHED, -1) == 10);
  CHECK("limit COLUMN default", sqlite3_limit(db, SQLITE_LIMIT_COLUMN, -1) == 2000);
  CHECK("limit unknown id -> -1", sqlite3_limit(db, 99, -1) == -1);

  /* Heap / memory accounting. soft/hard_heap_limit64 return the PRIOR limit,
     0 by default (this shim never enforces one) — matches the oracle's first
     call too. memory_used/highwater are a graphite approximation (always 0);
     asserted as >= 0 so the same check also holds against real sqlite, which
     reports live bytes. */
  CHECK("soft_heap_limit64 prior 0", sqlite3_soft_heap_limit64(1000000) == 0);
  CHECK("hard_heap_limit64 prior 0", sqlite3_hard_heap_limit64(1000000) == 0);
  CHECK("memory_used >= 0", sqlite3_memory_used() >= 0);
  CHECK("memory_highwater >= 0", sqlite3_memory_highwater(0) >= 0);

  /* Mutexes: single-threaded no-op shim (non-NULL handle, try succeeds). */
  {
    sqlite3_mutex *m = sqlite3_mutex_alloc(0);
    CHECK("mutex_alloc non-NULL", m != NULL);
    sqlite3_mutex_enter(m);
    sqlite3_mutex_leave(m);
    CHECK("mutex_try OK", sqlite3_mutex_try(m) == SQLITE_OK);
    sqlite3_mutex_leave(m);
    sqlite3_mutex_free(m);
  }

  /* 3.55 additions: limits, sqlite3_incomplete, sqlite3_str, result_str,
     db_config, serialize/deserialize, the malloc family. */
  CHECK("limit FUNCTION_ARG default", sqlite3_limit(db, SQLITE_LIMIT_FUNCTION_ARG, -1) == 1000);
  CHECK("limit PARSER_DEPTH default", sqlite3_limit(db, SQLITE_LIMIT_PARSER_DEPTH, -1) == 2500);
  CHECK("limit SCHEMA default", sqlite3_limit(db, SQLITE_LIMIT_SCHEMA, -1) == 10000000);
  CHECK("limit TRIGGER_STEPS default", sqlite3_limit(db, SQLITE_LIMIT_TRIGGER_STEPS, -1) == 65000);
  CHECK("limit CTES default", sqlite3_limit(db, SQLITE_LIMIT_CTES, -1) == 50000);
  /* The setter returns the prior value; a value over the hard bound clamps. */
  CHECK("limit CTES set", sqlite3_limit(db, SQLITE_LIMIT_CTES, 1) == 50000);
  CHECK("limit CTES enforced",
        sqlite3_exec(db, "WITH a AS (SELECT 1) SELECT * FROM a", 0, 0, 0) == SQLITE_ERROR);
  CHECK("limit CTES restore", sqlite3_limit(db, SQLITE_LIMIT_CTES, 50000) == 1);
  CHECK("limit LENGTH min clamp", (sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 5),
        sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 1000000000)) == 30);

  CHECK("incomplete: complete", sqlite3_incomplete("SELECT 1;") == SQLITE_OK);
  CHECK("incomplete: empty", sqlite3_incomplete("  -- hi\n") == SQLITE_EMPTY);
  CHECK("incomplete: NULL", sqlite3_incomplete(NULL) == SQLITE_MISUSE);
  CHECK("incomplete: open quote", ((sqlite3_incomplete("SELECT 'a") >> 16) & 0xff) == '\'');
  CHECK("incomplete: parens", (sqlite3_incomplete("SELECT (1") >> 32) == 1);
  CHECK("complete: trigger body", sqlite3_complete(
      "CREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT 1;") == 0);
  CHECK("complete: trigger end", sqlite3_complete(
      "CREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT 1; END;") == 1);

  {
    sqlite3_str *p = sqlite3_str_new(db);
    sqlite3_str_appendall(p, "abc");
    sqlite3_str_append(p, "defgh", 2);
    sqlite3_str_appendchar(p, 3, 'x');
    CHECK("str length", sqlite3_str_length(p) == 8);
    CHECK("str value", strcmp(sqlite3_str_value(p), "abcdexxx") == 0);
    sqlite3_str_truncate(p, 4);
    CHECK("str truncate", strcmp(sqlite3_str_value(p), "abcd") == 0);
    CHECK("str errcode", sqlite3_str_errcode(p) == SQLITE_OK);
    char *z = sqlite3_str_finish(p);
    CHECK("str finish", z && strcmp(z, "abcd") == 0 && sqlite3_msize(z) >= 5);
    sqlite3_free(z);
    sqlite3_str *e = sqlite3_str_new(db);
    CHECK("str finish empty is NULL", sqlite3_str_finish(e) == NULL);
  }
  CHECK("create_function str_fn", sqlite3_create_function(db, "str_fn", 1, SQLITE_UTF8, NULL,
                                                          str_fn, NULL, NULL) == SQLITE_OK);
  CHECK("result_str", strcmp(scalar_text(db, "SELECT str_fn('q')"), "<q>") == 0);

  {
    int v = -1;
    CHECK("db_config FKEY default", sqlite3_db_config(db, SQLITE_DBCONFIG_ENABLE_FKEY, -1, &v) == SQLITE_OK && v == 0);
    CHECK("db_config FKEY on", sqlite3_db_config(db, SQLITE_DBCONFIG_ENABLE_FKEY, 1, &v) == SQLITE_OK && v == 1);
    CHECK("db_config TRIGGER default", sqlite3_db_config(db, SQLITE_DBCONFIG_ENABLE_TRIGGER, -1, &v) == SQLITE_OK && v == 1);
    v = 42;
    CHECK("db_config FP_DIGITS no-op", sqlite3_db_config(db, SQLITE_DBCONFIG_FP_DIGITS, 5, &v) == SQLITE_ERROR && v == 42);
    CHECK("db_config VDBE_TRACE (release)", sqlite3_db_config(db, SQLITE_DBCONFIG_VDBE_TRACE, 1, &v) == SQLITE_ERROR);
  }

  {
    sqlite3 *m = NULL;
    sqlite3_int64 sz = 0;
    sqlite3_open(":memory:", &m);
    sqlite3_exec(m, "CREATE TABLE s(x); INSERT INTO s VALUES(7);", NULL, NULL, NULL);
    unsigned char *img = sqlite3_serialize(m, "main", &sz, 0);
    CHECK("serialize image", img != NULL && sz > 0 && sz % 512 == 0 && memcmp(img, "SQLite format 3", 15) == 0);
    sqlite3_int64 sz2 = 0;
    CHECK("serialize unknown schema", sqlite3_serialize(m, "nosuch", &sz2, 0) == NULL && sz2 == -1);
    sqlite3 *d = NULL;
    sqlite3_open(":memory:", &d);
    CHECK("deserialize", sqlite3_deserialize(d, "main", img, sz, sz, SQLITE_DESERIALIZE_FREEONCLOSE) == SQLITE_OK);
    CHECK("deserialized content", strcmp(scalar_text(d, "SELECT x FROM s"), "7") == 0);
    sqlite3_close(d);
    sqlite3_close(m);
  }

  {
    void *a = sqlite3_malloc(10);
    CHECK("malloc", a != NULL && sqlite3_msize(a) >= 10);
    memset(a, 'z', 10);
    a = sqlite3_realloc(a, 100);
    CHECK("realloc keeps data", a != NULL && ((char *)a)[9] == 'z' && sqlite3_msize(a) >= 100);
    sqlite3_free(a);
    CHECK("malloc(0) is NULL", sqlite3_malloc(0) == NULL);
  }

  {
    /* Issue #29: SQL text is a byte string; non-UTF-8 bytes in a literal pass
       through verbatim (prepare and exec). */
    sqlite3 *m = NULL;
    sqlite3_open(":memory:", &m);
    sqlite3_stmt *st = NULL;
    rc = sqlite3_prepare_v2(m, "SELECT hex('\xff\xfe'), '\xff'", -1, &st, NULL);
    CHECK("prepare non-utf8", rc == SQLITE_OK && st != NULL);
    CHECK("non-utf8 step", sqlite3_step(st) == SQLITE_ROW);
    CHECK("non-utf8 hex", strcmp((const char *)sqlite3_column_text(st, 0), "FFFE") == 0);
    CHECK("non-utf8 bytes", sqlite3_column_bytes(st, 1) == 1 &&
          ((const unsigned char *)sqlite3_column_text(st, 1))[0] == 0xff);
    CHECK("sqlite3_sql keeps bytes", strcmp(sqlite3_sql(st), "SELECT hex('\xff\xfe'), '\xff'") == 0);
    sqlite3_finalize(st);
    rc = sqlite3_exec(m, "CREATE TABLE b(x); INSERT INTO b VALUES('\xc3\x28');", NULL, NULL, NULL);
    CHECK("exec non-utf8", rc == SQLITE_OK);
    CHECK("exec non-utf8 stored", strcmp(scalar_text(m, "SELECT hex(x) FROM b"), "C328") == 0);
    sqlite3_close(m);
  }

  /* Issue #29: shared-cache in-memory databases with table locks. */
  {
    sqlite3 *a = NULL, *b = NULL;
    CHECK("open shared a", sqlite3_open_v2("file:g29cap?mode=memory&cache=shared", &a, 0x46, NULL) == SQLITE_OK);
    CHECK("open shared b", sqlite3_open_v2("file:g29cap?mode=memory&cache=shared", &b, 0x46, NULL) == SQLITE_OK);
    sqlite3_exec(a, "CREATE TABLE t(x); INSERT INTO t VALUES(1); BEGIN; INSERT INTO t VALUES(2);", NULL, NULL, NULL);
    sqlite3_stmt *st = NULL;
    sqlite3_prepare_v2(b, "SELECT count(*) FROM t", -1, &st, NULL);
    CHECK("shared read of write-locked table -> LOCKED", sqlite3_step(st) == SQLITE_LOCKED);
    CHECK("shared errmsg", strcmp(sqlite3_errmsg(b), "database table is locked: t") == 0);
    CHECK("shared extended code 262", sqlite3_extended_errcode(b) == SQLITE_LOCKED_SHAREDCACHE &&
          sqlite3_errcode(b) == SQLITE_LOCKED);
    sqlite3_finalize(st);
    CHECK("shared second writer -> LOCKED", sqlite3_exec(b, "INSERT INTO t VALUES(3)", NULL, NULL, NULL) == SQLITE_LOCKED);
    sqlite3_exec(a, "COMMIT", NULL, NULL, NULL);
    CHECK("shared commit visible", strcmp(scalar_text(b, "SELECT count(*) FROM t"), "2") == 0);
    sqlite3_close(a);
    sqlite3_close(b);
  }

  /* Issue #29: extended result codes and blob transaction semantics. */
  {
    sqlite3 *m = NULL;
    sqlite3_open(":memory:", &m);
    sqlite3_exec(m, "CREATE TABLE u(a UNIQUE, b NOT NULL, c CHECK(c > 0), d BLOB);"
                    "INSERT INTO u VALUES(1, 1, 1, x'0102');", NULL, NULL, NULL);
    rc = sqlite3_exec(m, "INSERT INTO u VALUES(1, 1, 1, NULL)", NULL, NULL, NULL);
    CHECK("unique -> CONSTRAINT", rc == SQLITE_CONSTRAINT &&
          sqlite3_extended_errcode(m) == SQLITE_CONSTRAINT_UNIQUE &&
          sqlite3_errcode(m) == SQLITE_CONSTRAINT);
    CHECK("unique errmsg", strcmp(sqlite3_errmsg(m), "UNIQUE constraint failed: u.a") == 0);
    sqlite3_exec(m, "INSERT INTO u VALUES(2, NULL, 1, NULL)", NULL, NULL, NULL);
    CHECK("not null ext", sqlite3_extended_errcode(m) == SQLITE_CONSTRAINT_NOTNULL);
    sqlite3_exec(m, "INSERT INTO u VALUES(3, 1, 0, NULL)", NULL, NULL, NULL);
    CHECK("check ext", sqlite3_extended_errcode(m) == SQLITE_CONSTRAINT_CHECK);
    sqlite3_exec(m, "SELECT 1 LIMIT 'x'", NULL, NULL, NULL);
    CHECK("mismatch ext", sqlite3_extended_errcode(m) == SQLITE_MISMATCH);
    CHECK("errstr extended", strcmp(sqlite3_errstr(SQLITE_CONSTRAINT_UNIQUE), "constraint failed") == 0 &&
          strcmp(sqlite3_errstr(SQLITE_ABORT_ROLLBACK), "abort due to ROLLBACK") == 0 &&
          strcmp(sqlite3_errstr(SQLITE_BUSY), "database is locked") == 0);
    /* A writable blob holds the transaction: COMMIT is refused (BUSY),
       ROLLBACK aborts the handle (SQLITE_ABORT_ROLLBACK). */
    sqlite3_blob *bl = NULL;
    CHECK("blob open rw", sqlite3_blob_open(m, NULL, "u", "d", 1, 1, &bl) == SQLITE_OK);
    sqlite3_exec(m, "BEGIN", NULL, NULL, NULL);
    CHECK("commit with blob -> BUSY",
          sqlite3_exec(m, "COMMIT", NULL, NULL, NULL) == SQLITE_BUSY &&
          strcmp(sqlite3_errmsg(m), "cannot commit transaction - SQL statements in progress") == 0);
    sqlite3_exec(m, "ROLLBACK", NULL, NULL, NULL);
    char one[1];
    CHECK("blob after rollback -> ABORT", sqlite3_blob_read(bl, one, 1, 0) == SQLITE_ABORT &&
          sqlite3_extended_errcode(m) == SQLITE_ABORT_ROLLBACK);
    CHECK("blob close", sqlite3_blob_close(bl) == SQLITE_OK);
    sqlite3_close(m);
  }

  /* WITH … INSERT/UPDATE/DELETE are writes, classified by the parsed
     statement rather than the leading keyword. */
  {
    sqlite3 *m = NULL;
    sqlite3_open(":memory:", &m);
    sqlite3_exec(m, "CREATE TABLE w(a)", NULL, NULL, NULL);
    rc = sqlite3_exec(m, "WITH c(x) AS (VALUES(1),(2),(3)) INSERT INTO w SELECT x FROM c;"
                         "WITH c(x) AS (VALUES(2)) UPDATE w SET a = a * 10 WHERE a IN (SELECT x FROM c);"
                         "WITH c(x) AS (VALUES(1)) DELETE FROM w WHERE a IN (SELECT x FROM c)",
                      NULL, NULL, NULL);
    CHECK("exec WITH … INSERT/UPDATE/DELETE", rc == SQLITE_OK);
    CHECK("WITH DML result", strcmp(scalar_text(m, "SELECT group_concat(a) FROM w"), "20,3") == 0);
    CHECK("WITH DELETE changes", sqlite3_changes(m) == 1);
    sqlite3_stmt *ws = NULL;
    rc = sqlite3_prepare_v2(m, "WITH c(x) AS (VALUES(7)) INSERT INTO w SELECT x FROM c", -1, &ws, NULL);
    CHECK("prepare WITH INSERT", rc == SQLITE_OK && !sqlite3_stmt_readonly(ws));
    CHECK("step WITH INSERT", sqlite3_step(ws) == SQLITE_DONE);
    sqlite3_finalize(ws);
    rc = sqlite3_prepare_v2(m, "WITH c(x) AS (VALUES(1)) SELECT count(*) FROM w, c", -1, &ws, NULL);
    CHECK("WITH SELECT readonly", rc == SQLITE_OK && sqlite3_stmt_readonly(ws));
    CHECK("WITH SELECT row", sqlite3_step(ws) == SQLITE_ROW && sqlite3_column_int(ws, 0) == 3);
    sqlite3_finalize(ws);
    sqlite3_close(m);
  }

  sqlite3_close(db);

  printf(failures ? "\n%d FAILURE(S)\n" : "\nALL PASS\n", failures);
  return failures ? 1 : 0;
}
