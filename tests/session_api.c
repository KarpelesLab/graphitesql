/*
** Oracle for tests/session_api.rs: the changeset iterator, the order of
** xInput reads against output and callbacks, change groups (patchsets,
** schema, add_change, the change_* builder) and changeset_apply_v2/v3.
** Built by the test against the amalgamation with SQLITE_ENABLE_SESSION.
**
** Every xInput call prints "in <asked> <given>"; every xOutput chunk
** "out <hex>"; values print as n, i:<int>, f:<16 hex bits>, t:<hex>,
** b:<hex>, or - when undefined; a failing call prints "rc <n>".
**
**   session_api iter   CHUNK READ FLAGS HEX
**       READ 0: sqlite3changeset_start_v2 on the blob; else _start_v2_strm
**       reading READ bytes per call. Prints every change.
**   session_api invert CHUNK READ HEX
**   session_api rebase CHUNK READ REBASEHEX HEX
**   session_api group  CHUNK READ PATCHCFG SCHEMASQL HEX...
**       PATCHCFG is passed to changegroup_config(PATCHSET) first (-1
**       queries); SCHEMASQL "-" for none, else the schema comes from a
**       database built by it. Each HEX is added (by stream when READ>0);
**       a HEX starting with '+' is added change by change through
**       sqlite3changegroup_add_change (every other change).
**   session_api build  PATCHCFG SCHEMASQL SEEDHEX CMD...
**       The sqlite3changegroup_change_* builder: CMD is
**       begin:OP:TAB:IND  int:NEW:COL:V  null:NEW:COL  real:NEW:COL:V
**       text:NEW:COL:STR  blob:NEW:COL:HEX  finish:DISCARD
**   session_api session CMD...
**       Sessions on one database; CMD is sql:SQL  create:N  attach:N:TAB
**       (TAB * for all)  filter:N:TABS  enable:N:V  indirect:N:V  size:N:V
**       rowid:N:V  cs:N (changeset, patchset, isempty, changeset_size)
**       diff:N:DB:TAB  delete:N
**   session_api apply  CHUNK READ FLAGS SETUP HEX DUMP POLICY SKIP V3
**       sqlite3changeset_apply_v2(_strm) (v3 when V3 is 1): POLICY is five
**       letters (O, R or A) answering DATA, NOTFOUND, CONFLICT,
**       CONSTRAINT, FOREIGN_KEY; SKIP is a comma list of tables to filter
**       out ("-" for none; with V3, "#N" skips every Nth change).
*/
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include "sqlite3.h"

typedef struct Blob { unsigned char *a; int n; int i; int nRead; } Blob;

static int xOutput(void *pCtx, const void *pData, int nData){
  int i;
  (void)pCtx;
  printf("out ");
  for(i=0; i<nData; i++) printf("%02x", ((const unsigned char*)pData)[i]);
  printf("\n");
  return SQLITE_OK;
}

