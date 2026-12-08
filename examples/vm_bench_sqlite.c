/* SQLite side of examples/vm_bench.rs: the same statements and row counts
** through the C API (prepare once + reset, and prepare per execution for the
** point query). Build instructions are in examples/vm_bench.rs. */
#include "sqlite3.h"
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
static double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec+t.tv_nsec*1e-9;}
static sqlite3*setup(int rows){sqlite3*db;sqlite3_open(":memory:",&db);
 sqlite3_exec(db,"CREATE TABLE t(a INTEGER PRIMARY KEY, b INTEGER, c TEXT);CREATE INDEX tb ON t(b);BEGIN",0,0,0);
 sqlite3_stmt*s;sqlite3_prepare_v2(db,"INSERT INTO t VALUES(?1,?2,?3)",-1,&s,0);char buf[64];
 for(int i=1;i<=rows;i++){sqlite3_bind_int64(s,1,i);sqlite3_bind_int64(s,2,((long long)i*7919)%rows);snprintf(buf,64,"row number %d",i);sqlite3_bind_text(s,3,buf,-1,SQLITE_TRANSIENT);sqlite3_step(s);sqlite3_reset(s);}
 sqlite3_finalize(s);sqlite3_exec(db,"COMMIT",0,0,0);return db;}
int main(int argc,char**argv){int rows=argc>1?atoi(argv[1]):20000;
 sqlite3*db=setup(rows);sqlite3_stmt*s=0;double t;long long sink=0;
 t=now();for(int i=1;i<=rows;i++){sqlite3_prepare_v2(db,"SELECT b, c FROM t WHERE a=?1",-1,&s,0);sqlite3_bind_int64(s,1,(i*13)%rows+1);while(sqlite3_step(s)==SQLITE_ROW){sink+=sqlite3_column_int64(s,0);sqlite3_column_text(s,1);}sqlite3_finalize(s);}
 printf("prep-each point_rowid %8.0f ns/op\n",(now()-t)*1e9/rows);
 sqlite3_prepare_v2(db,"SELECT b, c FROM t WHERE a=?1",-1,&s,0);
 t=now();for(int i=1;i<=rows;i++){sqlite3_bind_int64(s,1,(i*13)%rows+1);while(sqlite3_step(s)==SQLITE_ROW){sink+=sqlite3_column_int64(s,0);sqlite3_column_text(s,1);}sqlite3_reset(s);}
 sqlite3_finalize(s);
 printf("prepared  point_rowid %8.0f ns/op\n",(now()-t)*1e9/rows);
 sqlite3_prepare_v2(db,"SELECT a FROM t WHERE b=?1",-1,&s,0);
 t=now();for(int i=0;i<rows;i++){sqlite3_bind_int64(s,1,i);while(sqlite3_step(s)==SQLITE_ROW){sink+=sqlite3_column_int64(s,0);}sqlite3_reset(s);}
 sqlite3_finalize(s);printf("prepared  point_index %8.0f ns/op\n",(now()-t)*1e9/rows);
 sqlite3_prepare_v2(db,"SELECT a, b, c FROM t",-1,&s,0);
 t=now();for(int k=0;k<10;k++){while(sqlite3_step(s)==SQLITE_ROW){sink+=sqlite3_column_int64(s,0)+sqlite3_column_int64(s,1);sqlite3_column_text(s,2);}sqlite3_reset(s);}
 sqlite3_finalize(s);printf("prepared  scan_rows %8.0f ns/op\n",(now()-t)*1e9/rows/10);
 sqlite3_exec(db,"CREATE TABLE u(a INTEGER PRIMARY KEY, b INTEGER, c TEXT)",0,0,0);
 sqlite3_prepare_v2(db,"INSERT INTO u VALUES(?1, ?2, ?3)",-1,&s,0);
 t=now();sqlite3_exec(db,"BEGIN",0,0,0);for(int i=1;i<=rows;i++){sqlite3_bind_int64(s,1,i);sqlite3_bind_int64(s,2,i*3);sqlite3_bind_text(s,3,"some text value",-1,SQLITE_STATIC);sqlite3_step(s);sqlite3_reset(s);}sqlite3_exec(db,"COMMIT",0,0,0);
 sqlite3_finalize(s);printf("prepared  insert %8.0f ns/op\n",(now()-t)*1e9/rows);
 sqlite3_prepare_v2(db,"UPDATE t SET b=b+1 WHERE a=?1",-1,&s,0);
 t=now();sqlite3_exec(db,"BEGIN",0,0,0);for(int i=1;i<=rows;i++){sqlite3_bind_int64(s,1,i);sqlite3_step(s);sqlite3_reset(s);}sqlite3_exec(db,"COMMIT",0,0,0);
 sqlite3_finalize(s);printf("prepared  update_rowid %8.0f ns/op\n",(now()-t)*1e9/rows);
 sqlite3_prepare_v2(db,"DELETE FROM t WHERE a=?1",-1,&s,0);
 t=now();sqlite3_exec(db,"BEGIN",0,0,0);for(int i=1;i<=rows;i++){sqlite3_bind_int64(s,1,i);sqlite3_step(s);sqlite3_reset(s);}sqlite3_exec(db,"COMMIT",0,0,0);
 sqlite3_finalize(s);printf("prepared  delete_rowid %8.0f ns/op\n",(now()-t)*1e9/rows);
 sqlite3_close(db);
 return sink==42;}
