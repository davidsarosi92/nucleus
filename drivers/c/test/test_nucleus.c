/* SPDX-FileCopyrightText: 2026 Dávid Sárosi */
/* SPDX-License-Identifier: MIT */

/* libnucleus against a running nucleus server (NUCLEUS_HOST, NUCLEUS_PORT;
 * scripts/driver-tests.sh starts one). */
#ifndef _WIN32
/* getaddrinfo is POSIX: under -std=c99 glibc declares it only when asked. */
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "nucleus.h"

#ifndef _WIN32
#include <netdb.h>
#include <pthread.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <unistd.h>
#endif

static int failures;

#define CHECK(cond)                                                       \
    do {                                                                  \
        if (!(cond)) {                                                    \
            fprintf(stderr, "%s:%d: check failed: %s\n", __FILE__, __LINE__, #cond); \
            failures++;                                                   \
        }                                                                 \
    } while (0)

static nc_config config(void) {
    nc_config cfg = nc_default_config();
    const char *host = getenv("NUCLEUS_HOST"), *port = getenv("NUCLEUS_PORT");
    if (host) cfg.host = host;
    if (port) cfg.port = (uint16_t)atoi(port);
    return cfg;
}

static void table(char *name, size_t size) {
    static unsigned counter;
    snprintf(name, size, "c_%lx_%u", (unsigned long)time(NULL), ++counter);
}

static const char *text_of(const nc_result *r, size_t row, size_t col) {
    static char buf[256];
    nc_format(nc_value_at(r, row, col), buf, sizeof buf);
    return buf;
}

static nc_result *must(nc_conn *db, const char *sql, const nc_value *p, size_t n) {
    nc_error err;
    nc_result *r = nc_query(db, sql, p, n, &err);
    if (!r) {
        fprintf(stderr, "query failed: %s (%s)\n  %s\n", err.message, err.code, sql);
        failures++;
    }
    return r;
}

/* nc_format writes a value as the server does (gh #65). */
static void texts(void) {
    static const char *const values[] = {
        "ARRAY['a,b', 'c', NULL, 'NULL', '', 'null', ' x', 'a b', 'q\"q', 'b\\\\b', '{x}', 'é', 'NULLS']",
        "ARRAY['nb sp', 'id　sp', E'tab\\tx', E'line\\nx']",
        "CAST(ARRAY[] AS text[])",
        "ARRAY[1, NULL, 3]",
        "ARRAY[1.5, 1e20]",
        "ARRAY[true, false]",
        "ARRAY[TIMESTAMP '2024-01-02 03:04:05.5']",
        "ARRAY[INTERVAL '1 day 2 hours']",
        "ARRAY[CAST('\\\\x00ff' AS bytea)]",
        "INTERVAL '14 mons 2 days 11.0455 seconds'",
        "INTERVAL '0'",
        "INTERVAL '1 year 1 mon 1 day'",
        "INTERVAL '-1 year 2 mons 3 days'",
        "INTERVAL '-1 day 02:03:04'",
        "INTERVAL '1 mon -1 day -00:00:00.5'",
        "INTERVAL '-13 mons'",
        "INTERVAL '100 hours'",
        "CAST(1e300 AS float8)",
        "CAST(1e15 AS float8)",
        "CAST(123456789012345 AS float8)",
        "CAST(0.1 AS float8)",
        "CAST(-0.0001 AS float8)",
        "CAST(0.00001 AS float8)",
        "CAST(1.0 / 3 AS float8)",
        "CAST(100 AS float8)",
        "CAST('Infinity' AS float8)",
        "CAST('-Infinity' AS float8)",
        "CAST('NaN' AS float8)",
        "CAST('-0' AS float8)",
        "CAST(1234567 AS real)",
        "CAST(123456.7 AS real)",
        "CAST(0.1 AS real)",
        "CAST(100 AS real)",
        "DATE '0044-03-15 BC'",
        "DATE '2024-02-29'",
        "TIMESTAMP '0044-03-15 01:02:03 BC'",
        "TIMESTAMP '10000-01-01 00:00:00.25'",
        "TIME '24:00:00'",
        "CAST('[1,0.5,1e10,1e-7]' AS vector(4))",
        "CAST('{1:0.5,3:1e10}/4' AS sparsevec(4))",
        "CAST(-0.050 AS numeric(5, 3))",
    };
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char sql[512], small[6];
    nc_value least = nc_interval(0, 0, INT64_MIN), item = nc_text("a\"b"), list = nc_array(&item, 1);
    size_t i;
    CHECK(db != NULL);
    if (!db) return;
    nc_result_free(must(db, "SET timezone = 'UTC'", NULL, 0));
    for (i = 0; i < sizeof values / sizeof *values; i++) {
        nc_result *r;
        snprintf(sql, sizeof sql, "SELECT %s, CAST(%s AS text)", values[i], values[i]);
        if (!(r = must(db, sql, NULL, 0))) continue;
        if (strcmp(text_of(r, 0, 0), nc_value_at(r, 0, 1)->as.text.ptr) != 0) {
            fprintf(stderr, "%s: %s, the server's %s\n", values[i], text_of(r, 0, 0), nc_value_at(r, 0, 1)->as.text.ptr);
            failures++;
        }
        nc_result_free(r);
    }
    nc_format(&least, sql, sizeof sql);
    CHECK(strcmp(sql, "-2562047788:00:54.775808") == 0);
    /* Cut short as snprintf's, the full length told: {"a\"b"}. */
    CHECK(nc_format(&list, small, sizeof small) == 8 && strcmp(small, "{\"a\\\"") == 0);
    nc_close(db);
}

static void types_both_ways(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[512];
    nc_value tags[3], params[10], num;
    nc_result *r;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY, b BOOLEAN, f FLOAT, s TEXT, n NUMERIC(10, 2), "
             "d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, iv INTERVAL, tags TEXT[])", t);
    nc_result_free(must(db, sql, NULL, 0));
    tags[0] = nc_text("a");
    tags[1] = nc_null();
    tags[2] = nc_text("c");
    CHECK(nc_numeric("-123.45", &num) == 0);
    params[0] = nc_int(1);
    params[1] = nc_bool(1);
    params[2] = nc_float(0.5);
    params[3] = nc_text("h\xc3\xa9llo");
    params[4] = num;
    params[5] = nc_date(nc_days_from_ymd(2024, 2, 29));
    params[6] = nc_timestamp(763394706500000LL); /* 2024-03-10 14:05:06.5 */
    params[7] = nc_timestamptz(763387200000000LL);
    params[8] = nc_interval(1, 2, 3000000);
    params[9] = nc_array(tags, 3);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)", t);
    r = must(db, sql, params, 10);
    if (r) {
        CHECK(strcmp(nc_command(r), "INSERT") == 0 && nc_count(r) == 1);
        nc_result_free(r);
    }
    snprintf(sql, sizeof sql, "SELECT * FROM %s", t);
    r = must(db, sql, NULL, 0);
    if (r) {
        CHECK(nc_rows(r) == 1 && nc_columns(r) == 10);
        CHECK(nc_column_type(r, 4) == NC_NUMERIC);
        CHECK(nc_column_type(r, 9) == NC_ARRAY && nc_column_element(r, 9) == NC_TEXT);
        CHECK(nc_value_at(r, 0, 0)->as.integer == 1);
        CHECK(nc_value_at(r, 0, 1)->as.boolean == 1);
        CHECK(strcmp(text_of(r, 0, 3), "h\xc3\xa9llo") == 0);
        CHECK(strcmp(text_of(r, 0, 4), "-123.45") == 0);
        CHECK(strcmp(text_of(r, 0, 5), "2024-02-29") == 0);
        CHECK(strcmp(text_of(r, 0, 6), "2024-03-10 14:05:06.5") == 0);
        CHECK(strcmp(text_of(r, 0, 7), "2024-03-10 12:00:00+00") == 0);
        CHECK(nc_value_at(r, 0, 8)->as.interval.days == 2);
        CHECK(strcmp(text_of(r, 0, 9), "{a,NULL,c}") == 0);
        nc_result_free(r);
    }
    {
        nc_value p = nc_text("41");
        r = must(db, "SELECT 1.50 + 1, $1 + 1, NULL", &p, 1);
        if (r) {
            CHECK(strcmp(text_of(r, 0, 0), "2.50") == 0);
            CHECK(nc_value_at(r, 0, 1)->as.integer == 42);
            CHECK(nc_value_at(r, 0, 2)->type == NC_NULL);
            nc_result_free(r);
        }
    }
    nc_close(db);
}

static void errors_and_transactions(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[256];
    nc_result *r;
    CHECK(db != NULL);
    if (!db) return;
    CHECK(nc_query(db, "SELECT * FROM nosuch", NULL, 0, &err) == NULL && strcmp(err.code, "42P01") == 0);
    CHECK(nc_query(db, "SELECT 1 / 0", NULL, 0, &err) == NULL && strcmp(err.code, "22012") == 0);
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY)", t);
    nc_result_free(must(db, sql, NULL, 0));
    /* What to do about it: the hint (protocol version 5). */
    snprintf(sql, sizeof sql, "SELECT ib FROM %s", t);
    CHECK(nc_query(db, sql, NULL, 0, &err) == NULL && strcmp(err.hint, "Perhaps you meant column \"id\".") == 0);
    CHECK(nc_query(db, "SELECT 'x'::integer", NULL, 0, &err) == NULL && err.hint[0] == '\0');
    nc_result_free(must(db, "BEGIN", NULL, 0));
    CHECK(nc_status(db) == 1);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (1)", t);
    nc_result_free(must(db, sql, NULL, 0));
    CHECK(nc_query(db, sql, NULL, 0, &err) == NULL && strcmp(err.code, "23505") == 0);
    CHECK(nc_status(db) == 2);
    nc_result_free(must(db, "ROLLBACK", NULL, 0));
    CHECK(nc_status(db) == 0);
    snprintf(sql, sizeof sql, "SELECT count(*) FROM %s", t);
    r = must(db, sql, NULL, 0);
    if (r) {
        CHECK(nc_value_at(r, 0, 0)->as.integer == 0);
        nc_result_free(r);
    }
    nc_close(db);
}