static int xInput(void *pCtx, void *pData, int *pnData){
  Blob *p = (Blob*)pCtx;
  int n = *pnData;
  int asked = n;
  if( n>p->nRead ) n = p->nRead;
  if( n>p->n - p->i ) n = p->n - p->i;
  memcpy(pData, &p->a[p->i], n);
  p->i += n;
  *pnData = n;
  printf("in %d %d\n", asked, n);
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

static void hexout(const unsigned char *a, int n){
  int i;
  for(i=0; i<n; i++) printf("%02x", a[i]);
}

static void value(sqlite3_value *p){
  if( p==0 ){ printf("-"); return; }
  switch( sqlite3_value_type(p) ){
    case SQLITE_NULL: printf("n"); break;
    case SQLITE_INTEGER: printf("i:%lld", sqlite3_value_int64(p)); break;
    case SQLITE_FLOAT: {
      double r = sqlite3_value_double(p);
      unsigned long long u;
      memcpy(&u, &r, 8);
      printf("f:%016llx", u);
      break;
    }
    case SQLITE_TEXT:
      printf("t:");
      hexout(sqlite3_value_text(p), sqlite3_value_bytes(p));
      break;
    default:
      printf("b:");
      hexout(sqlite3_value_blob(p), sqlite3_value_bytes(p));
      break;
  }
}

/* Print the change the iterator is on: op, pk and every old/new value. */
static void change(sqlite3_changeset_iter *pIter){
  const char *zTab; int nCol, op, bInd, i, rc;
  unsigned char *abPK; int nPK;
  sqlite3changeset_op(pIter, &zTab, &nCol, &op, &bInd);
  sqlite3changeset_pk(pIter, &abPK, &nPK);
  printf("op %s %d %d %d pk ", zTab, nCol, op, bInd);
  hexout(abPK, nPK);
  printf("\n");
  for(i=0; i<=nCol; i++){
    sqlite3_value *p = 0;
    rc = sqlite3changeset_old(pIter, i, &p);
    printf(" old %d ", i);
    if( rc ) printf("rc %d", rc); else value(p);
    p = 0;
    rc = sqlite3changeset_new(pIter, i, &p);
    printf(" new %d ", i);
    if( rc ) printf("rc %d", rc); else value(p);
    printf("\n");
  }
}

static const char *zPolicy = "OOAAA";
static const char *zSkip = "-";
static int nCall = 0;

static int xFilter(void *pCtx, const char *zTab){
  const char *z = zSkip;
  int n = (int)strlen(zTab);
  (void)pCtx;
  printf("filter %s\n", zTab);
  while( *z ){
    if( strncmp(z, zTab, n)==0 && (z[n]==0 || z[n]==',') ) return 0;
    z = strchr(z, ',');
    if( !z ) break;
    z++;
  }
  return 1;
}

static int xFilterIter(void *pCtx, sqlite3_changeset_iter *p){
  const char *zTab; int nCol, op, bInd;
  (void)pCtx;
  sqlite3changeset_op(p, &zTab, &nCol, &op, &bInd);
  nCall++;
  printf("filter3 %s %d\n", zTab, op);
  if( zSkip[0]=='#' ) return (nCall % atoi(&zSkip[1]))!=0;
  return 1;
}

static int xConflict(void *pCtx, int eConflict, sqlite3_changeset_iter *p){
  char c = zPolicy[eConflict-1];
  (void)pCtx;
  printf("conflict %d\n", eConflict);
  if( eConflict==SQLITE_CHANGESET_FOREIGN_KEY ){
    int n = -1;
    int rc = sqlite3changeset_fk_conflicts(p, &n);
    printf(" fk %d %d\n", rc, n);
  }else{
    const char *zTab; int nCol, op, bInd, i;
    change(p);
    sqlite3changeset_op(p, &zTab, &nCol, &op, &bInd);
    printf(" row");
    for(i=0; i<nCol; i++){
      sqlite3_value *v = 0;
      int rc = sqlite3changeset_conflict(p, i, &v);
      printf(" ");
      if( rc ) printf("rc %d", rc); else value(v);
    }
    printf("\n");
  }
  return c=='R' ? SQLITE_CHANGESET_REPLACE :
         c=='A' ? SQLITE_CHANGESET_ABORT : SQLITE_CHANGESET_OMIT;
}

static const char *azAllow[10];

static int xTableFilter(void *pCtx, const char *zTab){
  const char *z = azAllow[(int)(intptr_t)pCtx];
  int n = (int)strlen(zTab);
  printf("tfilter %s\n", zTab);
  while( z && *z ){
    if( strncmp(z, zTab, n)==0 && (z[n]==0 || z[n]==',') ) return 1;
    z = strchr(z, ',');
    if( !z ) break;
    z++;
  }
  return 0;
}

static int dump_cb(void *pCtx, int n, char **az, char **azCol){
  int i;
  (void)pCtx; (void)azCol;
  for(i=0; i<n; i++) printf("%s%s", i ? "|" : "row ", az[i] ? az[i] : "NULL");
  printf("\n");
  return 0;
}

static sqlite3 *openDb(const char *zSql){
  sqlite3 *db;
  sqlite3_open(":memory:", &db);
  if( strcmp(zSql, "-") ){
    int rc = sqlite3_exec(db, zSql, 0, 0, 0);
    if( rc ){ printf("setup rc %d %s\n", rc, sqlite3_errmsg(db)); exit(0); }
  }
  return db;
}

static void outBuf(int rc, int n, void *p){
  if( rc ){ printf("rc %d\n", rc); return; }
  printf("out ");
  hexout((unsigned char*)p, n);
  printf("\n");
  sqlite3_free(p);
}

int main(int argc, char **argv){
  int chunk, rc = SQLITE_OK;
  const char *zOp;
  if( argc<3 ) return 2;
  zOp = argv[1];
  if( strcmp(zOp, "build") && strcmp(zOp, "session") ){
    chunk = atoi(argv[2]);
    sqlite3session_config(SQLITE_SESSION_CONFIG_STRMSIZE, &chunk);
  }

  if( strcmp(zOp, "iter")==0 && argc==6 ){
    int nRead = atoi(argv[3]);
    int flags = atoi(argv[4]);
    Blob b = unhex(argv[5], nRead);
    sqlite3_changeset_iter *pIter;
    if( nRead==0 ){
      rc = sqlite3changeset_start_v2(&pIter, b.n, b.a, flags);
    }else{
      rc = sqlite3changeset_start_v2_strm(&pIter, xInput, &b, flags);
    }
    if( rc ){ printf("rc %d\n", rc); return 0; }
    while( SQLITE_ROW==(rc = sqlite3changeset_next(pIter)) ){
      change(pIter);
    }
    printf("next %d\n", rc);
    printf("finalize %d\n", sqlite3changeset_finalize(pIter));
  }else if( strcmp(zOp, "invert")==0 && argc==5 ){
    Blob b = unhex(argv[4], atoi(argv[3]));
    rc = sqlite3changeset_invert_strm(xInput, &b, xOutput, 0);
    printf("rc %d\n", rc);
  }else if( strcmp(zOp, "rebase")==0 && argc==6 ){
    sqlite3_rebaser *pR;
    Blob r = unhex(argv[4], 0);
    Blob b = unhex(argv[5], atoi(argv[3]));
    sqlite3rebaser_create(&pR);
    rc = sqlite3rebaser_configure(pR, r.n, r.a);
    printf("configure %d\n", rc);
    if( rc==SQLITE_OK ){
      rc = sqlite3rebaser_rebase_strm(pR, xInput, &b, xOutput, 0);
      printf("rc %d\n", rc);
    }
  }else if( strcmp(zOp, "group")==0 && argc>=6 ){
    sqlite3_changegroup *pG;
    int nRead = atoi(argv[3]);
    int cfg = atoi(argv[4]);
    int i;
    sqlite3 *db = 0;
    sqlite3changegroup_new(&pG);
    rc = sqlite3changegroup_config(pG, SQLITE_CHANGEGROUP_CONFIG_PATCHSET, &cfg);
    printf("config %d %d\n", rc, cfg);
    if( strcmp(argv[5], "-") ){
      db = openDb(argv[5]);
      printf("schema %d\n", sqlite3changegroup_schema(pG, db, "main"));
    }
    for(i=6; i<argc; i++){
      if( argv[i][0]=='+' ){
        Blob b = unhex(&argv[i][1], 0);
        sqlite3_changeset_iter *pIter;
        int k = 0;
        sqlite3changeset_start(&pIter, b.n, b.a);
        rc = sqlite3changegroup_add_change(pG, pIter);
        printf("add_change before next %d\n", rc);
        while( SQLITE_ROW==sqlite3changeset_next(pIter) ){
          if( (k++)%2==0 ){
            rc = sqlite3changegroup_add_change(pG, pIter);
            printf("add_change %d\n", rc);
          }
        }
        sqlite3changeset_finalize(pIter);
      }else if( nRead==0 ){
        Blob b = unhex(argv[i], 0);
        rc = sqlite3changegroup_add(pG, b.n, b.a);
        printf("add %d\n", rc);
      }else{
        Blob b = unhex(argv[i], nRead);
        rc = sqlite3changegroup_add_strm(pG, xInput, &b);
        printf("add %d\n", rc);
      }
    }
    cfg = -1;
    sqlite3changegroup_config(pG, SQLITE_CHANGEGROUP_CONFIG_PATCHSET, &cfg);
    printf("patchset %d\n", cfg);
    rc = sqlite3changegroup_output_strm(pG, xOutput, 0);
    printf("rc %d\n", rc);
    sqlite3changegroup_delete(pG);
  }else if( strcmp(zOp, "build")==0 && argc>=5 ){
    sqlite3_changegroup *pG;
    int cfg = atoi(argv[2]);
    int i;
    sqlite3 *db = 0;
    void *pOut; int nOut;
    sqlite3changegroup_new(&pG);
    sqlite3changegroup_config(pG, SQLITE_CHANGEGROUP_CONFIG_PATCHSET, &cfg);
    if( strcmp(argv[3], "-") ){
      db = openDb(argv[3]);
      printf("schema %d\n", sqlite3changegroup_schema(pG, db, "main"));
    }
    if( strcmp(argv[4], "-") ){
      Blob b = unhex(argv[4], 0);
      printf("add %d\n", sqlite3changegroup_add(pG, b.n, b.a));
    }
    for(i=5; i<argc; i++){
      char *z = argv[i];
      char *zErr = 0;
      char *f[5] = {0,0,0,0,0};
      int nf = 0;
      char *c = z;
      f[nf++] = c;
      while( nf<5 && (c = strchr(c, ':'))!=0 ){ *c++ = 0; f[nf++] = c; }
      if( strcmp(f[0], "begin")==0 ){
        rc = sqlite3changegroup_change_begin(pG, atoi(f[1]), f[2], atoi(f[3]), &zErr);
      }else if( strcmp(f[0], "int")==0 ){
        rc = sqlite3changegroup_change_int64(pG, atoi(f[1]), atoi(f[2]), atoll(f[3]));
      }else if( strcmp(f[0], "null")==0 ){
        rc = sqlite3changegroup_change_null(pG, atoi(f[1]), atoi(f[2]));
      }else if( strcmp(f[0], "real")==0 ){
        rc = sqlite3changegroup_change_double(pG, atoi(f[1]), atoi(f[2]), atof(f[3]));
      }else if( strcmp(f[0], "text")==0 ){
        rc = sqlite3changegroup_change_text(pG, atoi(f[1]), atoi(f[2]), f[3], -1);
      }else if( strcmp(f[0], "blob")==0 ){
        Blob b = unhex(f[3], 0);
        rc = sqlite3changegroup_change_blob(pG, atoi(f[1]), atoi(f[2]), b.a, b.n);
      }else{
        rc = sqlite3changegroup_change_finish(pG, atoi(f[1]), &zErr);
      }
      printf("%s %d%s%s\n", f[0], rc, zErr ? " " : "", zErr ? zErr : "");
      sqlite3_free(zErr);
    }
    rc = sqlite3changegroup_output(pG, &nOut, &pOut);
    outBuf(rc, nOut, pOut);
    sqlite3changegroup_delete(pG);
  }else if( strcmp(zOp, "session")==0 ){
    sqlite3 *db;
    sqlite3_session *ap[10];
    int i;
    memset(ap, 0, sizeof(ap));
    sqlite3_open(":memory:", &db);
    for(i=2; i<argc; i++){
      char *z = argv[i];
      char *zArg = strchr(z, ':');
      int n = 0;
      char *zRest = 0;
      if( zArg ){ *zArg++ = 0; n = atoi(zArg); zRest = strchr(zArg, ':'); }
      if( zRest ) zRest++;
      if( strcmp(z, "sql")==0 ){
        char *zErr = 0;
        rc = sqlite3_exec(db, zArg, 0, 0, &zErr);
        printf("sql %d\n", rc);
        sqlite3_free(zErr);
      }else if( strcmp(z, "create")==0 ){
        rc = sqlite3session_create(db, zRest ? zRest : "main", &ap[n]);
        printf("create %d\n", rc);
      }else if( strcmp(z, "attach")==0 ){
        rc = sqlite3session_attach(ap[n], strcmp(zRest, "*") ? zRest : 0);
        printf("attach %d\n", rc);
      }else if( strcmp(z, "filter")==0 ){
        azAllow[n] = zRest;
        sqlite3session_table_filter(ap[n], xTableFilter, (void*)(intptr_t)n);
      }else if( strcmp(z, "enable")==0 ){
        printf("enable %d\n", sqlite3session_enable(ap[n], atoi(zRest)));
      }else if( strcmp(z, "indirect")==0 ){
        printf("indirect %d\n", sqlite3session_indirect(ap[n], atoi(zRest)));
      }else if( strcmp(z, "size")==0 || strcmp(z, "rowid")==0 ){
        int v = atoi(zRest);
        rc = sqlite3session_object_config(ap[n],
            z[0]=='s' ? SQLITE_SESSION_OBJCONFIG_SIZE : SQLITE_SESSION_OBJCONFIG_ROWID, &v);
        printf("%s %d %d\n", z, rc, v);
      }else if( strcmp(z, "cs")==0 ){
        void *p; int np;
        rc = sqlite3session_changeset(ap[n], &np, &p);
        printf("changeset %d ", rc); hexout(p, np); printf("\n");
        sqlite3_free(p);
        rc = sqlite3session_patchset(ap[n], &np, &p);
        printf("patchset %d ", rc); hexout(p, np); printf("\n");
        sqlite3_free(p);
        printf("isempty %d\n", sqlite3session_isempty(ap[n]));
        printf("changeset_size %lld\n", sqlite3session_changeset_size(ap[n]));
      }else if( strcmp(z, "diff")==0 ){
        char *zTab = strchr(zRest, ':');
        char *zErr = 0;
        *zTab++ = 0;
        rc = sqlite3session_diff(ap[n], zRest, zTab, &zErr);
        printf("diff %d%s%s\n", rc, zErr ? " " : "", zErr ? zErr : "");
        sqlite3_free(zErr);
      }else if( strcmp(z, "delete")==0 ){
        sqlite3session_delete(ap[n]);
        ap[n] = 0;
      }
    }
  }else if( strcmp(zOp, "apply")==0 && argc==11 ){
    int nRead = atoi(argv[3]);
    int flags = atoi(argv[4]);
    sqlite3 *db = openDb(argv[5]);
    Blob b = unhex(argv[6], nRead);
    void *pRebase = 0; int nRebase = 0;
    int bV3 = atoi(argv[10]);
    zPolicy = argv[8];
    zSkip = argv[9];
    if( nRead==0 ){
      if( bV3 ){
        rc = sqlite3changeset_apply_v3(db, b.n, b.a, xFilterIter, xConflict, 0,
                                       &pRebase, &nRebase, flags);
      }else{
        rc = sqlite3changeset_apply_v2(db, b.n, b.a, xFilter, xConflict, 0,
                                       &pRebase, &nRebase, flags);
      }
    }else{
      if( bV3 ){
        rc = sqlite3changeset_apply_v3_strm(db, xInput, &b, xFilterIter,
                                            xConflict, 0, &pRebase, &nRebase, flags);
      }else{
        rc = sqlite3changeset_apply_v2_strm(db, xInput, &b, xFilter,
                                            xConflict, 0, &pRebase, &nRebase, flags);
      }
    }
    printf("rc %d\n", rc);
    if( rc==SQLITE_OK ){
      printf("rebase ");
      hexout((unsigned char*)pRebase, nRebase);
      printf("\n");
    }
    sqlite3_free(pRebase);
    rc = sqlite3_exec(db, argv[7], dump_cb, 0, 0);
    printf("dump %d\n", rc);
  }else{
    return 2;
  }
  return 0;
}
