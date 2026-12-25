/* SPDX-FileCopyrightText: 2026 Dávid Sárosi */
/* SPDX-License-Identifier: MIT */

/*
 * libnucleus — the C driver for nucleus: the nucleus protocol (ncp,
 * DOCS.md section 10).  C99, no dependencies; POSIX sockets, and Winsock
 * on Windows.
 *
 *     nc_error err;
 *     nc_config cfg = nc_default_config();     // 127.0.0.1:20035, nucleus / nucleus
 *     nc_conn *db = nc_connect(&cfg, &err);
 *     if (!db) { fprintf(stderr, "%s (%s)\n", err.message, err.code); return 1; }
 *     nc_value params[] = { nc_int(1), nc_text("one") };
 *     nc_result *r = nc_query(db, "INSERT INTO t VALUES ($1, $2)", params, 2, &err);
 *     nc_result_free(r);
 *     nc_cursor *rows = nc_cursor_open(db, "SELECT id FROM t", NULL, 0, 0, &err);
 *     while (rows && nc_cursor_next(rows, &err) == 1)     // a large result,
 *         use(nc_value_at(nc_cursor_result(rows), 0, 0));  // as it arrives
 *     nc_cursor_close(rows);
 *     nc_close(db);
 *
 * A result belongs to the caller (nc_result_free); values read from it live
 * as long as the result.  One thread at a time per connection.
 */
#ifndef NUCLEUS_H
#define NUCLEUS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* This driver's version. */
#define NC_VERSION "0.1.2"
/* 2: registered types (uuid, modules' types) arrive in their binary form;
 * 3: smallint, integer, real, bytea, time, inet and cidr in theirs;
 * 4: the password is proved by SCRAM-SHA-256, never sent; 5: errors carry
 * a hint; 6: results stream, fetched in batches; 7: columnar results;
 * 8: a subject's key presented (nc_present_subject_key); 9: requests on a
 * collection's documents (nc_document); 10: waiting on a stream
 * (nc_wait_stream); 17: a running statement cancelled (nc_cancel; 11, 13 to
 * 16 are the servers' own). */
#define NC_PROTOCOL_VERSION 17
/* Rows a cursor asks the server for at a time. */
#define NC_DEFAULT_FETCH 1000
/* Rows a columnar batch holds when none is given. */
#define NC_DEFAULT_BATCH 65536
#define NC_DEFAULT_PORT 20035

/* Value and column types (the protocol's tags). */
typedef enum nc_type {
    NC_NULL = 0, /* for a column: unknown */
    NC_BOOL = 1,
    NC_INT = 2,
    NC_FLOAT = 3,
    NC_TEXT = 4,
    NC_NUMERIC = 5,
    NC_DATE = 6,
    NC_TIMESTAMP = 7,
    NC_TIMESTAMPTZ = 8,
    NC_INTERVAL = 9,
    NC_ARRAY = 10,
    NC_EXT = 11,  /* another registered type: its name and binary form */
    NC_SMALLINT = 12, /* as.integer */
    NC_INTEGER = 13,  /* as.integer */
    NC_REAL = 14,     /* as.real4 */
    NC_BYTEA = 15,    /* as.bytes */
    NC_TIME = 16,     /* as.time: µs since midnight */
    NC_CHAR = 17,     /* a column only: char(n); its values are NC_TEXT */
    NC_INET = 18,     /* as.net */
    NC_CIDR = 19,     /* as.net */
    NC_ENUM = 20,     /* a column only: an enum (nc_column_type_name); its values are NC_TEXT */
    NC_UUID = 100,  /* uuid (on the wire, NC_EXT named "uuid") */
    NC_VECTOR = 101, /* vector: float components (on the wire, NC_EXT named "vector") */
    NC_SPARSEVEC = 102, /* sparsevec: dimensions, non-zero components (on the wire, NC_EXT named "sparsevec") */
    NC_JSON = 103   /* json: its text, as.text (on the wire, NC_EXT named "json") */
} nc_type;