static void uuids(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[256];
    nc_uuid u, bad;
    nc_value p;
    nc_result *r;
    CHECK(db != NULL);
    if (!db) return;
    CHECK(nc_uuid_parse("A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11", &u) == 0);
    CHECK(nc_uuid_parse("{a0eebc999c0b4ef8bb6d6bb9bd380a11}", &bad) == 0);
    CHECK(memcmp(u.bytes, bad.bytes, 16) == 0);
    CHECK(nc_uuid_parse("a0eeb-c999c0b4ef8bb6d6bb9bd380a11", &bad) != 0);
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id UUID PRIMARY KEY, n INT)", t);
    nc_result_free(must(db, sql, NULL, 0));
    p = nc_uuid_value(u);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1, 1)", t);
    nc_result_free(must(db, sql, &p, 1));
    snprintf(sql, sizeof sql, "SELECT id, gen_random_uuid() FROM %s", t);
    r = must(db, sql, NULL, 0);
    if (r) {
        CHECK(nc_column_type(r, 0) == NC_UUID);
        CHECK(strcmp(nc_column_type_name(r, 0), "uuid") == 0);
        CHECK(nc_value_at(r, 0, 0)->type == NC_UUID);
        CHECK(memcmp(nc_value_at(r, 0, 0)->as.uuid.bytes, u.bytes, 16) == 0);
        CHECK(strcmp(text_of(r, 0, 0), "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11") == 0);
        CHECK(nc_value_at(r, 0, 1)->as.uuid.bytes[6] >> 4 == 4);
        nc_result_free(r);
    }
    nc_close(db);
}

static void json(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[256];
    nc_value p[1];
    nc_result *r;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (doc json)", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1)", t);
    p[0] = nc_json("{\"b\": [1, 2.50], \"a\": \"x\"}");
    nc_result_free(must(db, sql, p, 1));
    snprintf(sql, sizeof sql, "SELECT doc FROM %s", t);
    r = must(db, sql, NULL, 0);
    if (r) {
        CHECK(nc_column_type(r, 0) == NC_JSON);
        CHECK(strcmp(nc_column_type_name(r, 0), "json") == 0);
        CHECK(nc_value_at(r, 0, 0)->type == NC_JSON);
        CHECK(strcmp(nc_value_at(r, 0, 0)->as.text.ptr, "{\"a\": \"x\", \"b\": [1, 2.5]}") == 0);
        CHECK(strcmp(text_of(r, 0, 0), "{\"a\": \"x\", \"b\": [1, 2.5]}") == 0);
        nc_result_free(r);
    }
    p[0] = nc_json("{bad");
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1)", t);
    CHECK(nc_query(db, sql, p, 1, &err) == NULL && strcmp(err.code, "22P02") == 0);
    nc_close(db);
}

static void vectors(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[256];
    static const float a[] = {1, 2, 3}, b[] = {4, 6, 3}, c[] = {1, 2, 3.5f}, q[] = {1, 2, 3.4f};
    const float *rows[] = {a, b, c};
    nc_value p[2];
    nc_result *r;
    nc_cursor *cur;
    int i;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY, v vector(3))", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1, $2)", t);
    for (i = 0; i < 3; i++) {
        p[0] = nc_int(i + 1);
        p[1] = nc_vector(rows[i], 3);
        nc_result_free(must(db, sql, p, 2));
    }
    p[0] = nc_vector(q, 3);
    snprintf(sql, sizeof sql, "SELECT id, v FROM %s ORDER BY v <-> $1 LIMIT 2", t);
    r = must(db, sql, p, 1);
    if (r) {
        CHECK(nc_column_type(r, 1) == NC_VECTOR);
        CHECK(strcmp(nc_column_type_name(r, 1), "vector") == 0);
        CHECK(nc_value_at(r, 0, 0)->as.integer == 3);
        CHECK(nc_value_at(r, 1, 1)->type == NC_VECTOR && nc_value_at(r, 1, 1)->as.vector.len == 3);
        CHECK(memcmp(nc_value_at(r, 1, 1)->as.vector.ptr, a, sizeof a) == 0);
        CHECK(strcmp(text_of(r, 0, 1), "[1,2,3.5]") == 0);
        nc_result_free(r);
    }
    /* In a batch: a column's bytes are the floats. */
    snprintf(sql, sizeof sql, "SELECT v FROM %s ORDER BY id", t);
    cur = nc_batches_open(db, sql, NULL, 0, 0, &err);
    CHECK(cur != NULL);
    if (cur) {
        CHECK(nc_cursor_next(cur, &err) == 1);
        if (nc_batch_rows(cur) == 3) {
            const float *f = (const float *)nc_batch_data(cur, 0, NULL);
            const uint32_t *off = nc_batch_offsets(cur, 0);
            CHECK(off != NULL && off[2] == 24 && off[3] == 36);
            CHECK(f != NULL && memcmp(f + 6, c, sizeof c) == 0);
        } else {
            CHECK(0);
        }
        nc_cursor_close(cur);
    }
    p[0] = nc_vector(a, 2);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (9, $1)", t);
    r = nc_query(db, sql, p, 1, &err);
    CHECK(r == NULL && strcmp(err.code, "22000") == 0);
    nc_close(db);
}

/* sparsevec: a parameter and a result, the nearest by distance. */
static void sparse_vectors(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[256];
    static const uint32_t at1[] = {0, 99999}, at2[] = {5}, atq[] = {0, 99999}, past[] = {3};
    static const float v1[] = {1, 2}, v2[] = {-3.5f}, vq[] = {1, 2.5f}, one[] = {1};
    nc_value p[2];
    nc_result *r;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY, v sparsevec(100000))", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1, $2)", t);
    p[0] = nc_int(1);
    p[1] = nc_sparsevec(100000, at1, v1, 2);
    nc_result_free(must(db, sql, p, 2));
    p[0] = nc_int(2);
    p[1] = nc_sparsevec(100000, at2, v2, 1);
    nc_result_free(must(db, sql, p, 2));
    p[0] = nc_sparsevec(100000, atq, vq, 2);
    snprintf(sql, sizeof sql, "SELECT id, v FROM %s ORDER BY v <-> $1 LIMIT 1", t);
    r = must(db, sql, p, 1);
    if (r) {
        const nc_value *v = nc_value_at(r, 0, 1);
        CHECK(nc_column_type(r, 1) == NC_SPARSEVEC);
        CHECK(strcmp(nc_column_type_name(r, 1), "sparsevec") == 0);
        CHECK(nc_value_at(r, 0, 0)->as.integer == 1);
        CHECK(v->type == NC_SPARSEVEC && v->as.sparse.dims == 100000 && v->as.sparse.nnz == 2);
        CHECK(memcmp(v->as.sparse.indices, at1, sizeof at1) == 0);
        CHECK(memcmp(v->as.sparse.values, v1, sizeof v1) == 0);
        CHECK(strcmp(text_of(r, 0, 1), "{1:1,100000:2}/100000") == 0);
        nc_result_free(r);
    }
    /* A position past the dimensions: the server's check refuses it. */
    p[0] = nc_sparsevec(3, past, one, 1);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (9, $1)", t);
    r = nc_query(db, sql, p, 1, &err);
    CHECK(r == NULL && strcmp(err.code, "22000") == 0);
    nc_close(db);
}

