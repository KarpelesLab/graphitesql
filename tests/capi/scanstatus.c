/* sqlite3_stmt_scanstatus_v2(): the per-loop counters of a statement
** prepared with SQLITE_DBCONFIG_STMT_SCANSTATUS on. Built against
** graphitesql and against SQLite 3.55.0 (with SQLITE_ENABLE_STMT_SCANSTATUS)
** by run.sh, whose outputs must match. Cycles are timing-based in SQLite,
** so only their sign is printed. */
#include <stdio.h>
#include "sqlite3.h"

static void report(sqlite3 *db, const char *zSql){
  sqlite3_stmt *st = 0;
  int f, i;
  sqlite3_int64 nTotal = -1;
  if( sqlite3_prepare_v2(db, zSql, -1, &st, 0) ){
    printf("prepare error: %s\n", sqlite3_errmsg(db));
    return;
  }
  while( sqlite3_step(st)==SQLITE_ROW ){}
  printf("== %s\n", zSql);
  sqlite3_stmt_scanstatus_v2(st, -1, SQLITE_SCANSTAT_NCYCLE, 0, &nTotal);
  printf("total cycles>0: %d\n", nTotal>0);
  for(f=0; f<2; f++){
    for(i=0; ; i++){
      sqlite3_int64 nl = 0, nv = 0, nc = 0;
      double est = 0;
      const char *nm = 0, *ex = 0;
      int id = 0, pid = 0;
      if( sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_NLOOP, f, &nl) ) break;
      sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_NVISIT, f, &nv);
      sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_EST, f, &est);
      sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_NAME, f, &nm);
      sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_EXPLAIN, f, &ex);
      sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_SELECTID, f, &id);
      sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_PARENTID, f, &pid);
      sqlite3_stmt_scanstatus_v2(st, i, SQLITE_SCANSTAT_NCYCLE, f, &nc);
      printf("%d %d: loop=%lld visit=%lld est=%g name=%s explain=%s id=%d pid=%d"
             " cycles=%s\n", f, i, nl, nv, est, nm ? nm : "(null)",
             ex ? ex : "(null)", id, pid, nc<0 ? "-1" : "n");
    }
  }
  {
    sqlite3_int64 nl = -5;
    sqlite3_stmt_scanstatus_reset(st);
    sqlite3_stmt_scanstatus(st, 0, SQLITE_SCANSTAT_NLOOP, &nl);
    printf("after reset: %lld\n", nl);
    printf("bad op: %d\n", sqlite3_stmt_scanstatus(st, 0, 99, &nl));
  }
  sqlite3_finalize(st);
}

int main(void){
  sqlite3 *db;
  sqlite3_open(":memory:", &db);
  sqlite3_exec(db,
    "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);"
    "CREATE INDEX tb ON t(b);"
    "CREATE TABLE u(x, y);"
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<60)"
    "  INSERT INTO t SELECT i, i%7, i*3 FROM n;"
    "INSERT INTO u SELECT a%10, a FROM t WHERE a<=30;", 0, 0, 0);
  /* Off: no counters. (A SQLITE_ENABLE_STMT_SCANSTATUS build starts with
  ** it on; the shell and graphitesql start with it off.) */
  sqlite3_db_config(db, SQLITE_DBCONFIG_STMT_SCANSTATUS, 0, (int*)0);
  report(db, "SELECT count(*) FROM t WHERE b=3");
  sqlite3_db_config(db, SQLITE_DBCONFIG_STMT_SCANSTATUS, 1, (int*)0);
  report(db, "SELECT * FROM t");
  report(db, "SELECT * FROM t WHERE b=3");
  report(db, "SELECT t.a, u.y FROM t, u WHERE t.a=u.x");
  report(db, "SELECT a FROM t WHERE a IN (SELECT x FROM u) ORDER BY c DESC LIMIT 3");
  report(db, "SELECT (SELECT max(y) FROM u WHERE x=t.b) FROM t LIMIT 4");
  report(db, "SELECT b, count(*) FROM t GROUP BY b ORDER BY 2");
  report(db, "UPDATE t SET c=c+1 WHERE b=2");
  sqlite3_close(db);
  return 0;
}