/* A uuid: its 16 bytes. */
typedef struct nc_uuid {
    uint8_t bytes[16];
} nc_uuid;

typedef struct nc_value nc_value;

/* A value. */
struct nc_value {
    nc_type type;
    union {
        int boolean;
        int64_t integer;        /* bigint, integer, smallint */
        double real;
        float real4;            /* real */
        struct { const uint8_t *ptr; size_t len; } bytes;      /* bytea */
        int64_t time;           /* µs since midnight (24:00:00 included) */
        struct { uint8_t family, bits; uint8_t addr[16]; } net; /* family 4 (addr[0..4]) or 6 */
        struct { const char *ptr; size_t len; } text;          /* NUL-terminated (text, json) */
        struct { uint64_t lo; int64_t hi; uint8_t scale; } numeric; /* (hi·2^64 + lo) × 10^-scale */
        int32_t date;           /* days since 2000-01-01 */
        int64_t timestamp;      /* µs since 2000-01-01 00:00 (UTC for timestamptz) */
        struct { int32_t months, days; int64_t micros; } interval;
        struct { const nc_value *items; size_t len; } array;
        nc_uuid uuid;
        struct { const float *ptr; size_t len; } vector; /* len components */
        /* dims dimensions; nnz non-zero components, positions from 0
         * ascending (the text form counts from 1: {1:0.5,4:2}/10) */
        struct { uint32_t dims; const uint32_t *indices; const float *values; size_t nnz; } sparse;
        struct { const char *type_name; const uint8_t *data; size_t len; } ext;
    } as;
};

typedef struct nc_error nc_error;
typedef struct nc_dialed nc_dialed;

typedef struct nc_config {
    const char *host; /* a name or address, or a path: the server's Unix socket */
    uint16_t port;
    const char *user;
    const char *password;
    const char *database;
    const char *client_name;
    /* TLS (a build with NC_WITH_OPENSSL; see nc_tls_supported): 1 to
     * encrypt, the server's certificate checked against the system's CA
     * certificates — or against tls_ca's (a PEM file; setting it implies
     * tls).  tls_no_verify = 1 skips the check: encrypted, but anyone can
     * pose as the server.  tls_cert and tls_key (PEM files) show the
     * server a client certificate: one naming the user logs it in without
     * a password, if the server accepts its CA. */
    int tls;
    const char *tls_ca;
    int tls_no_verify;
    const char *tls_cert;
    const char *tls_key;
    /* An OpenID Connect identity token to log in with instead of the
     * password: it names the user (OAUTHBEARER). */
    const char *token;
    /* A cluster (protocol version 12): more servers, "host:port,host:port"
     * ([v6]:port for IPv6), tried after host:port in turn; target which
     * to settle on — "primary" (NULL: the default), "any", "replica",
     * "prefer-replica"; load_balance = 1 shuffles them first (spreading
     * reads over replicas); failover_timeout_ms how long to look for a
     * server again after a failover (0: 30 000).  With hosts set, outside
     * a transaction block, a statement a former primary refused (25006)
     * or whose connection failed before it was sent runs again on the
     * server found anew; one whose connection died while it ran fails
     * (its outcome unknown), and the next statement connects anew.  What
     * the session set (prepared statements, SET) does not come along. */
    const char *hosts;
    const char *target;
    int load_balance;
    int failover_timeout_ms;
    /* A transport of the caller's to each server (NULL: a socket of the
     * driver's): dial opens one to host:port — TLS by the platform's own
     * library, a tunnel — and fills out; 0, or -1 with err filled.  It is
     * called for the first connection, each of hosts, a reconnection, and
     * a cancellation (address is then where the connection went, as out's
     * address said, else NULL; it may come from another thread).
     * dial_context is passed to it, and outlives the connection and its
     * cancellation tokens.  tls and the fields after it are dial's
     * business then. */
    int (*dial)(void *dial_context, const char *host, uint16_t port, const char *address, nc_dialed *out,
                nc_error *err);
    void *dial_context;
} nc_config;