static void core_types(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[512];
    static const uint8_t bytes[] = {0, 0xff, 7};
    nc_value params[9], ip, net, q[2];
    nc_result *r;
    CHECK(db != NULL);
    if (!db) return;
    CHECK(nc_inet_parse("10.1.2.3/8", &ip) == 0);
    CHECK(nc_inet_parse("2001:db8::/32", &net) == 0);
    net.type = NC_CIDR;
    CHECK(nc_inet_parse("1.2.3", &q[0]) != 0 && nc_inet_parse("1::2::3", &q[0]) != 0);
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TYPE %s_mood AS ENUM ('sad', 'happy')", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "CREATE TABLE %s (s SMALLINT, i INTEGER, r REAL, b BYTEA, tm TIME, ch CHAR(3), "
             "ip INET, net CIDR, m %s_mood)", t, t);
    nc_result_free(must(db, sql, NULL, 0));
    params[0] = nc_smallint(-2);
    params[1] = nc_integer(70000);
    params[2] = nc_real(0.1f);
    params[3] = nc_bytea(bytes, sizeof bytes);
    params[4] = nc_time(45296500000LL); /* 12:34:56.5 */
    params[5] = nc_text("ab");
    params[6] = ip;
    params[7] = net;
    params[8] = nc_text("happy");
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)", t);
    nc_result_free(must(db, sql, params, 9));
    snprintf(sql, sizeof sql, "SELECT * FROM %s", t);
    r = must(db, sql, NULL, 0);
    if (r) {
        static const nc_type want[] = {NC_SMALLINT, NC_INTEGER, NC_REAL, NC_BYTEA, NC_TIME,
                                       NC_CHAR, NC_INET, NC_CIDR, NC_ENUM};
        static const char *shown[] = {"-2", "70000", "0.1", "\\x00ff07", "12:34:56.5",
                                      "ab ", "10.1.2.3/8", "2001:db8::/32", "happy"};
        size_t i;
        for (i = 0; i < 9; i++) {
            CHECK(nc_column_type(r, i) == want[i]);
            CHECK(strcmp(text_of(r, 0, i), shown[i]) == 0);
        }
        CHECK(nc_value_at(r, 0, 0)->as.integer == -2);
        CHECK(nc_value_at(r, 0, 2)->as.real4 == 0.1f);
        CHECK(nc_value_at(r, 0, 3)->as.bytes.len == 3);
        CHECK(nc_value_at(r, 0, 6)->as.net.bits == 8 && nc_value_at(r, 0, 6)->as.net.addr[3] == 3);
        CHECK(strncmp(nc_column_type_name(r, 8), t, strlen(t)) == 0);
        nc_result_free(r);
    }
    CHECK(nc_inet_parse("::ffff:1.2.3.4", &q[0]) == 0);
    q[1] = nc_bytea(bytes, sizeof bytes);
    snprintf(sql, sizeof sql, "SELECT $1::inet, count(*) FROM %s WHERE b = $2", t);
    r = must(db, sql, q, 2);
    if (r) {
        CHECK(strcmp(text_of(r, 0, 0), "::ffff:1.2.3.4") == 0);
        CHECK(nc_value_at(r, 0, 1)->as.integer == 1);
        nc_result_free(r);
    }
    nc_close(db);
}

static void authentication(void) {
    nc_error err;
    nc_config cfg = config();
    cfg.password = "wrong";
    CHECK(nc_connect(&cfg, &err) == NULL && strcmp(err.code, "28P01") == 0);
}

/* A server that asks for the password and never proves it knows it
 * (scripts/fake-server.py). */
static void impostor(void) {
    nc_error err;
    nc_config cfg = {0};
    const char *port = getenv("NUCLEUS_IMPOSTOR");
    if (!port) return;
    cfg.host = "127.0.0.1";
    cfg.port = atoi(port);
    cfg.password = "nucleus";
    CHECK(nc_connect(&cfg, &err) == NULL && strstr(err.message, "could not prove"));
}

static void directory(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db;
    const char *user = getenv("NUCLEUS_LDAP_USER");
    if (!user || !nc_tls_supported()) return;
    cfg.user = user;
    cfg.password = getenv("NUCLEUS_LDAP_PASSWORD");
    cfg.tls_ca = getenv("NUCLEUS_TLS_CA");
    db = nc_connect(&cfg, &err);
    CHECK(db != NULL);
    if (db) nc_close(db);
    cfg.password = "wrong";
    CHECK(nc_connect(&cfg, &err) == NULL);
    cfg.password = getenv("NUCLEUS_LDAP_PASSWORD");
    cfg.tls_ca = NULL;
    CHECK(nc_connect(&cfg, &err) == NULL);
}

static void token(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db;
    nc_result *r;
    if (!getenv("NUCLEUS_TOKEN")) return;
    cfg.user = "";
    cfg.token = getenv("NUCLEUS_TOKEN");
    db = nc_connect(&cfg, &err);
    CHECK(db != NULL);
    if (!db) return;
    r = must(db, "SELECT current_user, current_setting('nucleus.claims.tenant')", NULL, 0);
    if (r) {
        CHECK(strcmp(text_of(r, 0, 0), "drivers_oidc") == 0 && strcmp(text_of(r, 0, 1), "acme") == 0);
        nc_result_free(r);
    }
    nc_close(db);
    cfg.token = "not.a.token";
    CHECK(nc_connect(&cfg, &err) == NULL && strcmp(err.code, "28000") == 0);
}

static void unix_socket(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db;
    nc_result *r;
    const char *path = getenv("NUCLEUS_SOCKET");
    if (!path) return;
    cfg.host = path;
    db = nc_connect(&cfg, &err);
    CHECK(db != NULL);
    if (!db) {
        fprintf(stderr, "unix socket: %s\n", err.message);
        return;
    }
    r = must(db, "SELECT 'by the socket'", NULL, 0);
    if (r) {
        CHECK(strcmp(text_of(r, 0, 0), "by the socket") == 0);
        nc_result_free(r);
    }
    nc_close(db);
    cfg.tls = 1;
    CHECK(nc_connect(&cfg, &err) == NULL && strstr(err.message, "TLS is not offered") != NULL);
}

static void tls(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db;
    nc_result *r;
    const char *ca = getenv("NUCLEUS_TLS_CA");
    if (!nc_tls_supported()) {
        cfg.tls = 1;
        CHECK(nc_connect(&cfg, &err) == NULL);
        return;
    }
    if (!ca) return;
    cfg.tls_ca = ca;
    db = nc_connect(&cfg, &err);
    CHECK(db != NULL);
    if (!db) {
        fprintf(stderr, "tls: %s\n", err.message);
        return;
    }
    r = must(db, "SELECT 'over tls'", NULL, 0);
    if (r) {
        CHECK(strcmp(text_of(r, 0, 0), "over tls") == 0);
        nc_result_free(r);
    }
    nc_close(db);
    cfg.tls_ca = NULL;
    cfg.tls = 1;
    cfg.tls_no_verify = 1;
    db = nc_connect(&cfg, &err);
    CHECK(db != NULL);
    if (db) nc_close(db);
    /* The test CA is not among the system's. */
    cfg.tls_no_verify = 0;
    CHECK(nc_connect(&cfg, &err) == NULL);
    /* A client certificate naming the user stands in for its password. */
    if (getenv("NUCLEUS_TLS_CERT")) {
        cfg.tls_ca = ca;
        cfg.tls_cert = getenv("NUCLEUS_TLS_CERT");
        cfg.tls_key = getenv("NUCLEUS_TLS_KEY");
        cfg.password = "wrong";
        db = nc_connect(&cfg, &err);
        CHECK(db != NULL);
        if (db) {
            r = must(db, "SELECT current_user", NULL, 0);
            if (r) {
                CHECK(strcmp(text_of(r, 0, 0), "nucleus") == 0);
                nc_result_free(r);
            }
            nc_close(db);
        }
    }
}

static void cursors(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    nc_cursor *cur;
    nc_result *r;
    const char *big = "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b";
    int i = 0, rc;
    CHECK(db != NULL);
    if (!db) return;
    /* Ten billion rows: only what is read is produced. */
    cur = nc_cursor_open(db, big, NULL, 0, 500, &err);
    CHECK(cur != NULL);
    if (cur) {
        CHECK(nc_columns(nc_cursor_result(cur)) == 2);
        CHECK(strcmp(nc_column_name(nc_cursor_result(cur), 1), "b") == 0);
        while (i < 1201 && nc_cursor_next(cur, &err) == 1) i++;
        CHECK(i == 1201);
        CHECK(nc_value_at(nc_cursor_result(cur), 0, 1)->type == NC_INTEGER);
        nc_cursor_close(cur);
    }
    r = nc_query(db, "SELECT 1", NULL, 0, &err);
    CHECK(r != NULL && nc_rows(r) == 1);
    nc_result_free(r);
    cur = nc_cursor_open(db, "SELECT i FROM generate_series(1, 2500) i", NULL, 0, 100, &err);
    CHECK(cur != NULL);
    if (cur) {
        i = 0;
        while ((rc = nc_cursor_next(cur, &err)) == 1) i++;
        CHECK(rc == 0 && i == 2500);
        CHECK(strcmp(nc_command(nc_cursor_result(cur)), "SELECT") == 0);
        CHECK(nc_count(nc_cursor_result(cur)) == 2500);
        nc_cursor_close(cur);
    }
    /* An error before the first row; after rows, at the end. */
    CHECK(nc_cursor_open(db, "SELECT nope", NULL, 0, 10, &err) == NULL);
    CHECK(strcmp(err.code, "42703") == 0);
    cur = nc_cursor_open(db, "SELECT 1 / (300 - i) FROM generate_series(1, 400) i", NULL, 0, 64, &err);
    CHECK(cur != NULL);
    if (cur) {
        i = 0;
        while ((rc = nc_cursor_next(cur, &err)) == 1) i++;
        CHECK(rc == -1 && i == 299 && strcmp(err.code, "22012") == 0);
        nc_cursor_close(cur);
    }
    /* A cursor left unread is ended by the next statement: read after
     * that, an error, not an end that looks like its last row. */
    cur = nc_cursor_open(db, big, NULL, 0, 0, &err);
    CHECK(cur != NULL);
    r = nc_query(db, "SELECT 2", NULL, 0, &err);
    CHECK(r != NULL && nc_rows(r) == 1);
    nc_result_free(r);
    if (cur) CHECK(nc_cursor_next(cur, &err) == -1 && strstr(err.message, "another statement") != NULL);
    nc_cursor_close(cur);
    /* A cursor read to its end is not stopped by the next statement. */
    cur = nc_cursor_open(db, "SELECT 1", NULL, 0, 0, &err);
    CHECK(cur != NULL);
    if (cur) {
        CHECK(nc_cursor_next(cur, &err) == 1);
        CHECK(nc_cursor_next(cur, &err) == 0);
        nc_result_free(nc_query(db, "SELECT 2", NULL, 0, &err));
        CHECK(nc_cursor_next(cur, &err) == 0);
        nc_cursor_close(cur);
    }
    CHECK(nc_cursor_open(db, "SELECT 1; SELECT 2", NULL, 0, 10, &err) == NULL);
    CHECK(strcmp(err.code, "42601") == 0);
    CHECK(nc_status(db) == 0);
    nc_close(db);
}

