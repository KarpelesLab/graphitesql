/*
** Oracle for tests/session_strm.rs: the streaming session interfaces of the
** SQLite session extension, printing every xOutput chunk as one hex line.
** Built by the test against the amalgamation with SQLITE_ENABLE_SESSION.
**
**   session_strm gen    CHUNK SETUP SQL           changeset_strm, patchset_strm
**   session_strm invert CHUNK HEX                 changeset_invert_strm
**   session_strm concat CHUNK HEXA HEXB           changeset_concat_strm
**   session_strm group  CHUNK HEX...              changegroup_add_strm + output_strm
**   session_strm rebase CHUNK REBASEHEX HEX       rebaser_rebase_strm
**   session_strm apply  CHUNK READ SETUP HEX DUMP changeset_apply_strm, then DUMP
**
** Every input is read through xInput READ bytes at a time (1 when not given).
** Output: "<label> <hex>" per chunk, "<label> end" after the last one, and
** "error <rc>" on failure.
*/
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "sqlite3.h"

typedef struct Blob { unsigned char *a; int n; int i; int nRead; } Blob;

static const char *zLabel = "out";

static int xOutput(void *pCtx, const void *pData, int nData){
  int i;
  (void)pCtx;
  printf("%s ", zLabel);
  for(i=0; i<nData; i++) printf("%02x", ((const unsigned char*)pData)[i]);
  printf("\n");
  return SQLITE_OK;
}

static int xInput(void *pCtx, void *pData, int *pnData){
  Blob *p = (Blob*)pCtx;
  int n = *pnData;
  if( n>p->nRead ) n = p->nRead;
  if( n>p->n - p->i ) n = p->n - p->i;
  memcpy(pData, &p->a[p->i], n);
  p->i += n;
  *pnData = n;
  return SQLITE_OK;
}

static Blob unhex(const char *z, int nRead){
  Blob b;
  int i;
  b.n = (int)strlen(z)/2;
  b.a = malloc(b.n+1);
  b.i = 0;
  b.nRead = nRead;
  for(i=0; i<b.n; i++){
    unsigned int x;
    sscanf(&z[i*2], "%2x", &x);
    b.a[i] = (unsigned char)x;
  }
  return b;
}

static void done(const char *zL, int rc){
  if( rc ){ printf("error %d\n", rc); exit(0); }
  printf("%s end\n", zL);
}

static int xConflict(void *pCtx, int eConflict, sqlite3_changeset_iter *p){
  (void)pCtx; (void)p;
  if( eConflict==SQLITE_CHANGESET_CONFLICT ) return SQLITE_CHANGESET_REPLACE;
  return SQLITE_CHANGESET_OMIT;
}

static int dump_cb(void *pCtx, int n, char **az, char **azCol){
  int i;
  (void)pCtx; (void)azCol;
  for(i=0; i<n; i++) printf("%s%s", i ? "|" : "row ", az[i] ? az[i] : "NULL");
  printf("\n");
  return 0;
}

int main(int argc, char **argv){
  int chunk, rc = SQLITE_OK;
  const char *zOp;
  if( argc<3 ) return 2;
  zOp = argv[1];
  chunk = atoi(argv[2]);
  sqlite3session_config(SQLITE_SESSION_CONFIG_STRMSIZE, &chunk);

  if( strcmp(zOp, "gen")==0 && argc==5 ){
    sqlite3 *db;
    sqlite3_session *pS;
    sqlite3_open(":memory:", &db);
    rc = sqlite3_exec(db, argv[3], 0, 0, 0);
    if( rc ) done("gen", rc);
    sqlite3session_create(db, "main", &pS);
    sqlite3session_attach(pS, 0);
    rc = sqlite3_exec(db, argv[4], 0, 0, 0);
    if( rc ) done("gen", rc);
    zLabel = "cs";
    rc = sqlite3session_changeset_strm(pS, xOutput, 0);
    done("cs", rc);
    zLabel = "ps";
    rc = sqlite3session_patchset_strm(pS, xOutput, 0);
    done("ps", rc);
  }else if( strcmp(zOp, "invert")==0 && argc==4 ){
    Blob b = unhex(argv[3], 1);
    rc = sqlite3changeset_invert_strm(xInput, &b, xOutput, 0);
    done("out", rc);
  }else if( strcmp(zOp, "concat")==0 && argc==5 ){
    Blob a = unhex(argv[3], 1);
    Blob b = unhex(argv[4], 3);
    rc = sqlite3changeset_concat_strm(xInput, &a, xInput, &b, xOutput, 0);
    done("out", rc);
  }else if( strcmp(zOp, "group")==0 ){
    sqlite3_changegroup *pG;
    int i;
    sqlite3changegroup_new(&pG);
    for(i=3; rc==SQLITE_OK && i<argc; i++){
      Blob b = unhex(argv[i], 5);
      rc = sqlite3changegroup_add_strm(pG, xInput, &b);
    }
    if( rc==SQLITE_OK ) rc = sqlite3changegroup_output_strm(pG, xOutput, 0);
    done("out", rc);
  }else if( strcmp(zOp, "rebase")==0 && argc==5 ){
    sqlite3_rebaser *pR;
    Blob r = unhex(argv[3], 1);
    Blob b = unhex(argv[4], 2);
    sqlite3rebaser_create(&pR);
    rc = sqlite3rebaser_configure(pR, r.n, r.a);
    if( rc==SQLITE_OK ) rc = sqlite3rebaser_rebase_strm(pR, xInput, &b, xOutput, 0);
    done("out", rc);
  }else if( strcmp(zOp, "apply")==0 && argc==7 ){
    sqlite3 *db;
    Blob b = unhex(argv[5], atoi(argv[3]));
    sqlite3_open(":memory:", &db);
    rc = sqlite3_exec(db, argv[4], 0, 0, 0);
    if( rc ) done("apply", rc);
    rc = sqlite3changeset_apply_strm(db, xInput, &b, 0, xConflict, 0);
    if( rc ) done("apply", rc);
    rc = sqlite3_exec(db, argv[6], dump_cb, 0, 0);
    done("apply", rc);
  }else{
    return 2;
  }
  return 0;
}