/* An error: SQLSTATE (empty for a driver or network error), message, and
 * hint — what to do about it, the name meant, the cast that would work
 * (empty: none). */
struct nc_error {
    char code[6];
    char message[512];
    char hint[512];
};

typedef struct nc_conn nc_conn;
typedef struct nc_result nc_result;
typedef struct nc_cursor nc_cursor;

/* The defaults: 127.0.0.1:20035, user, password and database "nucleus";
 * no TLS. */
nc_config nc_default_config(void);

/* 1 if this build can do TLS (NC_WITH_OPENSSL), else 0. */
int nc_tls_supported(void);

/* Connects and logs in; NULL (and err filled) on failure. */
nc_conn *nc_connect(const nc_config *cfg, nc_error *err);

/* A transport of the caller's for a connection: the protocol's bytes over
 * something other than a socket — a database in the process (the embedded
 * edition's nce_send and nce_recv), a pipe.  send sends all n bytes (0,
 * or -1); recv receives at least one, up to n (the count; 0 or -1 once it
 * has ended); close, if set, is called once when the connection is freed.
 * No TLS: the transport is the caller's. */
typedef struct nc_io {
    void *context;
    int (*send)(void *context, const void *p, size_t n);
    long (*recv)(void *context, void *p, size_t n);
    void (*close)(void *context);
} nc_io;

/* What an nc_config's dial opened.  secure: encrypted, and the server's
 * certificate checked as the caller wants it (a password may be sent to a
 * server that asks for it).  binding: the tls-server-end-point value
 * (RFC 5929: the certificate hashed), which binds the login to this
 * session; binding_len 0: none.  address: the address reached ("" :
 * unknown).  All zero but io is a plain transport. */
struct nc_dialed {
    nc_io io;
    int secure;
    unsigned char binding[64];
    unsigned binding_len;
    char address[64];
};

/* Logs in over io (cfg's user, database and client name; host, port and
 * TLS are not used).  NULL (and err filled) on failure; io's close has
 * been called then. */
nc_conn *nc_connect_io(const nc_config *cfg, const nc_io *io, nc_error *err);

/* Runs sql (one statement with parameters, or several without) and
 * returns the last statement's result; NULL (and err filled) when a
 * statement fails or the connection is lost. */
nc_result *nc_query(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, nc_error *err);

/* A statement of a pipeline: its SQL and parameters. */
typedef struct nc_statement {
    const char *sql;
    const nc_value *params;
    size_t nparams;
} nc_statement;

/* Bytes of statements nc_pipeline sends before it reads their replies:
 * less than the sockets' buffers hold (DOCS.md section 10, Pipelining). */
#define NC_PIPELINE_WINDOW (32u << 10)

/* Runs n statements sent without waiting for the replies before
 * (pipelined): a round trip for many.  results[i] gets each one's result
 * as nc_query's (NULL when it failed, errors[i] filled if errors is not
 * NULL; a text without statements: an empty result).  Each runs as if
 * sent alone: one that fails does not stop the rest (inside a
 * transaction block the rest fail as the block has).  No COPY FROM STDIN.
 * 0, or -1 (err filled) when the connection is lost or a parameter has an
 * unknown type; free each result. */
int nc_pipeline(nc_conn *c, const nc_statement *stmts, size_t n, nc_result **results, nc_error *errors,
                nc_error *err);

/* Runs sql once for each of nrows rows of nparams parameters (rows holds
 * them row after row), pipelined, all or none: outside a transaction block
 * in one of their own (one commit for all), inside one in it.  The rows
 * affected or returned, all told, or -1 (err filled: the first failure —
 * nothing it ran outside a block stays; a block it ran in has failed). */