static void columnar(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    nc_cursor *cur;
    char t[64], sql[512];
    size_t total = 0, batches = 0, len;
    int rc;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY, big BIGINT, f FLOAT, tx TEXT)", t);
    nc_result_free(nc_query(db, sql, NULL, 0, &err));
    snprintf(sql, sizeof sql,
             "INSERT INTO %s SELECT i, CASE WHEN i %% 3 <> 0 THEN i * 1000000000000 END, i / 8.0, 'v' || i "
             "FROM generate_series(1, 300) i",
             t);
    nc_result_free(nc_query(db, sql, NULL, 0, &err));
    snprintf(sql, sizeof sql, "SELECT id, big, f, tx FROM %s ORDER BY id", t);
    cur = nc_batches_open(db, sql, NULL, 0, 128, &err);
    CHECK(cur != NULL);
    if (cur) {
        CHECK(nc_columns(nc_cursor_result(cur)) == 4);
        while ((rc = nc_cursor_next(cur, &err)) == 1) {
            size_t n = nc_batch_rows(cur), i;
            const int32_t *ids = nc_batch_data(cur, 0, &len);
            const int64_t *big = nc_batch_data(cur, 1, NULL);
            const double *f = nc_batch_data(cur, 2, NULL);
            const uint32_t *off = nc_batch_offsets(cur, 3);
            const char *tx = nc_batch_data(cur, 3, NULL);
            CHECK(len == n * 4);
            CHECK(nc_batch_offsets(cur, 0) == NULL && nc_batch_validity(cur, 0) == NULL);
            for (i = 0; i < n; i++) {
                int id = (int)(total + i + 1);
                char want[16];
                CHECK(ids[i] == id);
                CHECK(nc_batch_is_null(cur, 1, i) == (id % 3 == 0));
                if (id % 3) CHECK(big[i] == (int64_t)id * 1000000000000LL);
                CHECK(f[i] == id / 8.0);
                snprintf(want, sizeof want, "v%d", id);
                CHECK(off[i + 1] - off[i] == strlen(want) && memcmp(tx + off[i], want, strlen(want)) == 0);
            }
            total += n;
            batches++;
        }
        CHECK(rc == 0 && total == 300 && batches == 3);
        CHECK(nc_count(nc_cursor_result(cur)) == 300);
        nc_cursor_close(cur);
    }
    /* An error after batches. */
    cur = nc_batches_open(db, "SELECT 1 / (250 - i) FROM generate_series(1, 400) i", NULL, 0, 100, &err);
    CHECK(cur != NULL);
    if (cur) {
        total = 0;
        while ((rc = nc_cursor_next(cur, &err)) == 1) total += nc_batch_rows(cur);
        CHECK(rc == -1 && total == 249 && strcmp(err.code, "22012") == 0);
        nc_cursor_close(cur);
    }
    nc_close(db);
}

static void copy_in(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], sql[256];
    int64_t n;
    nc_result *r;
    int i;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY, name TEXT)", t);
    nc_result_free(nc_query(db, sql, NULL, 0, &err));
    snprintf(sql, sizeof sql, "COPY %s FROM STDIN", t);
    {
        const char *d = "1\tone\n2\t\\N\n";
        n = nc_copy(db, sql, d, strlen(d), &err);
    }
    CHECK(n == 2);
    /* Streamed in pieces, CSV. */
    snprintf(sql, sizeof sql, "COPY %s FROM STDIN WITH (FORMAT csv)", t);
    CHECK(nc_copy_start(db, sql, &err) == 1);
    for (i = 3; i < 1003; i++) {
        char line[32];
        snprintf(line, sizeof line, "%d,\"n, %d\"\n", i, i);
        CHECK(nc_copy_write(db, line, strlen(line), &err) == 0);
    }
    CHECK(nc_copy_end(db, NULL, &err) == 1000);
    /* A bad row stores nothing; giving up fails the statement. */
    snprintf(sql, sizeof sql, "COPY %s FROM STDIN", t);
    CHECK(nc_copy(db, sql, "5000\tx\n1\tdup\n", strlen("5000\tx\n1\tdup\n"), &err) == -1);
    CHECK(strcmp(err.code, "23505") == 0 && strstr(err.message, "line 2") != NULL);
    CHECK(nc_copy_start(db, sql, &err) == 1);
    CHECK(nc_copy_write(db, "6000\tx\n", strlen("6000\tx\n"), &err) == 0);
    CHECK(nc_copy_end(db, "changed my mind", &err) == -1 && strcmp(err.code, "57014") == 0);
    CHECK(nc_copy(db, "COPY nope FROM STDIN", "", 0, &err) == -1 && strcmp(err.code, "42P01") == 0);
    /* A COPY through nc_query is refused, and the connection goes on. */
    CHECK(nc_query(db, sql, NULL, 0, &err) == NULL && strcmp(err.code, "57014") == 0);
    snprintf(sql, sizeof sql, "SELECT count(*) FROM %s", t);
    r = nc_query(db, sql, NULL, 0, &err);
    CHECK(r && nc_value_at(r, 0, 0)->as.integer == 1002);
    nc_result_free(r);
    nc_close(db);
}

/* Statements pipelined: each one's result in its place, a failure in
 * its place and the rest run, over many windows; execute_many all or
 * none. */
static void pipelines(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    char t[64], ins[160], sel[160], cnt[160];
    enum { N = 3000 };
    static nc_value keys[N + 1000][2];
    static nc_statement stmts[N + 3];
    static nc_result *results[N + 3];
    static nc_error errors[N + 3];
    nc_result *r;
    size_t i, at;
    int ok = 1;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(ins, sizeof ins, "CREATE TABLE %s (k INT PRIMARY KEY, v TEXT)", t);
    nc_result_free(must(db, ins, NULL, 0));
    snprintf(ins, sizeof ins, "INSERT INTO %s VALUES ($1, $2)", t);
    snprintf(sel, sizeof sel, "SELECT k FROM %s WHERE k = $1", t);
    snprintf(cnt, sizeof cnt, "SELECT count(*) FROM %s", t);
    for (i = 0; i < N; i++) {
        keys[i][0] = nc_int((int64_t)i);
        keys[i][1] = nc_text("x");
    }
    CHECK(nc_execute_many(db, ins, &keys[0][0], N, 2, &err) == N);
    CHECK(nc_status(db) == 0);

    /* Reads in reverse, with a failure, an empty text and two statements. */
    for (i = 0, at = 0; i < N + 3; i++) {
        if (i == 10) {
            stmts[i].sql = "SELECT * FROM nosuch";
        } else if (i == 20) {
            stmts[i].sql = "";
        } else if (i == 30) {
            stmts[i].sql = "SELECT 1; SELECT 2";
        } else {
            stmts[i].sql = sel;
            stmts[i].params = &keys[N - 1 - at][0];
            stmts[i].nparams = 1;
            at++;
            continue;
        }
        stmts[i].params = NULL;
        stmts[i].nparams = 0;
    }
    CHECK(nc_pipeline(db, stmts, N + 3, results, errors, &err) == 0);
    CHECK(results[10] == NULL && strcmp(errors[10].code, "42P01") == 0);
    CHECK(results[20] != NULL && nc_rows(results[20]) == 0 && strcmp(nc_command(results[20]), "") == 0);
    CHECK(results[30] != NULL && strcmp(text_of(results[30], 0, 0), "2") == 0);
    for (i = 0, at = 0; i < N + 3; i++) {
        if (i == 10 || i == 20 || i == 30) continue;
        if (!results[i] || nc_rows(results[i]) != 1 || nc_value_at(results[i], 0, 0)->as.integer != (int64_t)(N - 1 - at))
            ok = 0;
        at++;
    }
    CHECK(ok);
    for (i = 0; i < N + 3; i++) nc_result_free(results[i]);

    /* A duplicate key in the middle: none of them stays. */
    for (i = 0; i < 1000; i++) {
        keys[i][0] = nc_int((int64_t)(N + i));
        keys[i][1] = nc_text("y");
    }
    keys[500][0] = nc_int(10);
    CHECK(nc_execute_many(db, ins, &keys[0][0], 1000, 2, &err) == -1);
    CHECK(strcmp(err.code, "23505") == 0);
    CHECK(nc_status(db) == 0);
    r = must(db, cnt, NULL, 0);
    CHECK(r && strcmp(text_of(r, 0, 0), "3000") == 0);
    nc_result_free(r);
    nc_close(db);
}

#ifndef _WIN32
/* A transport of the test's own: a socket it connected, read and written
 * through nc_io (as the embedded edition's session is). */
static int io_closed;

static int io_send(void *context, const void *p, size_t n) {
    int fd = *(int *)context;
    while (n > 0) {
        ssize_t k = send(fd, p, n, 0);
        if (k <= 0) return -1;
        p = (const char *)p + k;
        n -= (size_t)k;
    }
    return 0;
}

static long io_recv(void *context, void *p, size_t n) { return (long)recv(*(int *)context, p, n, 0); }

static void io_close(void *context) {
    close(*(int *)context);
    io_closed++;
}

