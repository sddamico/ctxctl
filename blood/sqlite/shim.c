/* SQLite's API in the types that a Blood `extern service` can pass: handles as integers, text as a
 * pointer and a length, and a result code from everything that can fail. */

#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#include "sqlite3.h"

#define DB(handle) ((sqlite3 *)(uintptr_t)(handle))
#define STMT(handle) ((sqlite3_stmt *)(uintptr_t)(handle))

/* If this fails, opening the file does too or its permissions are as they should be. */
static void make_private(const char *name) {
    struct stat file;
    if (stat(name, &file) == 0 && (file.st_mode & 0777) != 0600) chmod(name, 0600);
}

int32_t ctxctl_sqlite_open(const uint8_t *path, size_t len, uint64_t *out) {
    char *name = malloc(len + sizeof "-wal");
    if (!name) return SQLITE_NOMEM;
    memcpy(name, path, len);
    /* The log and its index stay when a connection closes. SQLite gives new ones the mode of the database. */
    static const char *const files[] = {"-wal", "-shm", ""};
    for (size_t i = 0; i < sizeof files / sizeof *files; i++) {
        strcpy(name + len, files[i]);
        make_private(name);
    }
    sqlite3 *db = NULL;
    int rc = sqlite3_open_v2(name, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_EXRESCODE, NULL);
    free(name);
    if (rc != SQLITE_OK) {
        sqlite3_close(db);
        db = NULL;
    }
    *out = (uint64_t)(uintptr_t)db;
    return rc;
}

int32_t ctxctl_sqlite_close(uint64_t db) { return sqlite3_close(DB(db)); }

/* Leaves the log alone when the last connection to the database closes. */
int32_t ctxctl_sqlite_keep_log(uint64_t db) {
    return sqlite3_db_config(DB(db), SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, 1, (int *)NULL);
}

uint64_t ctxctl_sqlite_log_bytes(uint64_t db) {
    sqlite3_file *log = NULL;
    sqlite3_int64 bytes = 0;
    if (sqlite3_file_control(DB(db), "main", SQLITE_FCNTL_JOURNAL_POINTER, &log) != SQLITE_OK) return 0;
    if (!log || !log->pMethods || log->pMethods->xFileSize(log, &bytes) != SQLITE_OK) return 0;
    return (uint64_t)bytes;
}

/* Leaves the log as it is, and holds up no other connection. */
int32_t ctxctl_sqlite_copy_log(uint64_t db) {
    return sqlite3_wal_checkpoint_v2(DB(db), NULL, SQLITE_CHECKPOINT_PASSIVE, NULL, NULL);
}

int32_t ctxctl_sqlite_empty_log(uint64_t db) {
    return sqlite3_wal_checkpoint_v2(DB(db), NULL, SQLITE_CHECKPOINT_TRUNCATE, NULL, NULL);
}

int32_t ctxctl_sqlite_busy_timeout(uint64_t db, int32_t ms) { return sqlite3_busy_timeout(DB(db), ms); }

/* Fails with SQLITE_MISUSE if `sql` holds more than one statement. */
int32_t ctxctl_sqlite_prepare(uint64_t db, const uint8_t *sql, size_t len, uint64_t *out) {
    *out = 0;
    if (len > INT32_MAX) return SQLITE_TOOBIG;
    sqlite3_stmt *stmt = NULL;
    const char *rest = NULL;
    int rc = sqlite3_prepare_v2(DB(db), (const char *)sql, (int)len, &stmt, &rest);
    if (rc == SQLITE_OK && (!stmt || rest != (const char *)sql + len)) rc = SQLITE_MISUSE;
    if (rc != SQLITE_OK) {
        sqlite3_finalize(stmt);
        stmt = NULL;
    }
    *out = (uint64_t)(uintptr_t)stmt;
    return rc;
}

/* Runs every statement in `sql` and drops their rows. */
int32_t ctxctl_sqlite_run_script(uint64_t db, const uint8_t *sql, size_t len) {
    const char *at = (const char *)sql, *end = at + len;
    if (len > INT32_MAX) return SQLITE_TOOBIG;
    while (at < end) {
        sqlite3_stmt *stmt = NULL;
        int rc = sqlite3_prepare_v2(DB(db), at, (int)(end - at), &stmt, &at);
        if (rc != SQLITE_OK) return rc;
        while ((rc = sqlite3_step(stmt)) == SQLITE_ROW) {}
        /* `stmt` is NULL for a comment or a space, and stepping that is a misuse. */
        if (stmt && (rc = sqlite3_finalize(stmt)) != SQLITE_OK) return rc;
    }
    return SQLITE_OK;
}

int32_t ctxctl_sqlite_bind_null(uint64_t stmt, int32_t index) { return sqlite3_bind_null(STMT(stmt), index); }

int32_t ctxctl_sqlite_bind_i64(uint64_t stmt, int32_t index, int64_t value) {
    return sqlite3_bind_int64(STMT(stmt), index, value);
}

int32_t ctxctl_sqlite_bind_text(uint64_t stmt, int32_t index, const uint8_t *text, size_t len) {
    /* A NULL pointer would bind NULL. */
    const char *start = len ? (const char *)text : "";
    return sqlite3_bind_text64(STMT(stmt), index, start, len, SQLITE_TRANSIENT, SQLITE_UTF8);
}

int32_t ctxctl_sqlite_step(uint64_t stmt) { return sqlite3_step(STMT(stmt)); }

int32_t ctxctl_sqlite_reset(uint64_t stmt) { return sqlite3_reset(STMT(stmt)); }

int32_t ctxctl_sqlite_finalize(uint64_t stmt) { return sqlite3_finalize(STMT(stmt)); }

int32_t ctxctl_sqlite_column_type(uint64_t stmt, int32_t column) { return sqlite3_column_type(STMT(stmt), column); }

int64_t ctxctl_sqlite_column_i64(uint64_t stmt, int32_t column) { return sqlite3_column_int64(STMT(stmt), column); }

/* The length of a column's text, which `column_text` then copies. */
uint64_t ctxctl_sqlite_column_len(uint64_t stmt, int32_t column) {
    sqlite3_column_text(STMT(stmt), column);
    return (uint64_t)sqlite3_column_bytes(STMT(stmt), column);
}

void ctxctl_sqlite_column_text(uint64_t stmt, int32_t column, uint8_t *out, size_t len) {
    const unsigned char *text = sqlite3_column_text(STMT(stmt), column);
    if (text && len) memcpy(out, text, len);
}

/* Copies as much of the message as fits, and returns how much that was. */
static uint64_t copy_message(const char *message, uint8_t *out, size_t len) {
    size_t size = strlen(message);
    if (size > len) size = len;
    memcpy(out, message, size);
    return size;
}

uint64_t ctxctl_sqlite_error(uint64_t db, uint8_t *out, size_t len) {
    return copy_message(sqlite3_errmsg(DB(db)), out, len);
}

uint64_t ctxctl_sqlite_statement_error(uint64_t stmt, uint8_t *out, size_t len) {
    return copy_message(sqlite3_errmsg(sqlite3_db_handle(STMT(stmt))), out, len);
}

uint64_t ctxctl_sqlite_describe(int32_t code, uint8_t *out, size_t len) {
    return copy_message(sqlite3_errstr(code), out, len);
}