int64_t nc_execute_many(nc_conn *c, const char *sql, const nc_value *rows, size_t nrows, size_t nparams,
                        nc_error *err);

/* Runs one statement and reads its rows as they arrive, fetch at a time
 * (0: NC_DEFAULT_FETCH): the server sends a batch and waits until it is
 * read, so a result of any size takes a batch of memory.  NULL (and err
 * filled) when the statement fails before its first row.  Running another
 * statement on the connection ends the cursor (what is left is skipped):
 * its next nc_cursor_next is then -1, an error, not 0. */
nc_cursor *nc_cursor_open(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, unsigned fetch,
                          nc_error *err);
/* The next row: 1 a row (row 0 of nc_cursor_result, until the next call),
 * 0 the end, -1 an error (err filled: the statement's, after its rows). */
int nc_cursor_next(nc_cursor *cur, nc_error *err);
/* The columns, the current row, and once the statement has ended its
 * command and count (the rows sent); read with the result functions. */
const nc_result *nc_cursor_result(const nc_cursor *cur);
/* Stops the statement if it has not ended: the server is told to send no
 * more, and what it sent is skipped.  The command and count stay. */
void nc_cursor_stop(nc_cursor *cur);
/* Stops the statement if it has not ended, and frees the cursor. */
void nc_cursor_close(nc_cursor *cur);

/* Columnar results (protocol version 7): runs one statement and reads its
 * result a batch of `rows` rows at a time (0: NC_DEFAULT_BATCH), each column
 * one buffer.  nc_cursor_next reads the next batch (1, 0 the end, -1 an
 * error); the accessors below point into it (valid until the next call;
 * little-endian, 8-byte aligned).  The columns: nc_cursor_result. */
nc_cursor *nc_batches_open(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, unsigned rows,
                           nc_error *err);
size_t nc_batch_rows(const nc_cursor *cur);
/* A column's data: a fixed width's values back to back — uint8_t
 * (boolean), int16_t, int32_t (integer; date as days since 2000-01-01),
 * float, double, int64_t (bigint; timestamps as µs since 2000-01-01, time
 * as µs since midnight), 16 bytes (interval: int32 months, int32 days,
 * int64 µs; uuid), 17 (numeric: int128 mantissa, uint8 scale) — or a
 * variable width's bytes (text, char(n), enums: UTF-8; bytea; inet/cidr:
 * family, bits, address; arrays: a value as in rows; a vector: its
 * components as floats), with its offsets. */
const void *nc_batch_data(const nc_cursor *cur, size_t col, size_t *len);
/* rows + 1 offsets into nc_batch_data; NULL for a fixed width. */
const uint32_t *nc_batch_offsets(const nc_cursor *cur, size_t col);
/* A bit per row, least significant first, set for a value; NULL: no NULLs. */
const uint8_t *nc_batch_validity(const nc_cursor *cur, size_t col);
int nc_batch_is_null(const nc_cursor *cur, size_t col, size_t row);

/* Bulk load (protocol version 7): COPY … FROM STDIN.  nc_copy_start sends
 * sql: 1 when the server takes data — send it, text or CSV as the statement
 * says, in pieces of any size with nc_copy_write, then nc_copy_end —, 0 when
 * the statement ended without taking any (nc_copy_end gives its error), -1
 * when the connection failed.  nc_copy_end ends the data (fail: NULL, or
 * why the client gives up: the statement fails) and returns the rows
 * stored, or -1 with err.  A bad row stores nothing; its error names the
 * line.  nc_copy does it all for data in memory. */
int nc_copy_start(nc_conn *c, const char *sql, nc_error *err);
int nc_copy_write(nc_conn *c, const void *data, size_t len, nc_error *err);
int64_t nc_copy_end(nc_conn *c, const char *fail, nc_error *err);
int64_t nc_copy(nc_conn *c, const char *sql, const void *data, size_t len, nc_error *err);