static void custom_transport(void) {
    nc_config cfg = config();
    nc_error err;
    struct addrinfo hints, *res = NULL;
    char port[16];
    int fd = -1;
    struct sockaddr_storage at;
    socklen_t at_len;
    nc_io io;
    nc_conn *db;
    nc_result *r;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    snprintf(port, sizeof port, "%u", (unsigned)cfg.port);
    CHECK(getaddrinfo(cfg.host, port, &hints, &res) == 0);
    if (!res) return;
    fd = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
    CHECK(fd >= 0 && connect(fd, res->ai_addr, res->ai_addrlen) == 0);
    memcpy(&at, res->ai_addr, res->ai_addrlen);
    at_len = res->ai_addrlen;
    freeaddrinfo(res);
    io.context = &fd;
    io.send = io_send;
    io.recv = io_recv;
    io.close = io_close;
    db = nc_connect_io(&cfg, &io, &err);
    CHECK(db != NULL);
    if (!db) return;
    r = must(db, "SELECT 40 + $1", (nc_value[]){nc_int(2)}, 1);
    CHECK(r && strcmp(text_of(r, 0, 0), "42") == 0);
    nc_result_free(r);
    /* Cancelled over a second transport of ours: early, the next statement
     * alone; by the driver itself, refused.  (A server from before
     * protocol 17 cancels nothing.) */
    if (!getenv("NUCLEUS_NO_CANCEL")) {
        nc_cancel_token *t = nc_cancel_token_new(db);
        int second = socket(at.ss_family, SOCK_STREAM, 0);
        nc_io other = io;
        CHECK(t != NULL && nc_cancel(t, &err) == -1 && strcmp(err.code, "0A000") == 0);
        CHECK(second >= 0 && connect(second, (struct sockaddr *)&at, at_len) == 0);
        other.context = &second;
        CHECK(nc_cancel_io(t, &other, &err) == 1 && io_closed == 1);
        CHECK(nc_query(db, "SELECT 1", NULL, 0, &err) == NULL && strcmp(err.code, "57014") == 0);
        nc_result_free(must(db, "SELECT 1", NULL, 0));
        nc_cancel_token_free(t);
        io_closed = 0;
    }
    nc_close(db);
    CHECK(io_closed == 1);
    /* No recv: refused, and what was given is closed. */
    io.recv = NULL;
    fd = -1;
    CHECK(nc_connect_io(&cfg, &io, &err) == NULL && io_closed == 2);
}
#else
static void custom_transport(void) {}
#endif

static size_t unhex(const char *s, uint8_t *out) {
    size_t n = 0;
    if (strcmp(s, "-") == 0) return 0;
    for (; s[0] && s[1]; s += 2) {
        unsigned v;
        sscanf(s, "%2x", &v);
        out[n++] = (uint8_t)v;
    }
    return n;
}

static void hex(const uint8_t *b, size_t n, char *out) {
    size_t i;
    for (i = 0; i < n; i++) sprintf(out + 2 * i, "%02x", b[i]);
    out[2 * n] = 0;
}

/* The format's vectors, shared by every driver (NUCLEUS_VECTORS:
 * drivers/encrypted-columns.txt), then a column through the database
 * (nucleus PLAN.md M14.30 K5). */
static void encrypted_columns(void) {
    const char *path = getenv("NUCLEUS_VECTORS");
    static char line[4096], got[2048];
    static uint8_t master[32], value[512], nonce[24], sealed[600], back[600];
    /* (At the root of the driver's own repository, nucleus-c; in
     * nucleus's, drivers/ holds it.) */
    FILE *f = path ? fopen(path, "r") : fopen("encrypted-columns.txt", "r");
    nc_column_key email, balance, phone;
    nc_error err;
    nc_config cfg = config();
    nc_conn *db;
    nc_result *r;
    char t[64], sql[256];
    int cases = 0;
    uint8_t m5a[32];
    if (!f && !path)
        f = fopen("drivers/encrypted-columns.txt", "r");
    CHECK(f != NULL);
    while (f && fgets(line, sizeof line, f)) {
        char name[64], kind[8], raw[600], hnonce[64], hsealed[1200], hindex[64];
        size_t len, blen;
        nc_column_key k;
        nc_plain_type type;
        int64_t i64;
        if (line[0] == '#') continue;
        if (strncmp(line, "master ", 7) == 0) {
            unhex(line + 7, master);
            continue;
        }
        if (sscanf(line, "%63s %7s %599s %63s %1199s %63s", name, kind, raw, hnonce, hsealed, hindex) != 6) continue;
        nc_column_key_init(&k, master, name);
        unhex(hnonce, nonce);
        type = strcmp(kind, "bytes") == 0 ? NC_PLAIN_BYTES : strcmp(kind, "text") == 0 ? NC_PLAIN_TEXT : NC_PLAIN_INT;
        if (type == NC_PLAIN_INT) {
            i64 = strtoll(raw, NULL, 10);
            memcpy(value, &i64, 8);
            len = 8;
        } else {
            len = unhex(raw, value);
        }
        CHECK(nc_encrypt(&k, type, value, len, nonce, sealed) == 0);
        hex(sealed, len + NC_COLUMN_OVERHEAD, got);
        CHECK(strcmp(got, hsealed) == 0);
        nc_blind_index(&k, type, value, len, back);
        hex(back, NC_BLIND_INDEX_LEN, got);
        CHECK(strcmp(got, hindex) == 0);
        CHECK(nc_decrypt(&k, sealed, len + NC_COLUMN_OVERHEAD, &type, back, &blen) == 0);
        CHECK(blen == len && memcmp(back, value, len) == 0);
        cases++;
    }
    if (f) fclose(f);
    CHECK(cases == 11);

    memset(m5a, 0x5a, 32);
    nc_column_key_init(&email, m5a, "users.email");
    nc_column_key_init(&balance, m5a, "users.balance");
    nc_column_key_init(&phone, m5a, "users.phone");
    {
        nc_plain_type type;
        size_t n;
        CHECK(nc_encrypt(&email, NC_PLAIN_TEXT, "x", 1, NULL, sealed) == 0);
        CHECK(nc_decrypt(&phone, sealed, 1 + NC_COLUMN_OVERHEAD, &type, back, &n) == -1);
        CHECK(nc_decrypt(&email, sealed, 1 + NC_COLUMN_OVERHEAD, &type, back, &n) == 0 && type == NC_PLAIN_TEXT);
        CHECK(strcmp((char *)back, "x") == 0);
    }
    db = nc_connect(&cfg, &err);
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id BIGINT PRIMARY KEY, email BYTEA, email_index BYTEA, balance BYTEA)", t);
    nc_result_free(must(db, sql, NULL, 0));
    {
        const char *who[3] = {"ann@example.com", "bob@example.com", "ann@example.com"};
        int64_t money[3] = {100, -5, 7};
        int i;
        snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1, $2, $3, $4)", t);
        for (i = 0; i < 3; i++) {
            uint8_t e[64], ix[NC_BLIND_INDEX_LEN], b[64];
            nc_value p[4];
            size_t n = strlen(who[i]);
            nc_encrypt(&email, NC_PLAIN_TEXT, who[i], n, NULL, e);
            nc_blind_index(&email, NC_PLAIN_TEXT, who[i], n, ix);
            nc_encrypt(&balance, NC_PLAIN_INT, &money[i], 8, NULL, b);
            p[0] = nc_int(i + 1);
            p[1] = nc_bytea(e, n + NC_COLUMN_OVERHEAD);
            p[2] = nc_bytea(ix, NC_BLIND_INDEX_LEN);
            p[3] = nc_bytea(b, 8 + NC_COLUMN_OVERHEAD);
            nc_result_free(must(db, sql, p, 4));
        }
    }
    {
        uint8_t ix[NC_BLIND_INDEX_LEN];
        nc_value p;
        nc_blind_index(&email, NC_PLAIN_TEXT, "ann@example.com", 15, ix);
        p = nc_bytea(ix, NC_BLIND_INDEX_LEN);
        snprintf(sql, sizeof sql, "SELECT id, email, balance FROM %s WHERE email_index = $1 ORDER BY id", t);
        r = must(db, sql, &p, 1);
        if (r) {
            nc_plain_type type;
            size_t n;
            int64_t money;
            const nc_value *v;
            CHECK(nc_rows(r) == 2);
            CHECK(nc_value_at(r, 0, 0)->as.integer == 1 && nc_value_at(r, 1, 0)->as.integer == 3);
            v = nc_value_at(r, 1, 1);
            CHECK(nc_decrypt(&email, v->as.bytes.ptr, v->as.bytes.len, &type, back, &n) == 0);
            CHECK(type == NC_PLAIN_TEXT && strcmp((char *)back, "ann@example.com") == 0);
            v = nc_value_at(r, 1, 2);
            CHECK(nc_decrypt(&balance, v->as.bytes.ptr, v->as.bytes.len, &type, back, &n) == 0);
            memcpy(&money, back, 8);
            CHECK(type == NC_PLAIN_INT && money == 7);
            nc_result_free(r);
        }
    }
    nc_close(db);
}

/* A sealed table's rows of a subject whose key its user holds open only
 * for a session that presents it (the k message, protocol 8). */
