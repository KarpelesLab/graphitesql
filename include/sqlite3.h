/*
** Subset of the sqlite3 C API implemented by graphitesql's `capi` feature (ROADMAP D7).
** Declarations match the official sqlite3.h so existing consumers compile
** unchanged for the covered surface. See src/lib.rs for the authoritative list.
*/
#ifndef GRAPHITESQL_SQLITE3_H
#define GRAPHITESQL_SQLITE3_H
#ifdef __cplusplus
extern "C" {
#endif

typedef struct sqlite3 sqlite3;
typedef struct sqlite3_stmt sqlite3_stmt;
typedef long long int sqlite3_int64;
typedef unsigned long long int sqlite3_uint64;

/* Result codes */
#define SQLITE_OK      0
#define SQLITE_ERROR   1
#define SQLITE_ABORT   4
#define SQLITE_BUSY    5
#define SQLITE_LOCKED  6
#define SQLITE_READONLY 8
#define SQLITE_LOCKED_SHAREDCACHE (SQLITE_LOCKED | (1<<8))
#define SQLITE_INTERRUPT  9
#define SQLITE_IOERR     10
#define SQLITE_CORRUPT   11
#define SQLITE_FULL      13
#define SQLITE_CANTOPEN  14
#define SQLITE_TOOBIG    18
#define SQLITE_CONSTRAINT 19
#define SQLITE_MISMATCH  20
#define SQLITE_AUTH      23
#define SQLITE_NOTADB    26
#define SQLITE_ABORT_ROLLBACK        (SQLITE_ABORT | (2<<8))
#define SQLITE_BUSY_RECOVERY         (SQLITE_BUSY | (1<<8))
#define SQLITE_BUSY_SNAPSHOT         (SQLITE_BUSY | (2<<8))
#define SQLITE_BUSY_TIMEOUT          (SQLITE_BUSY | (3<<8))
#define SQLITE_READONLY_RECOVERY     (SQLITE_READONLY | (1<<8))
#define SQLITE_READONLY_CANTLOCK     (SQLITE_READONLY | (2<<8))
#define SQLITE_READONLY_ROLLBACK     (SQLITE_READONLY | (3<<8))
#define SQLITE_READONLY_DBMOVED      (SQLITE_READONLY | (4<<8))
#define SQLITE_READONLY_CANTINIT     (SQLITE_READONLY | (5<<8))
#define SQLITE_READONLY_DIRECTORY    (SQLITE_READONLY | (6<<8))
#define SQLITE_CONSTRAINT_CHECK      (SQLITE_CONSTRAINT | (1<<8))
#define SQLITE_CONSTRAINT_FOREIGNKEY (SQLITE_CONSTRAINT | (3<<8))
#define SQLITE_CONSTRAINT_NOTNULL    (SQLITE_CONSTRAINT | (5<<8))
#define SQLITE_CONSTRAINT_PRIMARYKEY (SQLITE_CONSTRAINT | (6<<8))
#define SQLITE_CONSTRAINT_TRIGGER    (SQLITE_CONSTRAINT | (7<<8))
#define SQLITE_CONSTRAINT_UNIQUE     (SQLITE_CONSTRAINT | (8<<8))
#define SQLITE_CONSTRAINT_ROWID      (SQLITE_CONSTRAINT | (10<<8))
#define SQLITE_CONSTRAINT_DATATYPE   (SQLITE_CONSTRAINT | (12<<8))
#define SQLITE_NOMEM   7
#define SQLITE_RANGE  25
#define SQLITE_ROW   100
#define SQLITE_DONE  101

/* Fundamental datatypes */
#define SQLITE_INTEGER 1
#define SQLITE_FLOAT   2
#define SQLITE_TEXT    3
#define SQLITE_BLOB    4
#define SQLITE_NULL    5

/* Text encodings */
#define SQLITE_UTF8 1
#define SQLITE_UTF16LE 2
#define SQLITE_UTF16BE 3
#define SQLITE_UTF16 4
#define SQLITE_ANY 5
#define SQLITE_UTF16_ALIGNED 8

/* sqlite3_open_v2 flags (subset) */
#define SQLITE_OPEN_READONLY 0x00000001
#define SQLITE_OPEN_READWRITE 0x00000002
#define SQLITE_OPEN_CREATE 0x00000004
#define SQLITE_OPEN_URI 0x00000040
#define SQLITE_OPEN_MEMORY 0x00000080
#define SQLITE_OPEN_NOMUTEX 0x00008000
#define SQLITE_OPEN_FULLMUTEX 0x00010000
#define SQLITE_OPEN_SHAREDCACHE 0x00020000
#define SQLITE_OPEN_PRIVATECACHE 0x00040000
#define SQLITE_OPEN_NOFOLLOW 0x01000000
#define SQLITE_OPEN_EXRESCODE 0x02000000

/* Transaction states (sqlite3_txn_state) */
#define SQLITE_TXN_NONE  0
#define SQLITE_TXN_READ  1
#define SQLITE_TXN_WRITE 2

/* Run-time limit categories (sqlite3_limit) */
#define SQLITE_LIMIT_LENGTH               0
#define SQLITE_LIMIT_SQL_LENGTH           1
#define SQLITE_LIMIT_COLUMN               2
#define SQLITE_LIMIT_EXPR_DEPTH           3
#define SQLITE_LIMIT_COMPOUND_SELECT      4
#define SQLITE_LIMIT_VDBE_OP              5
#define SQLITE_LIMIT_FUNCTION_ARG         6
#define SQLITE_LIMIT_ATTACHED             7
#define SQLITE_LIMIT_LIKE_PATTERN_LENGTH  8
#define SQLITE_LIMIT_VARIABLE_NUMBER      9
#define SQLITE_LIMIT_TRIGGER_DEPTH       10
#define SQLITE_LIMIT_WORKER_THREADS      11
#define SQLITE_LIMIT_PARSER_DEPTH        12
#define SQLITE_LIMIT_SCHEMA              13
#define SQLITE_LIMIT_TRIGGER_STEPS       14
#define SQLITE_LIMIT_CTES                15

#define SQLITE_VERSION        "3.55.0"
#define SQLITE_VERSION_NUMBER 3055000
#define SQLITE_SOURCE_ID      "2026-12-07 14:18:39 c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985"

/* sqlite3_db_config options */
#define SQLITE_DBCONFIG_MAINDBNAME            1000
#define SQLITE_DBCONFIG_LOOKASIDE             1001
#define SQLITE_DBCONFIG_ENABLE_FKEY           1002
#define SQLITE_DBCONFIG_ENABLE_TRIGGER        1003
#define SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER 1004
#define SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION 1005
#define SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE      1006
#define SQLITE_DBCONFIG_ENABLE_QPSG           1007
#define SQLITE_DBCONFIG_TRIGGER_EQP           1008
#define SQLITE_DBCONFIG_RESET_DATABASE        1009
#define SQLITE_DBCONFIG_DEFENSIVE             1010
#define SQLITE_DBCONFIG_WRITABLE_SCHEMA       1011
#define SQLITE_DBCONFIG_LEGACY_ALTER_TABLE    1012
#define SQLITE_DBCONFIG_DQS_DML               1013
#define SQLITE_DBCONFIG_DQS_DDL               1014
#define SQLITE_DBCONFIG_ENABLE_VIEW           1015
#define SQLITE_DBCONFIG_LEGACY_FILE_FORMAT    1016
#define SQLITE_DBCONFIG_TRUSTED_SCHEMA        1017
#define SQLITE_DBCONFIG_STMT_SCANSTATUS       1018
#define SQLITE_DBCONFIG_REVERSE_SCANORDER     1019
#define SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE  1020
#define SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE   1021
#define SQLITE_DBCONFIG_ENABLE_COMMENTS       1022
#define SQLITE_DBCONFIG_FP_DIGITS             1023
#define SQLITE_DBCONFIG_VDBE_TRACE            1024
#define SQLITE_DBCONFIG_MAX                   1024

/* sqlite3_serialize / sqlite3_deserialize flags */
#define SQLITE_SERIALIZE_NOCOPY        0x001
#define SQLITE_DESERIALIZE_FREEONCLOSE 1
#define SQLITE_DESERIALIZE_RESIZEABLE  2
#define SQLITE_DESERIALIZE_READONLY    4

/* sqlite3_result_str flags */
#define SQLITE_COPY   0
#define SQLITE_XFER   1
#define SQLITE_FINISH 2

/* Additional result codes */
#define SQLITE_MISUSE 21
#define SQLITE_EMPTY  16

/* bind_text/blob destructor sentinels */
#define SQLITE_STATIC      ((void(*)(void*))0)
#define SQLITE_TRANSIENT   ((void(*)(void*))-1)

const char *sqlite3_libversion(void);
int sqlite3_libversion_number(void);
const char *sqlite3_sourceid(void);
int sqlite3_threadsafe(void);
int sqlite3_initialize(void);
int sqlite3_shutdown(void);
int sqlite3_os_init(void);
int sqlite3_os_end(void);

int sqlite3_stricmp(const char *, const char *);
int sqlite3_strnicmp(const char *, const char *, int);
int sqlite3_strlike(const char *zGlob, const char *zStr, unsigned int cEsc);
int sqlite3_strglob(const char *zGlob, const char *zStr);

int sqlite3_open(const char *filename, sqlite3 **ppDb);
int sqlite3_open_v2(const char *filename, sqlite3 **ppDb, int flags, const char *zVfs);
int sqlite3_close(sqlite3 *db);
int sqlite3_close_v2(sqlite3 *db);

int sqlite3_exec(sqlite3 *db, const char *sql,
                 int (*callback)(void *, int, char **, char **),
                 void *arg, char **errmsg);

const char *sqlite3_errmsg(sqlite3 *db);
int sqlite3_errcode(sqlite3 *db);
int sqlite3_extended_errcode(sqlite3 *db);
int sqlite3_error_offset(sqlite3 *db);
const char *sqlite3_errstr(int rc);
int sqlite3_changes(sqlite3 *db);
sqlite3_int64 sqlite3_changes64(sqlite3 *db);
int sqlite3_total_changes(sqlite3 *db);
sqlite3_int64 sqlite3_total_changes64(sqlite3 *db);
sqlite3_int64 sqlite3_last_insert_rowid(sqlite3 *db);
void sqlite3_set_last_insert_rowid(sqlite3 *db, sqlite3_int64 rowid);
int sqlite3_get_autocommit(sqlite3 *db);
int sqlite3_busy_timeout(sqlite3 *db, int ms);
void sqlite3_interrupt(sqlite3 *db);

int sqlite3_prepare(sqlite3 *db, const char *sql, int nByte,
                    sqlite3_stmt **ppStmt, const char **pzTail);
int sqlite3_prepare_v2(sqlite3 *db, const char *sql, int nByte,
                       sqlite3_stmt **ppStmt, const char **pzTail);
int sqlite3_prepare_v3(sqlite3 *db, const char *sql, int nByte, unsigned int prepFlags,
                       sqlite3_stmt **ppStmt, const char **pzTail);
sqlite3 *sqlite3_db_handle(sqlite3_stmt *stmt);
const char *sqlite3_sql(sqlite3_stmt *stmt);
int sqlite3_step(sqlite3_stmt *stmt);
int sqlite3_reset(sqlite3_stmt *stmt);
int sqlite3_clear_bindings(sqlite3_stmt *stmt);
int sqlite3_finalize(sqlite3_stmt *stmt);

int sqlite3_bind_int(sqlite3_stmt *stmt, int idx, int v);
int sqlite3_bind_int64(sqlite3_stmt *stmt, int idx, sqlite3_int64 v);
int sqlite3_bind_double(sqlite3_stmt *stmt, int idx, double v);
int sqlite3_bind_null(sqlite3_stmt *stmt, int idx);
int sqlite3_bind_zeroblob(sqlite3_stmt *stmt, int idx, int n);
int sqlite3_bind_zeroblob64(sqlite3_stmt *stmt, int idx, sqlite3_uint64 n);
int sqlite3_bind_text(sqlite3_stmt *stmt, int idx, const char *text, int nByte, void(*d)(void*));
int sqlite3_bind_text64(sqlite3_stmt *stmt, int idx, const char *text, sqlite3_uint64 nByte,
    void(*d)(void*), unsigned char encoding);
int sqlite3_bind_blob(sqlite3_stmt *stmt, int idx, const void *data, int nByte, void(*d)(void*));
int sqlite3_bind_blob64(sqlite3_stmt *stmt, int idx, const void *data, sqlite3_uint64 nByte,
    void(*d)(void*));

/* The CARRAY table-valued function (SQLITE_ENABLE_CARRAY): bind an array to
** the parameter of a one-argument carray(?). The elements are copied when
** bound; xDestroy(pDestroy) runs when the binding is released. */
#define SQLITE_CARRAY_INT32     0    /* Data is 32-bit signed integers */
#define SQLITE_CARRAY_INT64     1    /* Data is 64-bit signed integers */
#define SQLITE_CARRAY_DOUBLE    2    /* Data is doubles */
#define SQLITE_CARRAY_TEXT      3    /* Data is char* */
#define SQLITE_CARRAY_BLOB      4    /* Data is struct iovec */
int sqlite3_carray_bind(sqlite3_stmt *pStmt, int i, void *aData, int nData, int mFlags,
    void (*xDel)(void*));
int sqlite3_carray_bind_v2(sqlite3_stmt *pStmt, int i, void *aData, int nData, int mFlags,
    void (*xDel)(void*), void *pDel);

int sqlite3_bind_parameter_count(sqlite3_stmt *stmt);
const char *sqlite3_bind_parameter_name(sqlite3_stmt *stmt, int idx);
int sqlite3_bind_parameter_index(sqlite3_stmt *stmt, const char *name);

int sqlite3_column_count(sqlite3_stmt *stmt);
int sqlite3_data_count(sqlite3_stmt *stmt);
const char *sqlite3_column_name(sqlite3_stmt *stmt, int col);
const char *sqlite3_column_decltype(sqlite3_stmt *stmt, int col);
int sqlite3_column_type(sqlite3_stmt *stmt, int col);
int sqlite3_column_int(sqlite3_stmt *stmt, int col);
sqlite3_int64 sqlite3_column_int64(sqlite3_stmt *stmt, int col);
double sqlite3_column_double(sqlite3_stmt *stmt, int col);
const unsigned char *sqlite3_column_text(sqlite3_stmt *stmt, int col);
const void *sqlite3_column_blob(sqlite3_stmt *stmt, int col);
int sqlite3_column_bytes(sqlite3_stmt *stmt, int col);

/* User-defined scalar functions */
typedef struct sqlite3_context sqlite3_context;
typedef struct sqlite3_value sqlite3_value;

int sqlite3_create_function(sqlite3 *db, const char *zName, int nArg, int eTextRep,
    void *pApp,
    void (*xFunc)(sqlite3_context *, int, sqlite3_value **),
    void (*xStep)(sqlite3_context *, int, sqlite3_value **),
    void (*xFinal)(sqlite3_context *));

void *sqlite3_user_data(sqlite3_context *ctx);
void *sqlite3_aggregate_context(sqlite3_context *ctx, int nBytes);

int sqlite3_create_window_function(sqlite3 *db, const char *zName, int nArg, int eTextRep,
    void *pApp,
    void (*xStep)(sqlite3_context *, int, sqlite3_value **),
    void (*xFinal)(sqlite3_context *),
    void (*xValue)(sqlite3_context *),
    void (*xInverse)(sqlite3_context *, int, sqlite3_value **),
    void (*xDestroy)(void *));

/* Custom collating sequences */
int sqlite3_create_collation(sqlite3 *db, const char *zName, int eTextRep, void *pArg,
    int (*xCompare)(void *, int, const void *, int, const void *));
int sqlite3_create_collation_v2(sqlite3 *db, const char *zName, int eTextRep, void *pArg,
    int (*xCompare)(void *, int, const void *, int, const void *),
    void (*xDestroy)(void *));
int sqlite3_create_collation16(sqlite3 *db, const void *zName, int eTextRep, void *pArg,
    int (*xCompare)(void *, int, const void *, int, const void *));
int sqlite3_collation_needed(sqlite3 *db, void *pArg,
    void (*xCollNeeded)(void *, sqlite3 *, int eTextRep, const char *));
int sqlite3_collation_needed16(sqlite3 *db, void *pArg,
    void (*xCollNeeded16)(void *, sqlite3 *, int eTextRep, const void *));

int sqlite3_value_type(sqlite3_value *v);
int sqlite3_value_int(sqlite3_value *v);
sqlite3_int64 sqlite3_value_int64(sqlite3_value *v);
double sqlite3_value_double(sqlite3_value *v);
int sqlite3_value_bytes(sqlite3_value *v);
int sqlite3_value_numeric_type(sqlite3_value *v);
const unsigned char *sqlite3_value_text(sqlite3_value *v);
const void *sqlite3_value_blob(sqlite3_value *v);

void sqlite3_result_null(sqlite3_context *ctx);
void sqlite3_result_zeroblob(sqlite3_context *ctx, int n);
int sqlite3_result_zeroblob64(sqlite3_context *ctx, sqlite3_uint64 n);
void sqlite3_result_int(sqlite3_context *ctx, int v);
void sqlite3_result_int64(sqlite3_context *ctx, sqlite3_int64 v);
void sqlite3_result_double(sqlite3_context *ctx, double v);
void sqlite3_result_text(sqlite3_context *ctx, const char *text, int nByte, void(*d)(void*));
void sqlite3_result_text64(sqlite3_context *ctx, const char *text, sqlite3_uint64 nByte,
    void(*d)(void*), unsigned char encoding);
void sqlite3_result_blob(sqlite3_context *ctx, const void *data, int nByte, void(*d)(void*));
void sqlite3_result_blob64(sqlite3_context *ctx, const void *data, sqlite3_uint64 nByte,
    void(*d)(void*));
void sqlite3_result_error(sqlite3_context *ctx, const char *msg, int nByte);
void sqlite3_result_error_toobig(sqlite3_context *ctx);
void sqlite3_result_error_nomem(sqlite3_context *ctx);
void sqlite3_result_error_code(sqlite3_context *ctx, int errCode);

/* UTF-16 entry points (native byte order; nByte args are in bytes) */
int sqlite3_open16(const void *zFilename, sqlite3 **ppDb);
int sqlite3_prepare16(sqlite3 *db, const void *zSql, int nByte,
                      sqlite3_stmt **ppStmt, const void **pzTail);
int sqlite3_prepare16_v2(sqlite3 *db, const void *zSql, int nByte,
                         sqlite3_stmt **ppStmt, const void **pzTail);
int sqlite3_prepare16_v3(sqlite3 *db, const void *zSql, int nByte, unsigned int prepFlags,
                         sqlite3_stmt **ppStmt, const void **pzTail);
int sqlite3_complete16(const void *zSql);
int sqlite3_bind_text16(sqlite3_stmt *stmt, int idx, const void *text, int nByte, void(*d)(void*));
const void *sqlite3_column_text16(sqlite3_stmt *stmt, int col);
int sqlite3_column_bytes16(sqlite3_stmt *stmt, int col);
const void *sqlite3_errmsg16(sqlite3 *db);

/* Data-change notification hook */
#define SQLITE_DELETE 9
#define SQLITE_INSERT 18
#define SQLITE_UPDATE 23
void *sqlite3_update_hook(sqlite3 *db,
    void (*xCallback)(void *, int op, char const *zDb, char const *zTable, sqlite3_int64 rowid),
    void *pArg);
void *sqlite3_commit_hook(sqlite3 *db, int (*xCallback)(void *), void *pArg);
void *sqlite3_rollback_hook(sqlite3 *db, void (*xCallback)(void *), void *pArg);

/* Authorizer: return codes and action codes (sqlite3.h values; the
** callback sees every action, per-column SQLITE_READ and SQLITE_UPDATE and
** per-call SQLITE_FUNCTION included). */
#define SQLITE_DENY   1
#define SQLITE_IGNORE 2
#define SQLITE_CREATE_INDEX         1
#define SQLITE_CREATE_TABLE         2
#define SQLITE_CREATE_TEMP_INDEX    3
#define SQLITE_CREATE_TEMP_TABLE    4
#define SQLITE_CREATE_TEMP_TRIGGER  5
#define SQLITE_CREATE_TEMP_VIEW     6
#define SQLITE_CREATE_TRIGGER       7
#define SQLITE_CREATE_VIEW          8
#define SQLITE_DROP_INDEX          10
#define SQLITE_DROP_TABLE          11
#define SQLITE_DROP_TEMP_INDEX     12
#define SQLITE_DROP_TEMP_TABLE     13
#define SQLITE_DROP_TEMP_TRIGGER   14
#define SQLITE_DROP_TEMP_VIEW      15
#define SQLITE_DROP_TRIGGER        16
#define SQLITE_DROP_VIEW           17
#define SQLITE_PRAGMA              19
#define SQLITE_READ                20
#define SQLITE_SELECT              21
#define SQLITE_TRANSACTION         22
#define SQLITE_ATTACH              24
#define SQLITE_DETACH              25
#define SQLITE_ALTER_TABLE         26
#define SQLITE_REINDEX             27
#define SQLITE_ANALYZE             28
#define SQLITE_CREATE_VTABLE       29
#define SQLITE_DROP_VTABLE         30
#define SQLITE_FUNCTION            31
#define SQLITE_SAVEPOINT           32
#define SQLITE_COPY                 0
#define SQLITE_RECURSIVE           33
/* (Earlier graphitesql names of SQLITE_READ / SQLITE_SELECT.) */
#define SQLITE_READ_ACTION         SQLITE_READ
#define SQLITE_SELECT_ACTION       SQLITE_SELECT
int sqlite3_set_authorizer(sqlite3 *db,
    int (*xAuth)(void *, int, const char *, const char *, const char *, const char *),
    void *pUserData);

/* Online backup (whole-image copy) */
typedef struct sqlite3_backup sqlite3_backup;
sqlite3_backup *sqlite3_backup_init(sqlite3 *pDest, const char *zDestName,
                                    sqlite3 *pSource, const char *zSourceName);
int sqlite3_backup_step(sqlite3_backup *p, int nPage);
int sqlite3_backup_finish(sqlite3_backup *p);
int sqlite3_backup_remaining(sqlite3_backup *p);
int sqlite3_backup_pagecount(sqlite3_backup *p);

/* Incremental BLOB I/O (buffered) */
typedef struct sqlite3_blob sqlite3_blob;
int sqlite3_blob_open(sqlite3 *db, const char *zDb, const char *zTable, const char *zColumn,
                      sqlite3_int64 iRow, int flags, sqlite3_blob **ppBlob);
int sqlite3_blob_bytes(sqlite3_blob *blob);
int sqlite3_blob_read(sqlite3_blob *blob, void *z, int n, int iOffset);
int sqlite3_blob_write(sqlite3_blob *blob, const void *z, int n, int iOffset);
int sqlite3_blob_reopen(sqlite3_blob *blob, sqlite3_int64 iRow);
int sqlite3_blob_close(sqlite3_blob *blob);

int sqlite3_complete(const char *sql);
int sqlite3_stmt_readonly(sqlite3_stmt *stmt);
int sqlite3_stmt_isexplain(sqlite3_stmt *stmt);
char *sqlite3_expanded_sql(sqlite3_stmt *stmt);
sqlite3_stmt *sqlite3_next_stmt(sqlite3 *db, sqlite3_stmt *pStmt);

/* Connection introspection */
const char *sqlite3_db_filename(sqlite3 *db, const char *zDbName);
typedef const char *sqlite3_filename;
const char *sqlite3_uri_parameter(sqlite3_filename z, const char *zParam);
int sqlite3_uri_boolean(sqlite3_filename z, const char *zParam, int bDefault);
sqlite3_int64 sqlite3_uri_int64(sqlite3_filename, const char*, sqlite3_int64);
const char *sqlite3_uri_key(sqlite3_filename z, int N);
int sqlite3_db_readonly(sqlite3 *db, const char *zDbName);
int sqlite3_txn_state(sqlite3 *db, const char *zSchema);

/* sqlite3_value / bind / result extras */
sqlite3_value *sqlite3_column_value(sqlite3_stmt *stmt, int col);
int sqlite3_bind_value(sqlite3_stmt *stmt, int idx, const sqlite3_value *val);
sqlite3_value *sqlite3_value_dup(const sqlite3_value *val);
void sqlite3_value_free(sqlite3_value *val);
void sqlite3_result_value(sqlite3_context *ctx, const sqlite3_value *val);

/* Run-time limits (no enforcement: reports the SQLite default) */
int sqlite3_limit(sqlite3 *db, int id, int newVal);

/* Heap / memory accounting (this shim tracks none: all report 0) */
sqlite3_int64 sqlite3_soft_heap_limit64(sqlite3_int64 n);
sqlite3_int64 sqlite3_hard_heap_limit64(sqlite3_int64 n);
sqlite3_int64 sqlite3_memory_used(void);
sqlite3_int64 sqlite3_memory_highwater(int resetFlag);

/* Mutexes (single-threaded shim: no-ops) */
typedef struct sqlite3_mutex sqlite3_mutex;
sqlite3_mutex *sqlite3_mutex_alloc(int id);
void sqlite3_mutex_free(sqlite3_mutex *m);
void sqlite3_mutex_enter(sqlite3_mutex *m);
void sqlite3_mutex_leave(sqlite3_mutex *m);
int sqlite3_mutex_try(sqlite3_mutex *m);

/* Convenience wrapper: run SQL and return the whole result as a flat char** */
int sqlite3_get_table(sqlite3 *db, const char *zSql, char ***pazResult,
                      int *pnRow, int *pnColumn, char **pzErrMsg);
void sqlite3_free_table(char **result);

/* SQL keyword introspection */
int sqlite3_keyword_count(void);
int sqlite3_keyword_name(int i, const char **pzName, int *pnName);
int sqlite3_keyword_check(const char *zName, int nName);

void sqlite3_free(void *p);
void *sqlite3_malloc(int n);
void *sqlite3_malloc64(sqlite3_uint64 n);
void *sqlite3_realloc(void *p, int n);
void *sqlite3_realloc64(void *p, sqlite3_uint64 n);
sqlite3_uint64 sqlite3_msize(void *p);

sqlite3_int64 sqlite3_incomplete(const char *sql);

/* Dynamic strings (the printf-style appendf/vappendf are not provided) */
typedef struct sqlite3_str sqlite3_str;
sqlite3_str *sqlite3_str_new(sqlite3 *db);
char *sqlite3_str_finish(sqlite3_str *p);
void sqlite3_str_free(sqlite3_str *p);
void sqlite3_str_append(sqlite3_str *p, const char *zIn, int N);
void sqlite3_str_appendall(sqlite3_str *p, const char *zIn);
void sqlite3_str_appendchar(sqlite3_str *p, int N, char C);
void sqlite3_str_reset(sqlite3_str *p);
void sqlite3_str_truncate(sqlite3_str *p, int N);
int sqlite3_str_errcode(sqlite3_str *p);
int sqlite3_str_length(sqlite3_str *p);
char *sqlite3_str_value(sqlite3_str *p);
void sqlite3_result_str(sqlite3_context *ctx, sqlite3_str *p, int flags);

unsigned char *sqlite3_serialize(sqlite3 *db, const char *zSchema,
                                 sqlite3_int64 *piSize, unsigned int mFlags);
int sqlite3_deserialize(sqlite3 *db, const char *zSchema, unsigned char *pData,
                        sqlite3_int64 szDb, sqlite3_int64 szBuf, unsigned mFlags);

#if !defined(__APPLE__)
int sqlite3_db_config(sqlite3 *db, int op, ...);
#endif

#define SQLITE_SCANSTAT_NLOOP    0
#define SQLITE_SCANSTAT_NVISIT   1
#define SQLITE_SCANSTAT_EST      2
#define SQLITE_SCANSTAT_NAME     3
#define SQLITE_SCANSTAT_EXPLAIN  4
#define SQLITE_SCANSTAT_SELECTID 5
#define SQLITE_SCANSTAT_PARENTID 6
#define SQLITE_SCANSTAT_NCYCLE   7
#define SQLITE_SCANSTAT_COMPLEX  0x0001
int sqlite3_stmt_scanstatus(sqlite3_stmt *pStmt, int idx, int iScanStatusOp,
                            void *pOut);
int sqlite3_stmt_scanstatus_v2(sqlite3_stmt *pStmt, int idx, int iScanStatusOp,
                               int flags, void *pOut);
void sqlite3_stmt_scanstatus_reset(sqlite3_stmt *pStmt);

#ifdef __cplusplus
}
#endif
#endif /* GRAPHITESQL_SQLITE3_H */