/* Cancels a statement while it runs (protocol version 17), from any
 * thread, over a connection of its own.  A token names one statement: the
 * NEXT one sent on c (nc_query, a cursor, a document request, a stream
 * wait; of nc_pipeline the first), so it is taken before it, on c's thread.
 *
 *     nc_cancel_token *t = nc_cancel_token_new(db);
 *     ... another thread: nc_cancel(t, &err);
 *     nc_result *r = nc_query(db, "SELECT ...", NULL, 0, &err);  (57014)
 *     nc_cancel_token_free(t);
 *
 * nc_cancel: 1 the statement was still to be answered — it ends with 57014,
 * unless it finishes first, and the connection goes on; 0 it had ended:
 * nothing is stopped, never the statement after it; -1 with err: the server
 * was not reached.  nc_cancel_token_new is NULL from a server older than
 * version 17.  On a connection of nc_connect_io's the driver cannot make
 * the second one: nc_cancel_io is given it, a new transport to the same
 * server (closed when done); it answers as nc_cancel. */
typedef struct nc_cancel_token nc_cancel_token;
nc_cancel_token *nc_cancel_token_new(const nc_conn *c);
int nc_cancel(const nc_cancel_token *t, nc_error *err);
int nc_cancel_io(const nc_cancel_token *t, const nc_io *io, nc_error *err);
void nc_cancel_token_free(nc_cancel_token *t);

/* 0 idle, 1 in a transaction block, 2 in a failed block. */
int nc_status(const nc_conn *c);
const char *nc_server_version(const nc_conn *c);

/* The server's role (protocol version 12): NC_ROLE_PRIMARY (taking
 * writes), NC_ROLE_REPLICA, NC_ROLE_READ_ONLY (a primary taking none: no
 * lease, stepped down; a witness) — or -1 from an older server. */
#define NC_ROLE_PRIMARY 0
#define NC_ROLE_REPLICA 1
#define NC_ROLE_READ_ONLY 2
int nc_role(const nc_conn *c);
/* The server settled on (of cfg's host and hosts). */
const char *nc_server_host(const nc_conn *c);
uint16_t nc_server_port(const nc_conn *c);
/* The newest commit token seen — each Ready brings the session's
 * (nc_last_commit()), kept across reconnects: a replica's connection
 * waits for it to read this session's writes. */
uint64_t nc_last_commit(const nc_conn *c);
/* Waits until this server's snapshot has commit token, at most
 * timeout_ms: 1 if it does, 0 if not, -1 (err filled) on failure. */
int nc_wait_commit(nc_conn *c, uint64_t token, uint32_t timeout_ms, nc_error *err);
/* Connects anew to the server cfg's target asks for (looking for up to
 * failover_timeout_ms): 0, or -1 (err filled; c unchanged). */
int nc_reconnect(nc_conn *c, nc_error *err);
uint32_t nc_session_id(const nc_conn *c);

/* Says Bye and frees the connection. */
void nc_close(nc_conn *c);

/* Presents secret -- 32 bytes only the user has (a passkey's PRF output, a
 * device's key) -- for subject: this session then reads and writes the
 * subject's sealed rows whose key its user holds (nucleus DOCS.md 8.40).
 * A message of its own, never a statement's text; the server keeps it in
 * the session's memory only.  0, or -1 with err (28000: the secret does
 * not open the subject's key).  nc_hold_subject_key gives the subject's
 * key into its user's keeping, wrapped under secret (an administrator's
 * call): from then on only a session that presents it opens the rows. */
int nc_present_subject_key(nc_conn *c, const char *subject, const uint8_t secret[32], nc_error *err);
int nc_hold_subject_key(nc_conn *c, const char *subject, const uint8_t secret[32], nc_error *err);