static void subject_key(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *admin = nc_connect(&cfg, &err), *other = nc_connect(&cfg, &err);
    char t[64], who[80], sql[256];
    uint8_t secret[32], wrong[32];
    nc_value p;
    nc_result *r;
    int i;
    CHECK(admin != NULL && other != NULL);
    if (!admin || !other) return;
    for (i = 0; i < 32; i++) secret[i] = (uint8_t)i;
    memset(wrong, 1, 32);
    table(t, sizeof t);
    snprintf(who, sizeof who, "%s-who", t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)", t);
    nc_result_free(must(admin, sql, NULL, 0));
    snprintf(sql, sizeof sql, "ALTER TABLE %s SET SUBJECT (owner)", t);
    nc_result_free(must(admin, sql, NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (1, $1, 'held')", t);
    p = nc_text(who);
    nc_result_free(must(admin, sql, &p, 1));
    CHECK(nc_hold_subject_key(admin, who, secret, &err) == 0);
    snprintf(sql, sizeof sql, "SELECT body FROM %s", t);
    CHECK(nc_query(other, sql, NULL, 0, &err) == NULL && strcmp(err.code, "28000") == 0);
    CHECK(nc_present_subject_key(other, who, wrong, &err) == -1 && strcmp(err.code, "28000") == 0);
    CHECK(nc_present_subject_key(other, who, secret, &err) == 0);
    r = must(other, sql, NULL, 0);
    if (r) {
        CHECK(nc_rows(r) == 1 && strcmp(text_of(r, 0, 0), "held") == 0);
        nc_result_free(r);
    }
    nc_close(admin);
    nc_close(other);
}

/* A request on a collection; its result, or NULL with err. */
static nc_result *doc(nc_conn *db, nc_document_op op, const char *c, const char *filter, const char *body,
                      unsigned flags, nc_error *err) {
    nc_document_request q = {0};
    q.op = op;
    q.collection = c;
    q.filter = filter;
    q.body = body;
    q.flags = flags;
    return nc_document(db, &q, err);
}

/* A collection's documents by MongoDB's requests (the O message, protocol 9). */
static void documents(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    nc_document_request q = {0};
    nc_result *r;
    char t[64], audit[80], sql[256];
    int commit;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(audit, sizeof audit, "%s_audit", t);
    snprintf(sql, sizeof sql, "CREATE COLLECTION %s", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "CREATE TABLE %s (n INT)", audit);
    nc_result_free(must(db, sql, NULL, 0));
    r = doc(db, NC_DOC_INSERT, t, NULL, "{\"_id\": 1, \"name\": \"ann\", \"age\": 34}", 0, &err);
    CHECK(r && nc_rows(r) == 1 && strcmp(text_of(r, 0, 0), "1") == 0);
    nc_result_free(r);
    r = doc(db, NC_DOC_INSERT, t, NULL,
            "[{\"_id\": 2, \"name\": \"bob\", \"age\": 25}, {\"_id\": 3, \"name\": \"cy\", \"age\": 40}]", 0, &err);
    CHECK(r && nc_rows(r) == 2 && strcmp(text_of(r, 1, 0), "3") == 0);
    nc_result_free(r);
    q.op = NC_DOC_FIND;
    q.collection = t;
    q.filter = "{\"age\": {\"$gte\": 25}}";
    q.body = "{\"name\": 1, \"_id\": 0}";
    q.sort = "{\"age\": -1}";
    q.skip = 1;
    q.limit = 1;
    r = nc_document(db, &q, &err);
    CHECK(r && nc_rows(r) == 1 && nc_column_type(r, 0) == NC_JSON && strcmp(text_of(r, 0, 0), "{\"name\": \"ann\"}") == 0);
    nc_result_free(r);
    r = doc(db, NC_DOC_COUNT, t, "{\"age\": {\"$gt\": 30}}", NULL, 0, &err);
    CHECK(r && strcmp(text_of(r, 0, 0), "2") == 0);
    nc_result_free(r);
    r = doc(db, NC_DOC_UPDATE, t, "{}", "{\"$max\": {\"age\": 30}}", NC_DOC_MANY, &err);
    CHECK(r && strcmp(text_of(r, 0, 0), "3") == 0 && strcmp(text_of(r, 0, 1), "1") == 0 &&
          nc_value_at(r, 0, 2)->type == NC_NULL);
    nc_result_free(r);
    r = doc(db, NC_DOC_UPDATE, t, "{\"name\": \"dan\"}", "{\"$set\": {\"age\": 5}}", NC_DOC_UPSERT, &err);
    CHECK(r && strcmp(text_of(r, 0, 0), "0") == 0 && nc_value_at(r, 0, 2)->type != NC_NULL);
    nc_result_free(r);
    r = doc(db, NC_DOC_REPLACE, t, "{\"_id\": 3}", "{\"name\": \"cyrus\"}", 0, &err);
    CHECK(r && strcmp(text_of(r, 0, 1), "1") == 0);
    nc_result_free(r);
    /* An update needs operators; a replacement has none. */
    CHECK(doc(db, NC_DOC_UPDATE, t, "{}", "{\"name\": \"x\"}", 0, &err) == NULL && strcmp(err.code, "22023") == 0);
    CHECK(doc(db, NC_DOC_REPLACE, t, "{}", "{\"$set\": {\"a\": 1}}", 0, &err) == NULL &&
          strcmp(err.code, "22023") == 0);
    r = doc(db, NC_DOC_DELETE, t, "{\"age\": {\"$gte\": 30}}", NULL, 0, &err);
    CHECK(r && nc_count(r) == 1);
    nc_result_free(r);
    r = doc(db, NC_DOC_DELETE, t, NULL, NULL, NC_DOC_MANY, &err);
    CHECK(r && nc_count(r) == 3);
    nc_result_free(r);
    /* In a transaction with a table: rolled back, then committed. */
    for (commit = 0; commit < 2; commit++) {
        nc_result_free(must(db, "BEGIN", NULL, 0));
        snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (1)", audit);
        nc_result_free(must(db, sql, NULL, 0));
        nc_result_free(doc(db, NC_DOC_INSERT, t, NULL, "{\"_id\": 9}", 0, &err));
        nc_result_free(must(db, commit ? "COMMIT" : "ROLLBACK", NULL, 0));
        r = doc(db, NC_DOC_COUNT, t, NULL, NULL, 0, &err);
        CHECK(r && strcmp(text_of(r, 0, 0), commit ? "1" : "0") == 0);
        nc_result_free(r);
        snprintf(sql, sizeof sql, "SELECT count(*) FROM %s", audit);
        r = must(db, sql, NULL, 0);
        CHECK(r && strcmp(text_of(r, 0, 0), commit ? "1" : "0") == 0);
        nc_result_free(r);
    }
    CHECK(doc(db, NC_DOC_COUNT, "c_nosuch", NULL, NULL, 0, &err) == NULL && strcmp(err.code, "42P01") == 0);
    nc_close(db);
}

/* The work on a batch: each entry's seq into the done table. */
static int record_done(nc_conn *c, const nc_result *entries, void *arg) {
    const char *done = arg;
    char sql[160];
    size_t i;
    nc_error err;
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1)", done);
    for (i = 0; i < nc_rows(entries); i++) {
        nc_value p = *nc_value_at(entries, i, 0);
        nc_result *r = nc_query(c, sql, &p, 1, &err);
        if (!r) return 1;
        nc_result_free(r);
    }
    return 0;
}

/* Work that does something, then fails. */
static int failing_work(nc_conn *c, const nc_result *entries, void *arg) {
    char sql[160];
    nc_error err;
    nc_result *r;
    (void)entries;
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (99)", (const char *)arg);
    r = nc_query(c, sql, NULL, 0, &err);
    if (r) nc_result_free(r);
    return 1;
}

/* A stream appended, a group's batches processed exactly once with their
 * work, waits (the w message, protocol 10). */
static void streams(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    nc_result *r;
    char t[64], done[80], sql[256];
    int i;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(done, sizeof done, "%s_done", t);
    snprintf(sql, sizeof sql, "CREATE STREAM %s (n INT)", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "CREATE TABLE %s (seq BIGINT PRIMARY KEY)", done);
    nc_result_free(must(db, sql, NULL, 0));
    CHECK(nc_wait_stream(db, t, 0, 20, &err) == 0);
    snprintf(sql, sizeof sql, "INSERT INTO %s (n) VALUES ($1)", t);
    for (i = 0; i < 5; i++) {
        nc_value p = nc_int(i);
        nc_result_free(must(db, sql, &p, 1));
    }
    CHECK(nc_wait_stream(db, t, 0, 20, &err) == 5);
    CHECK(nc_stream_process(db, t, "workers", 3, 0, record_done, done, &err) == 3);
    CHECK(nc_stream_process(db, t, "workers", 3, 0, record_done, done, &err) == 2);
    CHECK(nc_stream_process(db, t, "workers", 3, 20, record_done, done, &err) == 0);
    snprintf(sql, sizeof sql, "SELECT count(*), min(seq), max(seq) FROM %s", done);
    r = must(db, sql, NULL, 0);
    CHECK(r && strcmp(text_of(r, 0, 0), "5") == 0 && strcmp(text_of(r, 0, 1), "1") == 0 &&
          strcmp(text_of(r, 0, 2), "5") == 0);
    nc_result_free(r);
    /* The work failing: all rolled back. */
    snprintf(sql, sizeof sql, "INSERT INTO %s (n) VALUES (9)", t);
    nc_result_free(must(db, sql, NULL, 0));
    CHECK(nc_stream_process(db, t, "workers", 10, 0, failing_work, done, &err) == -1 &&
          strcmp(err.code, "38000") == 0);
    CHECK(nc_status(db) == 0);
    snprintf(sql, sizeof sql, "SELECT count(*), stream_position('%s', 'workers') FROM %s", t, done);
    r = must(db, sql, NULL, 0);
    CHECK(r && strcmp(text_of(r, 0, 0), "5") == 0 && strcmp(text_of(r, 0, 1), "5") == 0);
    nc_result_free(r);
    CHECK(nc_wait_stream(db, "c_nosuch", 0, 10, &err) == -1 && strcmp(err.code, "42P01") == 0);
    nc_close(db);
}

/* A task's work: its id recorded; a "bad" task refused. */
static int task_work(nc_conn *c, const nc_result *tasks, size_t row, void *arg) {
    char sql[160];
    nc_error err;
    nc_result *r;
    nc_value id = *nc_value_at(tasks, row, 0);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES ($1)", (const char *)arg);
    r = nc_query(c, sql, &id, 1, &err);
    if (!r) return 1;
    nc_result_free(r);
    return strcmp(text_of(tasks, row, 2), "bad") == 0;
}

/* A queue's tasks each done exactly once with their work, a refused one
 * retried and then a dead letter, a lease given. */
static void queues(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    nc_result *r;
    char t[64], worked[80], sql[256];
    int64_t finished = 0;
    int i;
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(worked, sizeof worked, "%s_worked", t);
    snprintf(sql, sizeof sql,
             "CREATE QUEUE %s (kind TEXT NOT NULL) WITH (max_attempts = 2, backoff = '1 millisecond')", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id BIGINT PRIMARY KEY)", worked);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s (kind) VALUES ('a'), ('bad'), ('c'), ('d'), ('e')", t);
    nc_result_free(must(db, sql, NULL, 0));
    /* A lease given: the first task taken alone. */
    CHECK(nc_queue_process(db, t, 1, 60000, task_work, worked, &err) == 1);
    for (i = 0; i < 2000; i++) {
        int64_t n = nc_queue_process(db, t, 3, 0, task_work, worked, &err);
        CHECK(n >= 0);
        if (n < 0) break;
        finished += n;
        snprintf(sql, sizeof sql, "SELECT count(*) FROM %s", t);
        r = must(db, sql, NULL, 0);
        n = r ? strcmp(text_of(r, 0, 0), "0") : 0;
        nc_result_free(r);
        if (n == 0) break;
    }
    CHECK(finished == 3);
    CHECK(nc_status(db) == 0);
    snprintf(sql, sizeof sql, "SELECT count(*) FROM %s", worked);
    r = must(db, sql, NULL, 0);
    CHECK(r && strcmp(text_of(r, 0, 0), "4") == 0);
    nc_result_free(r);
    snprintf(sql, sizeof sql, "SELECT kind, attempts, error FROM %s_dead", t);
    r = must(db, sql, NULL, 0);
    CHECK(r && nc_rows(r) == 1 && strcmp(text_of(r, 0, 0), "bad") == 0 && strcmp(text_of(r, 0, 1), "2") == 0 &&
          strcmp(text_of(r, 0, 2), "the work on the task failed") == 0);
    nc_result_free(r);
    CHECK(nc_queue_process(db, "c_nosuch", 1, 0, task_work, worked, &err) == -1 && strcmp(err.code, "42P01") == 0);
    nc_close(db);
}