/* Requests on a collection's documents (protocol 9; nucleus DOCS.md 10,
 * Documents): MongoDB's find, count, insert, update, replace and delete,
 * one message each, which the server runs as one statement in the
 * session's transaction. */
typedef enum nc_document_op {
    NC_DOC_FIND = 1,    /* rows of one json column, doc */
    NC_DOC_COUNT = 2,   /* one row: n, a bigint */
    NC_DOC_INSERT = 3,  /* a row per document: its _id (json) */
    NC_DOC_UPDATE = 4,  /* one row: matched, modified (bigints), upserted (the _id, or NULL) */
    NC_DOC_REPLACE = 5, /* the same row as an update */
    NC_DOC_DELETE = 6   /* nc_count: the documents deleted */
} nc_document_op;
#define NC_DOC_MANY 1   /* update, delete: every match, not the first */
#define NC_DOC_UPSERT 2 /* update, replace: insert one when none matches */
typedef struct nc_document_request {
    nc_document_op op;
    const char *collection;
    /* JSON texts, NULL or "" where not given. */
    const char *filter; /* every document where not given */
    const char *body;   /* insert: a document or an array of them; update: the update
                           document; replace: the replacement; find: the projection */
    const char *sort;   /* find: a sort document, its fields in its text's order */
    uint64_t skip;
    uint64_t limit;     /* 0: none */
    unsigned flags;     /* NC_DOC_MANY, NC_DOC_UPSERT */
} nc_document_request;
/* Runs a document request: its result (above), or NULL (and err filled). */
nc_result *nc_document(nc_conn *c, const nc_document_request *req, nc_error *err);

/* Streams (protocol 10; nucleus DOCS.md 8.43).  Appending is an INSERT,
 * a group's next entries CONSUME FROM s GROUP g LIMIT n (its position
 * moved in the session's transaction).  nc_wait_stream waits until stream
 * has an entry after `after`, or timeout_ms has passed -- one message, the
 * server waiting without holding a transaction: the stream's newest seq,
 * or -1 with err. */
int64_t nc_wait_stream(nc_conn *c, const char *stream, int64_t after, uint32_t timeout_ms, nc_error *err);
/* The work on a batch of entries (seq first, then the stream's columns),
 * done on the same connection: 0 to commit it, anything else to roll it
 * back. */
typedef int (*nc_stream_work)(nc_conn *c, const nc_result *entries, void *arg);
/* One batch for group, exactly once: in a transaction, its next entries
 * (at most limit, waiting up to timeout_ms for one when there is none)
 * given to work; then the commit, the group's position with it.  A
 * conflict (40001: another consumer of the group took them) runs it
 * again.  The entries processed (0: none came in time), or -1 with err
 * (the work's refusal: 38000).  Not inside a transaction of the caller's. */
int64_t nc_stream_process(nc_conn *c, const char *stream, const char *group, uint32_t limit,
                          uint32_t timeout_ms, nc_stream_work work, void *arg, nc_error *err);

/* Live queries (nucleus DOCS.md 8.47).  nc_subscribe subscribes the
 * session to sql (its params bound now) under `name`; nc_changes answers
 * what the commits since changed, waiting up to timeout_ms for a commit
 * that changes the result.  Both answer rows of (nc_ts, nc_diff,
 * columns...): nc_ts the commit the batch was read at, nc_diff how many
 * copies of the row came (+n) or went (-n) -- an update is a -1 and a +1.
 * nc_subscribe's rows are the first result, each +1; the caller keeps the
 * result by applying each batch.  NULL with err on an error (which ends
 * the subscription on the server).  nc_unsubscribe ends it: 0, or -1 with
 * err.  Not inside a transaction. */
nc_result *nc_subscribe(nc_conn *c, const char *name, const char *sql, const nc_value *params, size_t nparams,
                        nc_error *err);
nc_result *nc_changes(nc_conn *c, const char *name, uint32_t timeout_ms, nc_error *err);
int nc_unsubscribe(nc_conn *c, const char *name, nc_error *err);