/* A live query: its first result, a batch per change, its end. */
static void live_queries(void) {
    nc_error err;
    nc_config cfg = config();
    nc_conn *db = nc_connect(&cfg, &err);
    nc_result *r;
    nc_value p = nc_bool(0);
    char t[64], sql[256];
    CHECK(db != NULL);
    if (!db) return;
    table(t, sizeof t);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id INT PRIMARY KEY, title TEXT, done BOOLEAN)", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (1, 'a', false), (2, 'b', true)", t);
    nc_result_free(must(db, sql, NULL, 0));
    snprintf(sql, sizeof sql, "SELECT id, title FROM %s WHERE done = $1 ORDER BY id", t);
    r = nc_subscribe(db, "c_live", sql, &p, 1, &err);
    CHECK(r && nc_columns(r) == 4 && strcmp(nc_column_name(r, 0), "nc_ts") == 0 &&
          strcmp(nc_column_name(r, 1), "nc_diff") == 0 && nc_rows(r) == 1 &&
          strcmp(text_of(r, 0, 1), "1") == 0 && strcmp(text_of(r, 0, 3), "a") == 0);
    nc_result_free(r);
    r = nc_changes(db, "c_live", 0, &err);
    CHECK(r && nc_rows(r) == 0);
    nc_result_free(r);
    snprintf(sql, sizeof sql, "UPDATE %s SET title = 'A' WHERE id = 1", t);
    nc_result_free(must(db, sql, NULL, 0));
    r = nc_changes(db, "c_live", 1000, &err);
    CHECK(r && nc_rows(r) == 2 && strcmp(text_of(r, 0, 1), "-1") == 0 && strcmp(text_of(r, 0, 3), "a") == 0 &&
          strcmp(text_of(r, 1, 1), "1") == 0 && strcmp(text_of(r, 1, 3), "A") == 0);
    nc_result_free(r);
    CHECK(nc_unsubscribe(db, "c_live", &err) == 0);
    CHECK(nc_changes(db, "c_live", 0, &err) == NULL && strcmp(err.code, "42704") == 0);
    CHECK(nc_unsubscribe(db, "c_live", &err) == -1 && strcmp(err.code, "42704") == 0);
    nc_close(db);
}

/* Targets against the one server (a primary): a replica asked for is
 * refused, preferred falls back to the primary, any takes it. */
static void targets(void) {
    nc_config cfg = config();
    nc_error err;
    nc_conn *c;
    cfg.target = "replica";
    c = nc_connect(&cfg, &err);
    CHECK(c == NULL && strstr(err.message, "is a primary") != NULL);
    cfg.target = "prefer-replica";
    c = nc_connect(&cfg, &err);
    CHECK(c != NULL);
    if (c) {
        CHECK(nc_role(c) == NC_ROLE_PRIMARY);
        nc_close(c);
    }
    cfg.target = "any";
    c = nc_connect(&cfg, &err);
    CHECK(c != NULL);
    if (c) {
        nc_result_free(must(c, "SELECT 1", NULL, 0));
        nc_close(c);
    }
    cfg.target = "neither";
    CHECK(nc_connect(&cfg, &err) == NULL && strcmp(err.code, "22023") == 0);
}

/* A cluster (scripts/cluster-tests.sh: NUCLEUS_CLUSTER, the primary first,
 * and its process NUCLEUS_CLUSTER_PRIMARY_PID): settling on the target
 * whatever the order, reading one's writes on a replica by the commit
 * token, and finding the new primary after the primary is killed. */