/* Task queues (nucleus DOCS.md 8.45).  Adding a task is an INSERT, taking
 * TAKE FROM q LIMIT n, finishing FINISH TASK id OF q ATTEMPT n (in the
 * work's transaction), failing FAIL TASK id OF q ATTEMPT n [ERROR text].
 * The work on one task -- row `row` of `tasks`: id, attempt, then the
 * queue's columns -- done on the same connection: 0 to finish it with its
 * work, anything else to roll the work back and fail the task. */
typedef int (*nc_task_work)(nc_conn *c, const nc_result *tasks, size_t row, void *arg);
/* Takes up to limit tasks (leased for lease_ms, 0: the queue's lease) and
 * does each exactly once: in a transaction, work, then FINISH, then the
 * commit -- the work and the task's end together.  A task whose work
 * refuses is rolled back and failed (retried after the backoff, or a dead
 * letter); a conflict (40001) runs its work again, until its finish says
 * the lease ran out and another took it (55000): then it is left to that
 * one.  The tasks finished, or -1 with err.  Not inside a transaction of
 * the caller's. */
int64_t nc_queue_process(nc_conn *c, const char *queue, uint32_t limit, uint32_t lease_ms,
                         nc_task_work work, void *arg, nc_error *err);

/* Client-side encrypted columns (nucleus PLAN.md M14.30 K5, DOCS.md 11): a
 * value encrypted before it is sent and decrypted after it arrives, so the
 * server stores bytea ciphertext and never holds the key; equality through
 * a blind index stored beside it.  Format 1, every driver's
 * (drivers/encrypted-columns.txt holds its test vectors):
 *   keys: HMAC-SHA-256(master, "nucleus column 1 encrypt\0" name) and
 *         HMAC-SHA-256(master, "nucleus column 1 index\0" name);
 *   a value: a type byte (nc_plain_type) and its bytes (an integer: 8
 *         bytes little-endian);
 *   ciphertext: the byte 1, a random 24-byte nonce, XChaCha20-Poly1305 of
 *         the value (the byte 1 authenticated beside it);
 *   blind index: the first 16 bytes of HMAC-SHA-256 of the value under the
 *         index key. */
typedef enum nc_plain_type { NC_PLAIN_BYTES = 0, NC_PLAIN_TEXT = 1, NC_PLAIN_INT = 2 } nc_plain_type;
typedef struct nc_column_key {
    uint8_t encrypt[32];
    uint8_t index[32];
} nc_column_key;
/* What a ciphertext adds to a value's bytes. */
#define NC_COLUMN_OVERHEAD 42
#define NC_BLIND_INDEX_LEN 16
/* The keys of column name under master (32 bytes the application keeps:
 * a KMS's, a keychain's; never the database's). */
void nc_column_key_init(nc_column_key *k, const uint8_t master[32], const char *name);
/* Encrypts a value -- type, and len bytes at data (an integer: data points
 * to an int64_t, len 8) -- into out (len + NC_COLUMN_OVERHEAD bytes), the
 * bytea to store.  nonce NULL: a fresh random one (24 bytes of one's own
 * for test vectors only: one used twice gives both values away).  0, or -1
 * when there is no randomness. */
int nc_encrypt(const nc_column_key *k, nc_plain_type type, const void *data, size_t len, const uint8_t *nonce,
               uint8_t *out);
/* Decrypts len bytes of ciphertext into out (len - NC_COLUMN_OVERHEAD + 1
 * bytes: a text is NUL-terminated; an integer is an int64_t, copy it out
 * with memcpy), its type into *type and its length into *out_len.  0, or
 * -1 when this key did not make it, or it was changed. */
int nc_decrypt(const nc_column_key *k, const uint8_t *sealed, size_t len, nc_plain_type *type, uint8_t *out,
               size_t *out_len);
/* A value's blind index: equal values have equal ones, so
 * "WHERE email_index = $1" with it finds a value's rows. */
void nc_blind_index(const nc_column_key *k, nc_plain_type type, const void *data, size_t len,
                    uint8_t out[NC_BLIND_INDEX_LEN]);

/* Results. */
size_t nc_columns(const nc_result *r);
const char *nc_column_name(const nc_result *r, size_t col);
nc_type nc_column_type(const nc_result *r, size_t col);
nc_type nc_column_element(const nc_result *r, size_t col); /* for NC_ARRAY columns */
/* A registered type's or an enum's name ("uuid", "vector", …) for NC_UUID,
 * NC_VECTOR, NC_SPARSEVEC, NC_EXT and NC_ENUM columns, else NULL. */
const char *nc_column_type_name(const nc_result *r, size_t col);
size_t nc_rows(const nc_result *r);
const nc_value *nc_value_at(const nc_result *r, size_t row, size_t col);
const char *nc_command(const nc_result *r); /* "SELECT", "INSERT", … */
uint64_t nc_count(const nc_result *r);      /* rows returned or affected */
void nc_result_free(nc_result *r);

/* Values to send. */
nc_value nc_null(void);
nc_value nc_bool(int b);
nc_value nc_int(int64_t i);
nc_value nc_float(double f);
nc_value nc_smallint(int16_t i);
nc_value nc_integer(int32_t i);
nc_value nc_real(float f);
/* bytea: the bytes must outlive the query. */
nc_value nc_bytea(const uint8_t *data, size_t len);
nc_value nc_time(int64_t micros_since_midnight);
/* inet / cidr: family 4 (4 bytes of addr) or 6 (16), and a mask length. */
nc_value nc_inet(int family, const uint8_t *addr, int bits);
nc_value nc_cidr(int family, const uint8_t *addr, int bits);
/* Parses "10.1.2.3/8" or "2001:db8::/32" (IPv4 dotted, IPv6 with "::"
 * and an IPv4 tail) into an inet; 0 on success. */
int nc_inet_parse(const char *text, nc_value *out);
nc_value nc_text(const char *s);
/* A json value from its text (the server checks it; not copied). */
nc_value nc_json(const char *text);
nc_value nc_date(int32_t days);
nc_value nc_timestamp(int64_t micros);
nc_value nc_timestamptz(int64_t micros);
nc_value nc_interval(int32_t months, int32_t days, int64_t micros);
nc_value nc_array(const nc_value *items, size_t len);
nc_value nc_uuid_value(nc_uuid u);
/* A vector of dims components (they must outlive the query). */
nc_value nc_vector(const float *components, size_t dims);
/* A sparse vector of dims dimensions: nnz non-zero components at indices
 * (from 0, ascending) with values (both must outlive the query). */
nc_value nc_sparsevec(uint32_t dims, const uint32_t *indices, const float *values, size_t nnz);
/* A registered type's value from its name and binary form (both must
 * outlive the query). */
nc_value nc_ext(const char *type_name, const uint8_t *data, size_t len);
/* Parses a uuid's text (32 hex digits, hyphens after groups of four,
 * optionally in braces); 0 on success. */
int nc_uuid_parse(const char *text, nc_uuid *out);
/* Parses "-12.50" into a numeric; 0 on success. */
int nc_numeric(const char *text, nc_value *out);

/* Dates: days since 2000-01-01 <-> year, month, day. */
int32_t nc_days_from_ymd(int year, int month, int day);
void nc_ymd_from_days(int32_t days, int *year, int *month, int *day);

/* Writes v as text (as ncsql prints it; a timestamptz in UTC) into buf,
 * like snprintf: returns the length the full text needs ((size_t)-1: an
 * array, out of memory). */
size_t nc_format(const nc_value *v, char *buf, size_t size);

#ifdef __cplusplus
}
#endif

#endif /* NUCLEUS_H */