static int cluster(void) {
#ifdef _WIN32
    return 0;
#else
    const char *list = getenv("NUCLEUS_CLUSTER"), *pid = getenv("NUCLEUS_CLUSTER_PRIMARY_PID");
    char first[256], host[256], name[64], sql[256];
    const char *comma, *colon;
    nc_config cfg = nc_default_config();
    nc_conn *writer, *reader, *stale, *txn, *undo;
    nc_config one = nc_default_config();
    nc_error err;
    nc_result *r;
    uint64_t token;
    uint16_t primary_port;
    int i, ok = 0;
    if (!list || !pid) return 0;
    /* The primary is the first; start from the last. */
    comma = strchr(list, ',');
    snprintf(first, sizeof first, "%.*s", (int)(comma - list), list);
    colon = strrchr(first, ':');
    primary_port = (uint16_t)atoi(colon + 1);
    snprintf(host, sizeof host, "%s", strrchr(list, ',') + 1);
    colon = strrchr(host, ':');
    cfg.port = (uint16_t)atoi(colon + 1);
    host[colon - host] = 0;
    cfg.host = host;
    cfg.hosts = list;
    cfg.failover_timeout_ms = 30000;
    writer = nc_connect(&cfg, &err);
    if (!writer) {
        fprintf(stderr, "cluster: %s\n", err.message);
        return 1;
    }
    CHECK(nc_server_port(writer) == primary_port);
    CHECK(nc_role(writer) == NC_ROLE_PRIMARY);
    txn = nc_connect(&cfg, &err);
    undo = nc_connect(&cfg, &err);
    CHECK(txn != NULL && undo != NULL);
    if (!txn || !undo) return 1;
    /* The reader from the primary (all on 127.0.0.1 here): passed by. */
    cfg.target = "replica";
    cfg.port = primary_port;
    reader = nc_connect(&cfg, &err);
    CHECK(reader != NULL);
    if (!reader) return 1;
    CHECK(nc_role(reader) == NC_ROLE_REPLICA);
    CHECK(nc_server_port(reader) != primary_port);
    table(name, sizeof name);
    snprintf(sql, sizeof sql, "CREATE TABLE %s (id bigint PRIMARY KEY)", name);
    nc_result_free(must(writer, sql, NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (1)", name);
    nc_result_free(must(writer, sql, NULL, 0));
    token = nc_last_commit(writer);
    CHECK(token > 0);
    CHECK(nc_wait_commit(reader, token, 5000, &err) == 1);
    snprintf(sql, sizeof sql, "SELECT count(*) FROM %s", name);
    r = must(reader, sql, NULL, 0);
    if (r) CHECK(strcmp(text_of(r, 0, 0), "1") == 0);
    nc_result_free(r);
    /* The token outlives the session (a new one's starts at 0). */
    token = nc_last_commit(reader);
    CHECK(nc_reconnect(reader, &err) == 0);
    CHECK(nc_last_commit(reader) == token);
    /* Two inside a transaction block when the primary dies. */
    nc_result_free(must(txn, "BEGIN", NULL, 0));
    nc_result_free(must(undo, "BEGIN", NULL, 0));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (100)", name);
    nc_result_free(must(txn, sql, NULL, 0));
    token = nc_last_commit(writer);
    /* A connection to the primary alone, left behind by the failover. */
    one.host = "127.0.0.1";
    one.port = primary_port;
    stale = nc_connect(&one, &err);
    CHECK(stale != NULL);
    /* The primary killed: a statement fails (its outcome unknown) or
     * runs on the new primary; the next does. */
    kill((pid_t)atoi(pid), SIGKILL);
    for (i = 2; i < 5 && !ok; i++) {
        snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (%d)", name, i);
        r = nc_query(writer, sql, NULL, 0, &err);
        ok = r != NULL;
        if (!r) fprintf(stderr, "cluster: after the kill: %s (%s)\n", err.message, err.code);
        nc_result_free(r);
    }
    CHECK(ok);
    CHECK(nc_server_port(writer) != primary_port);
    CHECK(nc_role(writer) == NC_ROLE_PRIMARY);
    CHECK(nc_last_commit(writer) > token);
    /* The transaction block went with its connection: the statement that
     * finds it gone fails, the next is refused (not run alone on the new
     * primary), the one after runs there.  A ROLLBACK passes. */
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (101)", name);
    CHECK(nc_query(txn, sql, NULL, 0, &err) == NULL && strcmp(err.code, "08006") == 0);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (102)", name);
    CHECK(nc_query(txn, sql, NULL, 0, &err) == NULL && strcmp(err.code, "08007") == 0);
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (103)", name);
    nc_result_free(must(txn, sql, NULL, 0));
    CHECK(nc_server_port(txn) == nc_server_port(writer));
    snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (104)", name);
    CHECK(nc_query(undo, sql, NULL, 0, &err) == NULL && strcmp(err.code, "08006") == 0);
    nc_result_free(must(undo, " rollback", NULL, 0));
    snprintf(sql, sizeof sql, "SELECT count(*) FROM %s WHERE id >= 100", name);
    r = must(writer, sql, NULL, 0);
    if (r) CHECK(strcmp(text_of(r, 0, 0), "1") == 0);
    nc_result_free(r);
    nc_close(txn);
    nc_close(undo);
    /* The new primary alone: the last replica killed, it loses its lease
     * and refuses writes (25006). A statement refused so is run again on
     * the primary looked for anew — there is none, so after the failover
     * timeout the error says that, not the refusal. */
    {
        const char *pids = getenv("NUCLEUS_CLUSTER_PIDS"), *at = list;
        long pid_of[3] = {0, 0, 0};
        int port_of[3] = {0, 0, 0}, n = 0, other = -1, refused = 0;
        nc_conn *lone;
        while (n < 3 && at) {
            port_of[n++] = atoi(strchr(at, ':') + 1);
            at = strchr(at, ',');
            if (at) at++;
        }
        for (n = 0, at = pids; n < 3 && at; n++) {
            pid_of[n] = atol(at);
            at = strchr(at, ',');
            if (at) at++;
        }
        for (n = 1; n < 3; n++)
            if (port_of[n] != nc_server_port(writer)) other = n;
        cfg.target = "primary";
        cfg.failover_timeout_ms = 1500;
        lone = nc_connect(&cfg, &err);
        CHECK(lone != NULL && other > 0 && pid_of[other] > 0);
        if (lone && other > 0 && pid_of[other] > 0) {
            CHECK(nc_server_port(lone) == nc_server_port(writer));
            kill((pid_t)pid_of[other], SIGKILL);
            for (i = 0; i < 100 && !refused; i++) {
                struct timespec pause = {0, 100000000L};
                snprintf(sql, sizeof sql, "INSERT INTO %s VALUES (%d)", name, 1000 + i);
                r = nc_query(lone, sql, NULL, 0, &err);
                if (!r) refused = 1;
                nc_result_free(r);
                if (!refused) nanosleep(&pause, NULL);
            }
            CHECK(refused && strcmp(err.code, "25006") != 0);
            if (refused) fprintf(stderr, "cluster: alone: %s (%s)\n", err.message, err.code);
        }
        if (lone) nc_close(lone);
    }
    /* The stale connection: its statement fails, and closing it (a Bye
     * sent to a reset connection) raises no SIGPIPE, which would end the
     * program. */
    if (stale) {
        struct timespec settle = {0, 200000000L};
        CHECK(nc_query(stale, "SELECT 1", NULL, 0, &err) == NULL);
        nanosleep(&settle, NULL); /* the server's reset arrives */
        nc_close(stale);
    }
    nc_close(reader);
    nc_close(writer);
    if (failures) {
        fprintf(stderr, "%d check(s) failed\n", failures);
        return 1;
    }
    printf("libnucleus: the cluster checks passed\n");
    return 0;
#endif
}

static const char *const LONG_QUERY =
    "SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b WHERE a.a + b.b = -1";

#ifndef _WIN32
static void *cancel_soon(void *arg) {
    nc_error err;
    struct timespec t = {0, 200 * 1000 * 1000};
    nanosleep(&t, NULL);
    CHECK(nc_cancel(arg, &err) == 1);
    return NULL;
}
#endif

/* A running statement cancelled; a cancellation stops its own alone. */
static void cancellation_on(const nc_config *cfg) {
    nc_error err;
    nc_conn *db = nc_connect(cfg, &err);
    nc_cancel_token *first, *next;
    CHECK(db != NULL);
    if (!db) return;
    first = nc_cancel_token_new(db);
    CHECK(first != NULL);
    if (first) {
#ifndef _WIN32
        pthread_t thread;
        pthread_create(&thread, NULL, cancel_soon, first);
        CHECK(nc_query(db, LONG_QUERY, NULL, 0, &err) == NULL);
        CHECK(strcmp(err.code, "57014") == 0);
        pthread_join(thread, NULL);
#else
        nc_result_free(must(db, "SELECT 1", NULL, 0));
#endif
        /* The session goes on; late, it stops nothing. */
        CHECK(nc_status(db) == 0);
        nc_result_free(must(db, "SELECT 1", NULL, 0));
        CHECK(nc_cancel(first, &err) == 0);
        /* Early: the next statement, not the one after it. */
        next = nc_cancel_token_new(db);
        CHECK(nc_cancel(next, &err) == 1);
        CHECK(nc_query(db, "SELECT 1", NULL, 0, &err) == NULL);
        CHECK(strcmp(err.code, "57014") == 0);
        nc_result_free(must(db, "SELECT 1", NULL, 0));
        nc_cancel_token_free(next);
    }
    nc_cancel_token_free(first);
    nc_close(db);
}

static void cancellation(void) {
    nc_config cfg = config();
    const char *path = getenv("NUCLEUS_SOCKET"), *ca = getenv("NUCLEUS_TLS_CA");
    if (getenv("NUCLEUS_NO_CANCEL")) return; /* a server from before protocol 17 */
    cancellation_on(&cfg);
    if (ca && nc_tls_supported()) {
        cfg.tls_ca = ca;
        cancellation_on(&cfg);
        cfg.tls_ca = NULL;
    }
#ifndef _WIN32
    if (path) {
        cfg.host = path;
        cancellation_on(&cfg);
    }
#else
    (void)path;
#endif
}

/* Another database of the server (from 0.5.0): entered by its name. */
static void databases(void) {
    nc_error err;
    nc_config cfg = config();
    char shop[64], sql[160];
    nc_conn *here = nc_connect(&cfg, &err), *there;
    nc_result *r;
    CHECK(here);
    if (!here) return;
    table(shop, sizeof shop);
    snprintf(sql, sizeof sql, "CREATE DATABASE %s", shop);
    r = nc_query(here, sql, NULL, 0, &err);
    if (!r) {
        CHECK(!strcmp(err.code, "42601")); /* a server from before 0.5.0 */
        nc_close(here);
        return;
    }
    nc_result_free(r);
    cfg.database = shop;
    there = nc_connect(&cfg, &err);
    CHECK(there);
    if (there) {
        r = must(there, "SELECT current_database()", NULL, 0);
        if (r) CHECK(!strcmp(text_of(r, 0, 0), shop));
        nc_result_free(r);
        nc_result_free(must(there, "CREATE TABLE sold (name TEXT)", NULL, 0));
        nc_result_free(must(there, "INSERT INTO sold VALUES ('Tihany')", NULL, 0));
        CHECK(!nc_query(here, "SELECT * FROM sold", NULL, 0, &err) && !strcmp(err.code, "42P01"));
        nc_close(there);
        snprintf(sql, sizeof sql, "SELECT name FROM %s.public.sold", shop);
        r = must(here, sql, NULL, 0);
        if (r) CHECK(!strcmp(text_of(r, 0, 0), "Tihany"));
        nc_result_free(r);
    }
    snprintf(sql, sizeof sql, "DROP DATABASE %s WITH (FORCE)", shop);
    nc_result_free(must(here, sql, NULL, 0));
    nc_close(here);
}

int main(void) {
    if (getenv("NUCLEUS_CLUSTER")) return cluster();
    types_both_ways();
    texts();
    errors_and_transactions();
    uuids();
    vectors();
    json();
    sparse_vectors();
    core_types();
    authentication();
    databases();
    unix_socket();
    tls();
    token();
    impostor();
    directory();
    cursors();
    columnar();
    copy_in();
    pipelines();
    custom_transport();
    encrypted_columns();
    subject_key();
    documents();
    streams();
    queues();
    live_queries();
    cancellation();
    targets();
    if (failures) {
        fprintf(stderr, "%d check(s) failed\n", failures);
        return 1;
    }
    printf("libnucleus: all checks passed\n");
    return 0;
}
