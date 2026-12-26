/* SPDX-FileCopyrightText: 2026 Dávid Sárosi */
/* SPDX-License-Identifier: MIT */

/* libnucleus: see nucleus.h. */
#if defined(__APPLE__) && !defined(_DARWIN_C_SOURCE)
/* SO_NOSIGPIPE, which strict POSIX hides there. */
#define _DARWIN_C_SOURCE
#endif
#if !defined(_WIN32) && !defined(_POSIX_C_SOURCE)
#define _POSIX_C_SOURCE 200112L
#endif
#if defined(_WIN32) && !defined(_CRT_RAND_S)
#define _CRT_RAND_S /* rand_s, for SCRAM's nonce; before <stdlib.h> */
#endif

#include "nucleus.h"

#include <limits.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef NC_WITH_OPENSSL
#include <openssl/err.h>
#include <openssl/ssl.h>
#include <openssl/x509v3.h>
#endif

#ifdef _WIN32
#include <winsock2.h>
#include <ws2tcpip.h>
typedef SOCKET nc_socket;
#define NC_BAD_SOCKET INVALID_SOCKET
#define nc_closesocket closesocket
#else
#include <arpa/inet.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/types.h>
#include <signal.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#if defined(NC_WITH_OPENSSL) && !defined(SO_NOSIGPIPE)
#include <pthread.h>
#endif
typedef int nc_socket;
#define NC_BAD_SOCKET (-1)
#define nc_closesocket close
#endif

/* Bytes a connection reads from its socket at a time. */
#define NC_READ_BUFFER (64u << 10)

struct nc_conn {
    nc_socket sock;
    nc_io io; /* io.send set: the bytes go through it, not a socket */
    int dialed;       /* io is the configuration's dial's */
    int secure;       /* ... and encrypted; its channel binding: */
    unsigned char binding[64];
    unsigned binding_len;
    char address[64]; /* ... and where it went */
#ifdef NC_WITH_OPENSSL
    SSL *ssl; /* NULL: plain TCP */
    SSL_CTX *ssl_ctx;
#endif
    int status;
    char server[128];
    uint32_t session;
    unsigned char secret[16]; /* the session's, for a cancellation (version 17) */
    uint64_t requests;        /* Q, O, w and k messages sent, as the server counts them */
    nc_config *made;          /* what it connected with (no password), for nc_cancel_token */
    int version;       /* the protocol version agreed with the server */
    nc_cursor *active; /* a cursor the server is still sending */
    /* A message read starting a COPY that did not take data. */
    char copy_kind;
    unsigned char *copy_body;
    size_t copy_len;
    /* What was received and not yet read: one recv for many frames. */
    unsigned char in[NC_READ_BUFFER];
    size_t in_at, in_len;
    /* A cluster (protocol version 12). */
    int role;             /* NC_ROLE_*, -1 unknown */
    uint64_t last_commit; /* the newest commit token a Ready brought */
    size_t answered;      /* statements the last Q ran ('K's) */
    int broken;           /* the connection failed: reconnect first */
    int lost_txn;         /* ...inside a transaction block: refuse the next */
    nc_config *again;     /* the configuration kept, with several hosts */
    char at_host[256];    /* the server settled on */
    uint16_t at_port;
};

typedef struct {
    char *name;
    nc_type type;
    nc_type element;
    char *type_name; /* NC_UUID, NC_EXT */
} nc_column;

struct nc_result {
    nc_column *columns;
    size_t ncolumns;
    nc_value *values; /* rows × columns */
    size_t nrows, cap_rows;
    char *command;
    uint64_t count;
};

/* ----------------------------------------------------------------- errors */

static void set_error(nc_error *err, const char *code, const char *fmt, ...) {
    va_list ap;
    if (!err) return;
    snprintf(err->code, sizeof err->code, "%s", code ? code : "");
    err->hint[0] = '\0';
    va_start(ap, fmt);
    vsnprintf(err->message, sizeof err->message, fmt, ap);
    va_end(ap);
}

/* ---------------------------------------------------------------- buffers */

typedef struct {
    unsigned char *b;
    size_t len, cap;
    int failed;
} buf;

static void put(buf *w, const void *p, size_t n) {
    if (w->failed) return;
    if (w->len + n > w->cap) {
        size_t cap = w->cap ? w->cap * 2 : 256;
        unsigned char *nb;
        while (cap < w->len + n) cap *= 2;
        nb = realloc(w->b, cap);
        if (!nb) {
            w->failed = 1;
            return;
        }
        w->b = nb;
        w->cap = cap;
    }
    memcpy(w->b + w->len, p, n);
    w->len += n;
}

static void put_u8(buf *w, unsigned v) {
    unsigned char c = (unsigned char)v;
    put(w, &c, 1);
}

static void put_le(buf *w, uint64_t v, int n) {
    unsigned char b[8];
    int i;
    for (i = 0; i < n; i++) b[i] = (unsigned char)(v >> (8 * i));
    put(w, b, (size_t)n);
}

static void put_str(buf *w, const char *s) {
    size_t n = s ? strlen(s) : 0;
    put_le(w, n, 4);
    put(w, s ? s : "", n);
}

static void put_ext(buf *w, const char *name, const void *data, size_t len) {
    put_u8(w, NC_EXT);
    put_str(w, name);
    put_le(w, len, 4);
    put(w, data, len);
}

static int put_value(buf *w, const nc_value *v) {
    size_t i;
    if (v->type == NC_UUID) {
        put_ext(w, "uuid", v->as.uuid.bytes, 16);
        return 0;
    }
    if (v->type == NC_EXT) {
        put_ext(w, v->as.ext.type_name, v->as.ext.data, v->as.ext.len);
        return 0;
    }
    if (v->type == NC_JSON) {
        put_ext(w, "json", (const uint8_t *)v->as.text.ptr, v->as.text.len);
        return 0;
    }
    if (v->type == NC_VECTOR) {
        put_u8(w, NC_EXT);
        put_str(w, "vector");
        put_le(w, 4 * v->as.vector.len, 4);
        for (i = 0; i < v->as.vector.len; i++) {
            uint32_t bits;
            memcpy(&bits, &v->as.vector.ptr[i], 4);
            put_le(w, bits, 4);
        }
        return 0;
    }
    if (v->type == NC_SPARSEVEC) {
        put_u8(w, NC_EXT);
        put_str(w, "sparsevec");
        put_le(w, 8 + 8 * v->as.sparse.nnz, 4);
        put_le(w, v->as.sparse.dims, 4);
        put_le(w, v->as.sparse.nnz, 4);
        for (i = 0; i < v->as.sparse.nnz; i++) put_le(w, v->as.sparse.indices[i], 4);
        for (i = 0; i < v->as.sparse.nnz; i++) {
            uint32_t bits;
            memcpy(&bits, &v->as.sparse.values[i], 4);
            put_le(w, bits, 4);
        }
        return 0;
    }
    put_u8(w, (unsigned)v->type);
    switch (v->type) {
    case NC_NULL: break;
    case NC_BOOL: put_u8(w, v->as.boolean ? 1 : 0); break;
    case NC_INT: put_le(w, (uint64_t)v->as.integer, 8); break;
    case NC_SMALLINT: put_le(w, (uint16_t)v->as.integer, 2); break;
    case NC_INTEGER: put_le(w, (uint32_t)v->as.integer, 4); break;
    case NC_REAL: {
        uint32_t bits;
        memcpy(&bits, &v->as.real4, 4);
        put_le(w, bits, 4);
        break;
    }
    case NC_BYTEA:
        put_le(w, v->as.bytes.len, 4);
        put(w, v->as.bytes.ptr, v->as.bytes.len);
        break;
    case NC_TIME: put_le(w, (uint64_t)v->as.time, 8); break;
    case NC_INET:
    case NC_CIDR:
        put_u8(w, v->as.net.family);
        put_u8(w, v->as.net.bits);
        put(w, v->as.net.addr, v->as.net.family == 4 ? 4 : 16);
        break;
    case NC_FLOAT: {
        uint64_t bits;
        memcpy(&bits, &v->as.real, 8);
        put_le(w, bits, 8);
        break;
    }
    case NC_TEXT:
        put_le(w, v->as.text.len, 4);
        put(w, v->as.text.ptr, v->as.text.len);
        break;
    case NC_NUMERIC:
        put_le(w, v->as.numeric.lo, 8);
        put_le(w, (uint64_t)v->as.numeric.hi, 8);
        put_u8(w, v->as.numeric.scale);
        break;
    case NC_DATE: put_le(w, (uint32_t)v->as.date, 4); break;
    case NC_TIMESTAMP:
    case NC_TIMESTAMPTZ: put_le(w, (uint64_t)v->as.timestamp, 8); break;
    case NC_INTERVAL:
        put_le(w, (uint32_t)v->as.interval.months, 4);
        put_le(w, (uint32_t)v->as.interval.days, 4);
        put_le(w, (uint64_t)v->as.interval.micros, 8);
        break;
    case NC_ARRAY:
        put_le(w, v->as.array.len, 4);
        for (i = 0; i < v->as.array.len; i++)
            if (put_value(w, &v->as.array.items[i]) != 0) return -1;
        break;
    default: return -1;
    }
    return 0;
}

typedef struct {
    const unsigned char *b;
    size_t len, at;
    int bad;
} reader;

static const unsigned char *take(reader *r, size_t n) {
    const unsigned char *p;
    if (r->bad || r->at + n > r->len) {
        r->bad = 1;
        return NULL;
    }
    p = r->b + r->at;
    r->at += n;
    return p;
}

static uint64_t get_le(reader *r, int n) {
    const unsigned char *p = take(r, (size_t)n);
    uint64_t v = 0;
    int i;
    if (!p) return 0;
    for (i = 0; i < n; i++) v |= (uint64_t)p[i] << (8 * i);
    return v;
}

static char *get_str(reader *r) {
    size_t n = (size_t)get_le(r, 4);
    const unsigned char *p = take(r, n);
    char *s;
    if (!p) return NULL;
    s = malloc(n + 1);
    if (!s) {
        r->bad = 1;
        return NULL;
    }
    memcpy(s, p, n);
    s[n] = 0;
    return s;
}

static void free_value(nc_value *v) {
    size_t i;
    if (v->type == NC_TEXT || v->type == NC_JSON) free((void *)v->as.text.ptr);
    if (v->type == NC_BYTEA) free((void *)v->as.bytes.ptr);
    if (v->type == NC_EXT) {
        free((void *)v->as.ext.type_name);
        free((void *)v->as.ext.data);
    }
    if (v->type == NC_VECTOR) free((void *)v->as.vector.ptr);
    if (v->type == NC_SPARSEVEC) {
        free((void *)v->as.sparse.indices);
        free((void *)v->as.sparse.values);
    }
    if (v->type == NC_ARRAY) {
        for (i = 0; i < v->as.array.len; i++) free_value((nc_value *)&v->as.array.items[i]);
        free((void *)v->as.array.items);
    }
    v->type = NC_NULL;
}

static int get_value(reader *r, nc_value *v) {
    unsigned tag = (unsigned)get_le(r, 1);
    memset(v, 0, sizeof *v);
    v->type = (nc_type)tag;
    switch (tag) {
    case NC_NULL: break;
    case NC_BOOL: v->as.boolean = get_le(r, 1) != 0; break;
    case NC_INT: v->as.integer = (int64_t)get_le(r, 8); break;
    case NC_SMALLINT: v->as.integer = (int16_t)(uint16_t)get_le(r, 2); break;
    case NC_INTEGER: v->as.integer = (int32_t)(uint32_t)get_le(r, 4); break;
    case NC_REAL: {
        uint32_t bits = (uint32_t)get_le(r, 4);
        memcpy(&v->as.real4, &bits, 4);
        break;
    }
    case NC_BYTEA: {
        size_t n = (size_t)get_le(r, 4);
        const unsigned char *p = take(r, n);
        uint8_t *data;
        if (!p) return -1;
        data = malloc(n ? n : 1);
        if (!data) return -1;
        memcpy(data, p, n);
        v->as.bytes.ptr = data;
        v->as.bytes.len = n;
        break;
    }
    case NC_TIME: v->as.time = (int64_t)get_le(r, 8); break;
    case NC_INET:
    case NC_CIDR: {
        const unsigned char *p;
        v->as.net.family = (uint8_t)get_le(r, 1);
        v->as.net.bits = (uint8_t)get_le(r, 1);
        if (v->as.net.family != 4 && v->as.net.family != 6) return -1;
        p = take(r, v->as.net.family == 4 ? 4 : 16);
        if (!p) return -1;
        memcpy(v->as.net.addr, p, v->as.net.family == 4 ? 4 : 16);
        break;
    }
    case NC_FLOAT: {
        uint64_t bits = get_le(r, 8);
        memcpy(&v->as.real, &bits, 8);
        break;
    }
    case NC_TEXT: {
        size_t n = (size_t)get_le(r, 4);
        const unsigned char *p = take(r, n);
        char *s;
        if (!p) return -1;
        s = malloc(n + 1);
        if (!s) return -1;
        memcpy(s, p, n);
        s[n] = 0;
        v->as.text.ptr = s;
        v->as.text.len = n;
        break;
    }
    case NC_NUMERIC:
        v->as.numeric.lo = get_le(r, 8);
        v->as.numeric.hi = (int64_t)get_le(r, 8);
        v->as.numeric.scale = (uint8_t)get_le(r, 1);
        break;
    case NC_DATE: v->as.date = (int32_t)(uint32_t)get_le(r, 4); break;
    case NC_TIMESTAMP:
    case NC_TIMESTAMPTZ: v->as.timestamp = (int64_t)get_le(r, 8); break;
    case NC_INTERVAL:
        v->as.interval.months = (int32_t)(uint32_t)get_le(r, 4);
        v->as.interval.days = (int32_t)(uint32_t)get_le(r, 4);
        v->as.interval.micros = (int64_t)get_le(r, 8);
        break;
    case NC_EXT: {
        char *name = get_str(r);
        size_t n = (size_t)get_le(r, 4);
        const unsigned char *p = take(r, n);
        uint8_t *data;
        if (!name || !p) {
            free(name);
            return -1;
        }
        if (strcmp(name, "uuid") == 0 && n == 16) {
            free(name);
            v->type = NC_UUID;
            memcpy(v->as.uuid.bytes, p, 16);
            break;
        }
        if (strcmp(name, "json") == 0) {
            char *s = malloc(n + 1);
            free(name);
            if (!s) return -1;
            memcpy(s, p, n);
            s[n] = 0;
            v->type = NC_JSON;
            v->as.text.ptr = s;
            v->as.text.len = n;
            break;
        }
        if (strcmp(name, "vector") == 0 && n % 4 == 0) {
            float *f = malloc(n ? n : 1);
            size_t k;
            free(name);
            if (!f) return -1;
            for (k = 0; k < n / 4; k++) {
                uint32_t bits = (uint32_t)p[4 * k] | (uint32_t)p[4 * k + 1] << 8 | (uint32_t)p[4 * k + 2] << 16 |
                                (uint32_t)p[4 * k + 3] << 24;
                memcpy(&f[k], &bits, 4);
            }
            v->type = NC_VECTOR;
            v->as.vector.ptr = f;
            v->as.vector.len = n / 4;
            break;
        }
        if (strcmp(name, "sparsevec") == 0 && n >= 8 && n % 4 == 0) {
            size_t k, nnz = (size_t)p[4] | (size_t)p[5] << 8 | (size_t)p[6] << 16 | (size_t)p[7] << 24;
            if (n == 8 + 8 * nnz) {
                uint32_t *at = malloc(nnz ? 4 * nnz : 1);
                float *f = malloc(nnz ? 4 * nnz : 1);
                free(name);
                if (!at || !f) {
                    free(at);
                    free(f);
                    return -1;
                }
                for (k = 0; k < 2 * nnz; k++) {
                    const unsigned char *q = p + 8 + 4 * k;
                    uint32_t bits = (uint32_t)q[0] | (uint32_t)q[1] << 8 | (uint32_t)q[2] << 16 | (uint32_t)q[3] << 24;
                    if (k < nnz)
                        at[k] = bits;
                    else
                        memcpy(&f[k - nnz], &bits, 4);
                }
                v->type = NC_SPARSEVEC;
                v->as.sparse.dims = (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
                v->as.sparse.indices = at;
                v->as.sparse.values = f;
                v->as.sparse.nnz = nnz;
                break;
            }
        }
        data = malloc(n ? n : 1);
        if (!data) {
            free(name);
            return -1;
        }
        memcpy(data, p, n);
        v->as.ext.type_name = name;
        v->as.ext.data = data;
        v->as.ext.len = n;
        break;
    }
    case NC_ARRAY: {
        size_t n = (size_t)get_le(r, 4), i;
        nc_value *items;
        if (r->bad || n > r->len) return -1;
        items = calloc(n ? n : 1, sizeof *items);
        if (!items) return -1;
        v->as.array.items = items;
        v->as.array.len = 0;
        for (i = 0; i < n; i++) {
            if (get_value(r, &items[i]) != 0) return -1;
            v->as.array.len = i + 1;
        }
        break;
    }
    default: return -1;
    }
    return r->bad ? -1 : 0;
}

/* ------------------------------------------------------- SCRAM-SHA-256 */

/* SHA-256 (FIPS 180-4), HMAC (RFC 2104), PBKDF2 (RFC 8018), base64: what
 * a SCRAM-SHA-256 login (RFC 5802) needs, without a library. */

typedef struct {
    uint32_t h[8];
    uint64_t len;
    unsigned char block[64];
    size_t fill;
} sha256_ctx;

static uint32_t ror(uint32_t x, int n) { return (x >> n) | (x << (32 - n)); }

static void sha256_block(sha256_ctx *c, const unsigned char *b) {
    static const uint32_t k[64] = {
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2};
    uint32_t w[64], v[8], t1, t2;
    int i;
    for (i = 0; i < 16; i++)
        w[i] = (uint32_t)b[4 * i] << 24 | (uint32_t)b[4 * i + 1] << 16 | (uint32_t)b[4 * i + 2] << 8 | b[4 * i + 3];
    for (i = 16; i < 64; i++)
        w[i] = (ror(w[i - 2], 17) ^ ror(w[i - 2], 19) ^ (w[i - 2] >> 10)) + w[i - 7] +
               (ror(w[i - 15], 7) ^ ror(w[i - 15], 18) ^ (w[i - 15] >> 3)) + w[i - 16];
    memcpy(v, c->h, sizeof v);
    for (i = 0; i < 64; i++) {
        t1 = v[7] + (ror(v[4], 6) ^ ror(v[4], 11) ^ ror(v[4], 25)) + ((v[4] & v[5]) ^ (~v[4] & v[6])) + k[i] + w[i];
        t2 = (ror(v[0], 2) ^ ror(v[0], 13) ^ ror(v[0], 22)) + ((v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]));
        memmove(v + 1, v, 7 * sizeof *v);
        v[4] += t1;
        v[0] = t1 + t2;
    }
    for (i = 0; i < 8; i++) c->h[i] += v[i];
}

static void sha256_init(sha256_ctx *c) {
    static const uint32_t h0[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                                   0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    memcpy(c->h, h0, sizeof h0);
    c->len = 0;
    c->fill = 0;
}

static void sha256_update(sha256_ctx *c, const void *data, size_t n) {
    const unsigned char *p = data;
    c->len += n;
    while (n--) {
        c->block[c->fill++] = *p++;
        if (c->fill == 64) {
            sha256_block(c, c->block);
            c->fill = 0;
        }
    }
}

static void sha256_final(sha256_ctx *c, unsigned char out[32]) {
    uint64_t bits = c->len * 8;
    unsigned char pad = 0x80, zero = 0, len[8];
    int i;
    sha256_update(c, &pad, 1);
    while (c->fill != 56) sha256_update(c, &zero, 1);
    for (i = 0; i < 8; i++) len[i] = (unsigned char)(bits >> (56 - 8 * i));
    sha256_update(c, len, 8);
    for (i = 0; i < 8; i++) {
        out[4 * i] = (unsigned char)(c->h[i] >> 24);
        out[4 * i + 1] = (unsigned char)(c->h[i] >> 16);
        out[4 * i + 2] = (unsigned char)(c->h[i] >> 8);
        out[4 * i + 3] = (unsigned char)c->h[i];
    }
}

static void sha256(const void *data, size_t n, unsigned char out[32]) {
    sha256_ctx c;
    sha256_init(&c);
    sha256_update(&c, data, n);
    sha256_final(&c, out);
}

static void hmac_sha256(const unsigned char *key, size_t klen, const void *data, size_t n, unsigned char out[32]) {
    unsigned char k[64] = {0}, pad[64], inner[32];
    sha256_ctx c;
    int i;
    if (klen > 64) sha256(key, klen, k);
    else memcpy(k, key, klen);
    for (i = 0; i < 64; i++) pad[i] = k[i] ^ 0x36;
    sha256_init(&c);
    sha256_update(&c, pad, 64);
    sha256_update(&c, data, n);
    sha256_final(&c, inner);
    for (i = 0; i < 64; i++) pad[i] = k[i] ^ 0x5c;
    sha256_init(&c);
    sha256_update(&c, pad, 64);
    sha256_update(&c, inner, 32);
    sha256_final(&c, out);
}

static void pbkdf2_sha256(const char *password, const unsigned char *salt, size_t slen, unsigned iterations,
                          unsigned char out[32]) {
    unsigned char *first = malloc(slen + 4), u[32];
    unsigned i, j;
    if (!first) {
        memset(out, 0, 32);
        return;
    }
    memcpy(first, salt, slen);
    memcpy(first + slen, "\0\0\0\1", 4);
    hmac_sha256((const unsigned char *)password, strlen(password), first, slen + 4, u);
    free(first);
    memcpy(out, u, 32);
    for (i = 1; i < iterations; i++) {
        hmac_sha256((const unsigned char *)password, strlen(password), u, 32, u);
        for (j = 0; j < 32; j++) out[j] ^= u[j];
    }
}

static const char B64[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/* Base64 of n bytes into out (4·⌈n/3⌉ + 1 bytes). */
static void b64_encode(const unsigned char *b, size_t n, char *out) {
    size_t i, o = 0;
    for (i = 0; i < n; i += 3) {
        uint32_t v = (uint32_t)b[i] << 16 | (i + 1 < n ? (uint32_t)b[i + 1] << 8 : 0) | (i + 2 < n ? b[i + 2] : 0);
        out[o++] = B64[v >> 18 & 63];
        out[o++] = B64[v >> 12 & 63];
        out[o++] = i + 1 < n ? B64[v >> 6 & 63] : '=';
        out[o++] = i + 2 < n ? B64[v & 63] : '=';
    }
    out[o] = 0;
}

/* Decodes base64 text of length n into out (at most size bytes); the
 * length, or -1. */
static long b64_decode(const char *s, size_t n, unsigned char *out, size_t size) {
    size_t i, o = 0;
    if (n % 4) return -1;
    for (i = 0; i < n; i += 4) {
        uint32_t v = 0;
        int k, pad = 0;
        for (k = 0; k < 4; k++) {
            const char *at = strchr(B64, s[i + k]);
            if (s[i + k] == '=') pad++, v <<= 6;
            else if (!at || !s[i + k] || pad) return -1;
            else v = v << 6 | (uint32_t)(at - B64);
        }
        for (k = 0; k < 3 - pad; k++) {
            if (o >= size) return -1;
            out[o++] = (unsigned char)(v >> (16 - 8 * k));
        }
    }
    return (long)o;
}

static int random_bytes(unsigned char *b, size_t n) {
#ifdef _WIN32
    size_t i;
    for (i = 0; i < n; i++) {
        unsigned int r;
        if (rand_s(&r) != 0) return -1;
        b[i] = (unsigned char)r;
    }
    return 0;
#else
    FILE *f = fopen("/dev/urandom", "rb");
    size_t got;
    if (!f) return -1;
    got = fread(b, 1, n, f);
    fclose(f);
    return got == n ? 0 : -1;
#endif
}

/* The value of "k=" in a SCRAM message, copied into out; 0 if found. */
static int scram_attr(const char *msg, char key, char *out, size_t size) {
    const char *p = msg;
    while (p && *p) {
        if (p[0] == key && p[1] == '=') {
            const char *end = strchr(p, ',');
            size_t n = end ? (size_t)(end - p - 2) : strlen(p + 2);
            if (n >= size) return -1;
            memcpy(out, p + 2, n);
            out[n] = 0;
            return 0;
        }
        p = strchr(p, ',');
        if (p) p++;
    }
    return -1;
}

typedef struct {
    char bare[64];
    char auth[1024];
    unsigned char server_key[32];
    /* The GS2 header, and the channel binding it binds to (with "p="). */
    const char *gs2;
    unsigned char binding[64];
    unsigned binding_len;
} scram_state;

/* The client's first message. */
static int scram_first(scram_state *st, char *out, size_t size) {
    unsigned char nonce[18];
    char text[32];
    if (random_bytes(nonce, sizeof nonce) != 0) return -1;
    b64_encode(nonce, sizeof nonce, text);
    snprintf(st->bare, sizeof st->bare, "n=,r=%s", text);
    return snprintf(out, size, "%s%s", st->gs2, st->bare) < (int)size ? 0 : -1;
}

/* The server's first message → the client's final one. */
static int scram_respond(scram_state *st, const char *password, const char *server_first, char *out, size_t size) {
    char nonce[256], salt64[256], iter[16], without[448], c64[160];
    unsigned char c[96];
    size_t clen = strlen(st->gs2);
    unsigned char salt[192], salted[32], client_key[32], stored[32], sig[32], proof[32];
    char proof64[48];
    long slen;
    int i;
    if (scram_attr(server_first, 'r', nonce, sizeof nonce) || scram_attr(server_first, 's', salt64, sizeof salt64) ||
        scram_attr(server_first, 'i', iter, sizeof iter))
        return -1;
    if (strncmp(nonce, st->bare + 5, strlen(st->bare + 5)) != 0 || strlen(nonce) == strlen(st->bare + 5)) return -1;
    slen = b64_decode(salt64, strlen(salt64), salt, sizeof salt);
    /* More iterations than a second's work: a server holding the client in
       the key derivation (the engine's SCRAM_MAX_ITERATIONS). */
    if (slen < 0 || strspn(iter, "0123456789") != strlen(iter) || strlen(iter) > 7 || atoi(iter) <= 0 ||
        atoi(iter) > 1000000)
        return -1;
    pbkdf2_sha256(password, salt, (size_t)slen, (unsigned)atoi(iter), salted);
    hmac_sha256(salted, 32, "Client Key", 10, client_key);
    sha256(client_key, 32, stored);
    hmac_sha256(salted, 32, "Server Key", 10, st->server_key);
    /* c= repeats the GS2 header, and the channel binding when bound. */
    memcpy(c, st->gs2, clen);
    memcpy(c + clen, st->binding, st->binding_len);
    b64_encode(c, clen + st->binding_len, c64);
    snprintf(without, sizeof without, "c=%s,r=%s", c64, nonce);
    if (snprintf(st->auth, sizeof st->auth, "%s,%s,%s", st->bare, server_first, without) >= (int)sizeof st->auth)
        return -1;
    hmac_sha256(stored, 32, st->auth, strlen(st->auth), sig);
    for (i = 0; i < 32; i++) proof[i] = client_key[i] ^ sig[i];
    b64_encode(proof, 32, proof64);
    return snprintf(out, size, "%s,p=%s", without, proof64) < (int)size ? 0 : -1;
}

/* Checks the server's final message ("v=…"): 0 if it signed right. */
static int scram_verify(const scram_state *st, const char *server_final) {
    unsigned char want[32], got[48];
    long n;
    unsigned diff = 0;
    int i;
    if (strncmp(server_final, "v=", 2) != 0) return -1;
    n = b64_decode(server_final + 2, strlen(server_final + 2), got, sizeof got);
    if (n != 32) return -1;
    hmac_sha256(st->server_key, 32, st->auth, strlen(st->auth), want);
    for (i = 0; i < 32; i++) diff |= (unsigned)(want[i] ^ got[i]);
    return diff ? -1 : 0;
}

/* Whether a TLS session is up. */
static int tls_active(const nc_conn *c) {
#ifdef NC_WITH_OPENSSL
    if (c->ssl) return 1;
#endif
    return c->secure;
}

/* Whether the space-separated list has the word. */
static int has_word(const char *list, const char *word) {
    size_t n = strlen(word);
    const char *p = list;
    while ((p = strstr(p, word)) != NULL) {
        if ((p == list || p[-1] == ' ') && (p[n] == ' ' || p[n] == 0)) return 1;
        p += n;
    }
    return 0;
}

/* Whether the space-separated list of n bytes (a protocol string's body)
 * has the word. */
static int memmem_word(const unsigned char *list, size_t n, const char *word) {
    char text[256];
    if (n >= sizeof text) n = sizeof text - 1;
    memcpy(text, list, n);
    text[n] = 0;
    return has_word(text, word);
}

/* ---------------------------------------------------------------- network */

#if defined(NC_WITH_OPENSSL) && !defined(_WIN32) && !defined(SO_NOSIGPIPE)
/* SSL_write on a connection the server closed raises SIGPIPE, which would
 * end the program (Linux has no SO_NOSIGPIPE, and OpenSSL's socket BIO no
 * MSG_NOSIGNAL): blocked for this thread around it, and one it raised
 * taken back (libpq's way). */
static int ssl_write_quiet(SSL *ssl, const void *p, int n) {
    sigset_t pipe, old;
    int pending, k;
    sigemptyset(&pipe);
    sigaddset(&pipe, SIGPIPE);
    pthread_sigmask(SIG_BLOCK, &pipe, &old);
    {
        sigset_t now;
        sigpending(&now);
        pending = sigismember(&now, SIGPIPE);
    }
    k = SSL_write(ssl, p, n);
    if (k <= 0 && !pending) {
        struct timespec zero = {0, 0};
        sigtimedwait(&pipe, NULL, &zero);
    }
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    return k;
}
#define NC_SSL_WRITE ssl_write_quiet
#else
#define NC_SSL_WRITE SSL_write
#endif

/* No SIGPIPE from a send to a closed connection (a failover's): an error
 * instead. */
#ifdef MSG_NOSIGNAL
#define NC_SEND_FLAGS MSG_NOSIGNAL
#else
#define NC_SEND_FLAGS 0
#endif

static int send_all(nc_conn *c, const unsigned char *p, size_t n) {
    if (c->io.send) return c->io.send(c->io.context, p, n) == 0 ? 0 : -1;
    while (n > 0) {
#ifdef NC_WITH_OPENSSL
        if (c->ssl) {
            int k = NC_SSL_WRITE(c->ssl, p, n > INT_MAX ? INT_MAX : (int)n);
            if (k <= 0) return -1;
            p += k;
            n -= (size_t)k;
            continue;
        }
#endif
#ifdef _WIN32
        int k = send(c->sock, (const char *)p, (int)n, 0);
#else
        ssize_t k = send(c->sock, p, n, NC_SEND_FLAGS);
#endif
        if (k <= 0) return -1;
        p += k;
        n -= (size_t)k;
    }
    return 0;
}

/* Receives what the socket has, up to n bytes, into p: the count, or -1. */
static long recv_some(nc_conn *c, unsigned char *p, size_t n) {
    if (c->io.recv) {
        long k = c->io.recv(c->io.context, p, n);
        return k <= 0 ? -1 : k;
    }
#ifdef NC_WITH_OPENSSL
    if (c->ssl) {
        int k = SSL_read(c->ssl, p, n > INT_MAX ? INT_MAX : (int)n);
        return k <= 0 ? -1 : k;
    }
#endif
#ifdef _WIN32
    int k = recv(c->sock, (char *)p, n > INT_MAX ? INT_MAX : (int)n, 0);
#else
    ssize_t k = recv(c->sock, p, n, 0);
#endif
    return k <= 0 ? -1 : (long)k;
}

/* Reads n bytes into p: from the buffer, then the socket (a large read
 * straight into p, a small one through the buffer). */
static int recv_all(nc_conn *c, unsigned char *p, size_t n) {
    while (n > 0) {
        size_t have = c->in_len - c->in_at;
        if (have > 0) {
            size_t k = have < n ? have : n;
            memcpy(p, c->in + c->in_at, k);
            c->in_at += k;
            p += k;
            n -= k;
            continue;
        }
        if (n >= sizeof c->in) {
            long k = recv_some(c, p, n);
            if (k < 0) return -1;
            p += k;
            n -= (size_t)k;
            continue;
        }
        long k = recv_some(c, c->in, sizeof c->in);
        if (k < 0) return -1;
        c->in_at = 0;
        c->in_len = (size_t)k;
    }
    return 0;
}

/* Appends a frame (kind, length, body) to w. */
static void put_frame(buf *w, char kind, const buf *body) {
    size_t n = body ? body->len : 0;
    put_u8(w, (unsigned char)kind);
    put_le(w, n, 4);
    if (n) put(w, body->b, n);
}

/* Sends a frame in one write. */
static int send_frame(nc_conn *c, char kind, const buf *body) {
    buf f = {0};
    int r;
    if (kind == 'Q' || kind == 'O' || kind == 'w' || kind == 'k') c->requests++;
    put_frame(&f, kind, body);
    r = f.failed ? -1 : send_all(c, f.b, f.len);
    free(f.b);
    return r;
}

/* Reads one frame; the body is malloc'd (free it). */
static int read_frame(nc_conn *c, char *kind, unsigned char **body, size_t *len) {
    unsigned char h[5];
    size_t n;
    if (recv_all(c, h, 5) != 0) return -1;
    n = (size_t)h[1] | (size_t)h[2] << 8 | (size_t)h[3] << 16 | (size_t)h[4] << 24;
    if (n > (1u << 30)) return -1;
    *body = malloc(n ? n : 1);
    if (!*body) return -1;
    if (n && recv_all(c, *body, n) != 0) {
        free(*body);
        return -1;
    }
    *kind = (char)h[0];
    *len = n;
    return 0;
}

int nc_tls_supported(void) {
#ifdef NC_WITH_OPENSSL
    return 1;
#else
    return 0;
#endif
}

/* Frees a connection and its socket (and TLS session). */
static void drop_conn(nc_conn *c) {
#ifdef NC_WITH_OPENSSL
    if (c->ssl) {
        SSL_shutdown(c->ssl);
        SSL_free(c->ssl);
    }
    if (c->ssl_ctx) SSL_CTX_free(c->ssl_ctx);
#endif
    if (c->sock != NC_BAD_SOCKET) nc_closesocket(c->sock);
    if (c->io.close) c->io.close(c->io.context);
    free(c->again);
    free(c->made);
    free(c);
}

/* A Ready: the transaction status — and, from version 12, the session's
 * commit token. */
static void on_ready(nc_conn *c, const unsigned char *body, size_t len) {
    c->status = len ? body[0] : 0;
    if (len >= 9) {
        uint64_t t = 0;
        int i;
        for (i = 8; i >= 1; i--) t = (t << 8) | body[i];
        if (t > c->last_commit) c->last_commit = t;
    }
}

/* The TLS session's tls-server-end-point value (RFC 5929: the server's
 * certificate hashed by its signature's hash, SHA-256 for MD5 and SHA-1)
 * into out (64 bytes); -1 without TLS or a hash. */
static int end_point(nc_conn *c, unsigned char *out, unsigned *len) {
    if (c->dialed) {
        if (c->binding_len == 0 || c->binding_len > sizeof c->binding) return -1;
        memcpy(out, c->binding, c->binding_len);
        *len = c->binding_len;
        return 0;
    }
#ifdef NC_WITH_OPENSSL
    X509 *cert;
    int md = NID_undef, pk = NID_undef, rc = -1;
    const EVP_MD *digest;
    if (!c->ssl) return -1;
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
    cert = SSL_get1_peer_certificate(c->ssl);
#else
    cert = SSL_get_peer_certificate(c->ssl);
#endif
    if (!cert) return -1;
    if (OBJ_find_sigid_algs(X509_get_signature_nid(cert), &md, &pk)) {
        if (md == NID_md5 || md == NID_sha1) md = NID_sha256;
        digest = md == NID_undef ? NULL : EVP_get_digestbynid(md);
        if (digest && EVP_MD_size(digest) <= 64 && X509_digest(cert, digest, out, len) == 1) rc = 0;
    }
    X509_free(cert);
    return rc;
#else
    (void)c;
    (void)out;
    (void)len;
    return -1;
#endif
}

/* Starts TLS on c's socket, as the client: the server sees the handshake
 * (DOCS §10).  0, or -1 with err set. */
static int start_tls(nc_conn *c, const nc_config *cfg, const char *host, nc_error *err) {
#ifdef NC_WITH_OPENSSL
    unsigned char ip[16];
    int is_ip = inet_pton(AF_INET, host, ip) == 1 || inet_pton(AF_INET6, host, ip) == 1;
    long verified;
    c->ssl_ctx = SSL_CTX_new(TLS_client_method());
    if (!c->ssl_ctx || SSL_CTX_set_min_proto_version(c->ssl_ctx, TLS1_2_VERSION) != 1) {
        set_error(err, "", "TLS: cannot set up OpenSSL");
        return -1;
    }
    if (!cfg->tls_no_verify) {
        SSL_CTX_set_verify(c->ssl_ctx, SSL_VERIFY_PEER, NULL);
        if ((cfg->tls_ca ? SSL_CTX_load_verify_locations(c->ssl_ctx, cfg->tls_ca, NULL)
                         : SSL_CTX_set_default_verify_paths(c->ssl_ctx)) != 1) {
            set_error(err, "", "TLS: cannot load CA certificates%s%s", cfg->tls_ca ? " from " : "",
                      cfg->tls_ca ? cfg->tls_ca : "");
            return -1;
        }
    }
    if (cfg->tls_cert &&
        (SSL_CTX_use_certificate_chain_file(c->ssl_ctx, cfg->tls_cert) != 1 ||
         SSL_CTX_use_PrivateKey_file(c->ssl_ctx, cfg->tls_key ? cfg->tls_key : cfg->tls_cert, SSL_FILETYPE_PEM) != 1 ||
         SSL_CTX_check_private_key(c->ssl_ctx) != 1)) {
        set_error(err, "", "TLS: cannot use the client certificate %s", cfg->tls_cert);
        return -1;
    }
    c->ssl = SSL_new(c->ssl_ctx);
    if (!c->ssl || SSL_set_fd(c->ssl, (int)c->sock) != 1) {
        set_error(err, "", "TLS: cannot set up OpenSSL");
        return -1;
    }
    if (!cfg->tls_no_verify) {
        /* The certificate must name the host connected to. */
        X509_VERIFY_PARAM *param = SSL_get0_param(c->ssl);
        if (is_ip ? X509_VERIFY_PARAM_set1_ip_asc(param, host) != 1
                  : X509_VERIFY_PARAM_set1_host(param, host, 0) != 1) {
            set_error(err, "", "TLS: bad host %s", host);
            return -1;
        }
    }
    if (!is_ip) SSL_set_tlsext_host_name(c->ssl, host);
    if (SSL_connect(c->ssl) != 1) {
        verified = SSL_get_verify_result(c->ssl);
        if (verified != X509_V_OK) {
            set_error(err, "", "TLS: %s", X509_verify_cert_error_string(verified));
        } else {
            char why[256];
            ERR_error_string_n(ERR_get_error(), why, sizeof why);
            set_error(err, "", "TLS handshake failed: %s", why);
        }
        return -1;
    }
    return 0;
#else
    (void)c;
    (void)cfg;
    (void)host;
    set_error(err, "", "TLS: this libnucleus was built without it (build with NC_WITH_OPENSSL)");
    return -1;
#endif
}

nc_config nc_default_config(void) {
    nc_config cfg;
    memset(&cfg, 0, sizeof cfg);
    cfg.host = "127.0.0.1";
    cfg.port = NC_DEFAULT_PORT;
    cfg.user = "nucleus";
    cfg.password = "nucleus";
    cfg.database = "nucleus";
    cfg.client_name = "libnucleus";
    return cfg;
}

static void server_error(nc_error *err, const unsigned char *body, size_t len) {
    reader r = {body, len, 0, 0};
    char *code = get_str(&r), *msg = get_str(&r), *hint = NULL;
    /* The hint follows from protocol version 5. */
    if (r.at < r.len) hint = get_str(&r);
    set_error(err, code ? code : "", "%s", msg ? msg : "unknown error");
    if (err && hint) snprintf(err->hint, sizeof err->hint, "%s", hint);
    free(code);
    free(msg);
    free(hint);
}

static nc_conn *login(nc_conn *c, const nc_config *cfg, nc_error *err);
static void keep_made(nc_conn *c, const nc_config *cfg);

static nc_conn *connect_one(const nc_config *cfg, nc_error *err);
static nc_conn *connect_cluster(const nc_config *cfg, nc_error *err);

nc_conn *nc_connect(const nc_config *cfg, nc_error *err) {
    nc_config d = nc_default_config();
    nc_conn *c;
    if (cfg && ((cfg->hosts && cfg->hosts[0]) || (cfg->target && strcmp(cfg->target, "primary") != 0)))
        return connect_cluster(cfg, err);
    c = connect_one(cfg, err);
    if (c) {
        if (!cfg) cfg = &d;
        snprintf(c->at_host, sizeof c->at_host, "%s", cfg->host ? cfg->host : d.host);
        c->at_port = cfg->port ? cfg->port : NC_DEFAULT_PORT;
    }
    return c;
}

/* A connection over cfg's dial, not logged in; NULL with err set. */
static nc_conn *dial(const nc_config *cfg, const char *address, nc_error *err) {
    nc_config d = nc_default_config();
    nc_dialed out;
    nc_conn *c = calloc(1, sizeof *c);
    if (!c) {
        set_error(err, "", "out of memory");
        return NULL;
    }
    memset(&out, 0, sizeof out);
    set_error(err, "08001", "cannot connect to %s", cfg->host ? cfg->host : d.host);
    if (cfg->dial(cfg->dial_context, cfg->host ? cfg->host : d.host, cfg->port ? cfg->port : NC_DEFAULT_PORT, address,
                  &out, err) != 0 ||
        !out.io.send || !out.io.recv) {
        free(c);
        return NULL;
    }
    c->sock = NC_BAD_SOCKET;
    c->io = out.io;
    c->dialed = 1;
    c->secure = out.secure;
    memcpy(c->binding, out.binding, sizeof c->binding);
    c->binding_len = out.binding_len;
    memcpy(c->address, out.address, sizeof c->address);
    c->address[sizeof c->address - 1] = 0;
    return c;
}

static nc_conn *connect_one(const nc_config *cfg, nc_error *err) {
    nc_config d = nc_default_config();
    struct addrinfo hints, *res = NULL, *ai;
    char port[16];
    nc_conn *c;
    int one = 1, rc;
    if (!cfg) cfg = &d;
    if (cfg->dial) {
        c = dial(cfg, NULL, err);
        if (!c) return NULL;
        keep_made(c, cfg);
        return login(c, cfg, err);
    }
#ifdef _WIN32
    {
        WSADATA wsa;
        if (WSAStartup(MAKEWORD(2, 2), &wsa) != 0) {
            set_error(err, "", "WSAStartup failed");
            return NULL;
        }
    }
#endif
#ifndef _WIN32
    /* A path: the server's Unix socket on this machine (nucleus server
       --socket), without TLS. */
    if (cfg->host && cfg->host[0] == '/') {
        struct sockaddr_un local;
        if (cfg->tls || cfg->tls_ca) {
            set_error(err, "", "TLS is not offered on a Unix socket");
            return NULL;
        }
        if (strlen(cfg->host) >= sizeof local.sun_path) {
            set_error(err, "", "a socket path too long: %s", cfg->host);
            return NULL;
        }
        c = calloc(1, sizeof *c);
        if (!c) {
            set_error(err, "", "out of memory");
            return NULL;
        }
        memset(&local, 0, sizeof local);
        local.sun_family = AF_UNIX;
        memcpy(local.sun_path, cfg->host, strlen(cfg->host) + 1);
        c->sock = socket(AF_UNIX, SOCK_STREAM, 0);
#ifdef SO_NOSIGPIPE
        if (c->sock != NC_BAD_SOCKET) setsockopt(c->sock, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
#endif
        if (c->sock == NC_BAD_SOCKET || connect(c->sock, (struct sockaddr *)&local, sizeof local) != 0) {
            set_error(err, "08001", "cannot connect to %s", cfg->host);
            if (c->sock != NC_BAD_SOCKET) nc_closesocket(c->sock);
            free(c);
            return NULL;
        }
        keep_made(c, cfg);
        return login(c, cfg, err);
    }
#endif
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    snprintf(port, sizeof port, "%u", (unsigned)(cfg->port ? cfg->port : NC_DEFAULT_PORT));
    rc = getaddrinfo(cfg->host ? cfg->host : d.host, port, &hints, &res);
    if (rc != 0) {
        set_error(err, "", "cannot resolve %s", cfg->host ? cfg->host : d.host);
        return NULL;
    }
    c = calloc(1, sizeof *c);
    if (!c) {
        freeaddrinfo(res);
        set_error(err, "", "out of memory");
        return NULL;
    }
    c->sock = NC_BAD_SOCKET;
    for (ai = res; ai; ai = ai->ai_next) {
        c->sock = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
        if (c->sock == NC_BAD_SOCKET) continue;
#ifdef SO_NOSIGPIPE
        setsockopt(c->sock, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
#endif
        if (connect(c->sock, ai->ai_addr, (int)ai->ai_addrlen) == 0) break;
        nc_closesocket(c->sock);
        c->sock = NC_BAD_SOCKET;
    }
    freeaddrinfo(res);
    if (c->sock == NC_BAD_SOCKET) {
        set_error(err, "08001", "cannot connect to %s:%s", cfg->host ? cfg->host : d.host, port);
        free(c);
        return NULL;
    }
    setsockopt(c->sock, IPPROTO_TCP, TCP_NODELAY, (const char *)&one, sizeof one);
    if ((cfg->tls || cfg->tls_ca) && start_tls(c, cfg, cfg->host ? cfg->host : d.host, err) != 0) {
        drop_conn(c);
        return NULL;
    }
    keep_made(c, cfg);
    return login(c, cfg, err);
}

nc_conn *nc_connect_io(const nc_config *cfg, const nc_io *io, nc_error *err) {
    nc_config d = nc_default_config();
    nc_conn *c;
    if (!io || !io->send || !io->recv) {
        set_error(err, "", "nc_connect_io needs send and recv");
        if (io && io->close) io->close(io->context);
        return NULL;
    }
    c = calloc(1, sizeof *c);
    if (!c) {
        set_error(err, "", "out of memory");
        if (io->close) io->close(io->context);
        return NULL;
    }
    c->sock = NC_BAD_SOCKET;
    c->io = *io;
    return login(c, cfg ? cfg : &d, err);
}

/* Says hello and logs in on c's transport: c, or NULL (c freed). */
static nc_conn *login(nc_conn *c, const nc_config *cfg, nc_error *err) {
    nc_config d = nc_default_config();
    c->role = -1;
    buf hello = {0};
    int rc, scram_started = 0, unproven = 0;
    scram_state scram;
    put_le(&hello, NC_PROTOCOL_VERSION, 2);
    put_str(&hello, cfg->user ? cfg->user : d.user);
    put_str(&hello, cfg->database ? cfg->database : d.database);
    put_str(&hello, ""); /* version 4: the password is proved, not sent */
    put_str(&hello, cfg->client_name ? cfg->client_name : d.client_name);
    rc = hello.failed ? -1 : send_frame(c, 'H', &hello);
    free(hello.b);
    while (rc == 0) {
        char kind;
        unsigned char *body;
        size_t len;
        if (read_frame(c, &kind, &body, &len) != 0) break;
        if (kind == 'A' && cfg->token && !scram_started) {
            /* OAUTHBEARER's initial response (RFC 7628). */
            reader r = {body, len, 0, 0};
            char *msg = get_str(&r);
            buf a = {0};
            size_t n = strlen(cfg->token) + 32;
            char *reply = malloc(n);
            int offered = msg && has_word(msg, "OAUTHBEARER");
            free(msg);
            free(body);
            scram_started = 1;
            if (!offered || !reply) {
                free(reply);
                set_error(err, "", "the server does not take bearer tokens");
                drop_conn(c);
                return NULL;
            }
            snprintf(reply, n, "n,,\001auth=Bearer %s\001\001", cfg->token);
            put_str(&a, reply);
            free(reply);
            rc = a.failed ? -1 : send_frame(c, 'a', &a);
            free(a.b);
            continue;
        }
        if (kind == 'A' && !scram_started && len > 4 && memmem_word(body + 4, len - 4, "PLAIN") &&
            !memmem_word(body + 4, len - 4, "SCRAM-SHA-256")) {
            /* A directory checks this role's password: the password itself
             * (RFC 4616), never without TLS. */
            const char *user = cfg->user ? cfg->user : d.user, *pw = cfg->password ? cfg->password : "";
            size_t n = strlen(user) + strlen(pw) + 2;
            char *reply = malloc(n + 1);
            buf a = {0};
            free(body);
            scram_started = 1;
            if (!reply || !tls_active(c)) {
                free(reply);
                set_error(err, "", "the server asks for the password itself, which needs TLS");
                drop_conn(c);
                return NULL;
            }
            reply[0] = 0;
            memcpy(reply + 1, user, strlen(user) + 1);
            memcpy(reply + 2 + strlen(user), pw, strlen(pw));
            put_le(&a, (uint64_t)n, 4);
            put(&a, reply, n);
            free(reply);
            rc = a.failed ? -1 : send_frame(c, 'a', &a);
            free(a.b);
            continue;
        }
        if (kind == 'A') {
            reader r = {body, len, 0, 0};
            char *msg = get_str(&r), reply[1024];
            int ok = msg != NULL, send = 1;
            if (ok && !scram_started) {
                /* Over TLS: bound to the session if the server offers
                 * SCRAM-SHA-256-PLUS, else "y" (it could have been). */
                scram.gs2 = "n,,";
                scram.binding_len = 0;
                if (end_point(c, scram.binding, &scram.binding_len) == 0) {
                    scram.gs2 = has_word(msg, "SCRAM-SHA-256-PLUS") ? "p=tls-server-end-point,," : "y,,";
                    if (scram.gs2[0] == 'y') scram.binding_len = 0;
                }
                ok = has_word(msg, "SCRAM-SHA-256") && scram_first(&scram, reply, sizeof reply) == 0;
                scram_started = unproven = 1;
            } else if (ok && strncmp(msg, "v=", 2) == 0) {
                ok = scram_verify(&scram, msg) == 0;
                unproven = 0;
                send = 0;
            } else if (ok) {
                ok = scram_respond(&scram, cfg->password ? cfg->password : "", msg, reply, sizeof reply) == 0;
            }
            free(msg);
            free(body);
            if (!ok) {
                set_error(err, "08006", "the SCRAM-SHA-256 login failed (or the server could not prove it knows the password)");
                drop_conn(c);
                return NULL;
            }
            if (send) {
                buf a = {0};
                put_str(&a, reply);
                rc = a.failed ? -1 : send_frame(c, 'a', &a);
                free(a.b);
            }
            continue;
        }
        if (kind == 'W' && unproven) {
            /* A server that asked for the password proves it knows it, or
             * it is another's (RFC 5802 5). */
            free(body);
            set_error(err, "08006", "the server could not prove it knows the password");
            drop_conn(c);
            return NULL;
        }
        if (kind == 'W') {
            reader r = {body, len, 0, 0};
            char *server;
            c->version = (int)get_le(&r, 2);
            server = get_str(&r);
            snprintf(c->server, sizeof c->server, "%s", server ? server : "");
            free(server);
            c->session = (uint32_t)get_le(&r, 4);
            if (c->version >= 12) c->role = (int)get_le(&r, 1);
            if (c->version >= 17) {
                int i;
                for (i = 0; i < 16; i++) c->secret[i] = (unsigned char)get_le(&r, 1);
            }
        } else if (kind == 'R') {
            on_ready(c, body, len);
            free(body);
            return c;
        } else if (kind == 'E') {
            server_error(err, body, len);
            free(body);
            drop_conn(c);
            return NULL;
        } else {
            free(body);
            break;
        }
        free(body);
    }
    set_error(err, "08006", "the connection failed during login");
    drop_conn(c);
    return NULL;
}

void nc_result_free(nc_result *r) {
    size_t i;
    if (!r) return;
    for (i = 0; i < r->nrows * r->ncolumns; i++) free_value(&r->values[i]);
    for (i = 0; i < r->ncolumns; i++) {
        free(r->columns[i].name);
        free(r->columns[i].type_name);
    }
    free(r->columns);
    free(r->values);
    free(r->command);
    free(r);
}

/* C: a result with its columns and no rows yet; NULL when out of memory. */
static nc_result *read_columns(reader *r) {
    size_t n = (size_t)get_le(r, 2), i;
    nc_result *res = calloc(1, sizeof *res);
    if (res) res->columns = calloc(n ? n : 1, sizeof *res->columns);
    if (!res || !res->columns) {
        free(res);
        return NULL;
    }
    for (i = 0; i < n && !r->bad; i++) {
        res->columns[i].name = get_str(r);
        res->columns[i].type = (nc_type)get_le(r, 1);
        if (res->columns[i].type == NC_ARRAY) res->columns[i].element = (nc_type)get_le(r, 1);
        if (res->columns[i].type == NC_ENUM) res->columns[i].type_name = get_str(r);
        if (res->columns[i].type == NC_EXT) {
            res->columns[i].type_name = get_str(r);
            if (res->columns[i].type_name && strcmp(res->columns[i].type_name, "uuid") == 0)
                res->columns[i].type = NC_UUID;
            if (res->columns[i].type_name && strcmp(res->columns[i].type_name, "vector") == 0)
                res->columns[i].type = NC_VECTOR;
            if (res->columns[i].type_name && strcmp(res->columns[i].type_name, "sparsevec") == 0)
                res->columns[i].type = NC_SPARSEVEC;
            if (res->columns[i].type_name && strcmp(res->columns[i].type_name, "json") == 0)
                res->columns[i].type = NC_JSON;
        }
        res->ncolumns = i + 1;
    }
    return res;
}

/* D: one more row of res; nonzero when malformed or out of memory. */
static int read_row(nc_result *res, reader *r) {
    size_t i;
    if (res->nrows == res->cap_rows) {
        size_t cap = res->cap_rows ? res->cap_rows * 2 : 16;
        nc_value *nv = realloc(res->values, cap * (res->ncolumns ? res->ncolumns : 1) * sizeof *nv);
        if (!nv) return -1;
        res->values = nv;
        res->cap_rows = cap;
    }
    for (i = 0; i < res->ncolumns; i++) {
        nc_value *v = &res->values[res->nrows * res->ncolumns + i];
        if (get_value(r, v) != 0) {
            free_value(v);
            for (; i + 1 < res->ncolumns; i++) res->values[res->nrows * res->ncolumns + i + 1].type = NC_NULL;
            res->nrows++;
            return -1;
        }
    }
    res->nrows++;
    return 0;
}

static void cursor_drain(nc_cursor *cur);

static void cursor_stop(nc_cursor *cur);

/* Answers a COPY that wants data with f. */
static void refuse_copy(nc_conn *c) {
    buf f = {0};
    put_str(&f, "this call sends no data: use nc_copy for COPY FROM STDIN");
    if (!f.failed) send_frame(c, 'f', &f);
    free(f.b);
}

/* The body of a Q into q; nonzero (err filled) for a parameter of an
 * unknown type. */
static int query_body(nc_conn *c, buf *q, const char *sql, const nc_value *params, size_t nparams, int format,
                      unsigned fetch, nc_error *err) {
    size_t i;
    put_str(q, sql);
    put_u8(q, (unsigned)format);
    if (c->version >= 6) put_le(q, fetch, 4);
    put_le(q, nparams, 2);
    for (i = 0; i < nparams; i++) {
        if (put_value(q, &params[i]) != 0) {
            set_error(err, "", "parameter %u has an unknown type", (unsigned)i + 1);
            return -1;
        }
    }
    return 0;
}

/* Sends Q: rows fetch at a time (0: all at once; from version 6). */
static int send_query(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, int format,
                      unsigned fetch, nc_error *err) {
    buf q = {0};
    /* A cursor left unfinished is ended first: one result at a time. */
    if (c->active) cursor_stop(c->active);
    if (query_body(c, &q, sql, params, nparams, format, fetch, err) != 0) {
        free(q.b);
        return -1;
    }
    if (q.failed || send_frame(c, 'Q', &q) != 0) {
        free(q.b);
        set_error(err, "08006", "connection lost");
        return -1;
    }
    free(q.b);
    return 0;
}

/* The replies to one Q, up to its R: the last statement's result, or NULL
 * (err filled) when one failed or none ran ("no result"); *lost set when
 * the connection is. */
static nc_result *read_replies(nc_conn *c, nc_error *err, int *lost) {
    nc_result *cur = NULL, *last = NULL;
    int failed = 0;
    *lost = 0;
    for (;;) {
        char kind;
        unsigned char *body;
        size_t len;
        reader r;
        if (read_frame(c, &kind, &body, &len) != 0) {
            nc_result_free(cur);
            nc_result_free(last);
            set_error(err, "08006", "connection lost");
            *lost = 1;
            return NULL;
        }
        r.b = body;
        r.len = len;
        r.at = 0;
        r.bad = 0;
        switch (kind) {
        case 'C':
            nc_result_free(cur);
            cur = read_columns(&r);
            break;
        case 'D':
            if (cur && read_row(cur, &r) != 0) r.bad = 1;
            break;
        case 'K':
            c->answered++;
            if (!cur) cur = calloc(1, sizeof *cur);
            if (cur) {
                cur->command = get_str(&r);
                cur->count = get_le(&r, 8);
            }
            nc_result_free(last);
            last = cur;
            cur = NULL;
            break;
        case 'E':
            server_error(err, body, len);
            failed = 1;
            break;
        case 'I':
            /* A COPY wants data this call has none of. */
            refuse_copy(c);
            break;
        case 'R':
            on_ready(c, body, len);
            free(body);
            nc_result_free(cur);
            if (failed) {
                nc_result_free(last);
                return NULL;
            }
            if (!last) set_error(err, "", "no result");
            return last;
        default:
            r.bad = 1;
        }
        free(body);
        if (r.bad) {
            nc_result_free(cur);
            nc_result_free(last);
            set_error(err, "08P01", "malformed message from the server");
            *lost = 1;
            return NULL;
        }
    }
}

/* The connection failed: the next statement connects anew — refused
 * (08007) when a transaction block went with it. */
static void failed(nc_conn *c, int idle) {
    c->broken = 1;
    c->lost_txn = !idle;
}

/* Whether sql is a ROLLBACK (or ABORT): what a lost transaction block's
 * next statement may be. */
static int is_rollback(const char *sql) {
    char word[9];
    size_t n = 0;
    while (*sql == ' ' || *sql == '\t' || *sql == '\n' || *sql == '\r') sql++;
    while (n < 8 && ((*sql >= 'a' && *sql <= 'z') || (*sql >= 'A' && *sql <= 'Z'))) word[n++] = (char)(*sql++ | 0x20);
    word[n] = 0;
    if ((*sql >= 'a' && *sql <= 'z') || (*sql >= 'A' && *sql <= 'Z')) return 0;
    return strcmp(word, "rollback") == 0 || strcmp(word, "abort") == 0;
}

nc_result *nc_query(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, nc_error *err) {
    int lost, idle;
    nc_result *r;
    nc_error scratch;
    if (!err) err = &scratch;
    if (!c->again) {
        if (send_query(c, sql, params, nparams, 0, 0, err) != 0) return NULL;
        return read_replies(c, err, &lost);
    }
    /* A cluster: the failover's rules (nc_config's hosts). */
    if (c->lost_txn) {
        /* Its transaction went with the connection: not run alone on the
         * new server (but a ROLLBACK, which has nothing left to undo). */
        if (nc_reconnect(c, err) != 0) return NULL;
        c->lost_txn = 0;
        if (!is_rollback(sql)) {
            set_error(err, "08007", "the connection was lost inside a transaction block: its work is gone");
            return NULL;
        }
    }
    if (c->broken && nc_reconnect(c, err) != 0) return NULL;
    idle = c->status == 0;
    c->answered = 0;
    if (send_query(c, sql, params, nparams, 0, 0, err) != 0) {
        if (strcmp(err->code, "08006") != 0) return NULL;
        if (!idle) {
            failed(c, idle);
            return NULL;
        }
        /* Not sent: nothing ran. */
        if (nc_reconnect(c, err) != 0) return NULL;
        c->answered = 0;
        if (send_query(c, sql, params, nparams, 0, 0, err) != 0) {
            failed(c, idle);
            return NULL;
        }
    }
    r = read_replies(c, err, &lost);
    if (lost) failed(c, idle);
    if (!r && !lost && idle && c->answered == 0 && strcmp(err->code, "25006") == 0 &&
        (!c->again->target || strcmp(c->again->target, "primary") == 0)) {
        /* The first statement refused by a former primary: nothing ran. */
        if (nc_reconnect(c, err) != 0) return NULL;
        if (send_query(c, sql, params, nparams, 0, 0, err) != 0) {
            failed(c, idle);
            return NULL;
        }
        r = read_replies(c, err, &lost);
        if (lost) failed(c, idle);
    }
    return r;
}

int nc_pipeline(nc_conn *c, const nc_statement *stmts, size_t n, nc_result **results, nc_error *errors,
                nc_error *err) {
    size_t done = 0, i;
    nc_error scratch;
    for (i = 0; i < n; i++) results[i] = NULL;
    if (c->active) cursor_stop(c->active);
    while (done < n) {
        buf w = {0};
        size_t end = done;
        while (end < n) {
            buf q = {0};
            size_t before = w.len;
            if (query_body(c, &q, stmts[end].sql, stmts[end].params, stmts[end].nparams, 0, 0, err) != 0) {
                /* Those sent before are answered and read: in step. */
                free(q.b);
                free(w.b);
                return -1;
            }
            if (end > done && before + 5 + q.len > NC_PIPELINE_WINDOW) {
                free(q.b);
                break;
            }
            put_frame(&w, 'Q', &q);
            free(q.b);
            end++;
        }
        c->requests += end - done;
        if (w.failed || send_all(c, w.b, w.len) != 0) {
            free(w.b);
            set_error(err, "08006", "connection lost");
            return -1;
        }
        free(w.b);
        for (; done < end; done++) {
            int lost;
            nc_error *e = errors ? &errors[done] : &scratch;
            memset(e, 0, sizeof *e);
            results[done] = read_replies(c, e, &lost);
            if (lost) {
                *err = *e;
                return -1;
            }
            if (!results[done] && strcmp(e->message, "no result") == 0 && e->code[0] == 0) {
                /* A text without statements: an empty result. */
                results[done] = calloc(1, sizeof *results[done]);
                if (results[done]) results[done]->command = calloc(1, 1);
                memset(e, 0, sizeof *e);
            }
        }
    }
    return 0;
}

int64_t nc_execute_many(nc_conn *c, const char *sql, const nc_value *rows, size_t nrows, size_t nparams,
                        nc_error *err) {
    int own = c->status == 0;
    size_t n = nrows + (own ? 2 : 0), i, at = 0;
    nc_statement *stmts;
    nc_result **results;
    nc_error *errors;
    int64_t count = 0;
    int failed = 0;
    if (nrows == 0) return 0;
    stmts = calloc(n, sizeof *stmts);
    results = calloc(n, sizeof *results);
    errors = calloc(n, sizeof *errors);
    if (!stmts || !results || !errors) {
        free(stmts);
        free(results);
        free(errors);
        set_error(err, "", "out of memory");
        return -1;
    }
    if (own) stmts[at++].sql = "BEGIN";
    for (i = 0; i < nrows; i++, at++) {
        stmts[at].sql = sql;
        stmts[at].params = rows + i * nparams;
        stmts[at].nparams = nparams;
    }
    if (own) stmts[at++].sql = "COMMIT";
    if (nc_pipeline(c, stmts, n, results, errors, err) != 0) {
        failed = 1;
    } else {
        for (i = 0; i < n; i++) {
            if (!results[i]) {
                if (!failed) *err = errors[i];
                failed = 1;
            } else {
                count += (int64_t)results[i]->count;
            }
        }
    }
    for (i = 0; i < n; i++) nc_result_free(results[i]);
    free(stmts);
    free(results);
    free(errors);
    return failed ? -1 : count;
}

/* Where a column's buffers are in a batch (offsets into its body). */
typedef struct {
    size_t valid;   /* 0: no NULLs */
    size_t offsets; /* 0: a fixed width */
    size_t data, len;
} nc_view;

struct nc_cursor {
    nc_conn *c;
    nc_result *res; /* the columns, the current row, and the tag once ended */
    unsigned fetch;
    int format;     /* 0 rows, 2 columnar batches */
    int ready;      /* the server has said Ready: nothing more comes */
    int stopped;    /* ended before its last row: 1 another statement ran,
                       2 its connection closed or made anew */
    int failed;
    nc_error error; /* the statement's error, given at the end */
    unsigned char *batch; /* the current batch's body */
    size_t batch_len, batch_rows;
    nc_view *views;
};

/* A column's fixed width in a batch (DOCS.md section 10); 0: variable. */
static size_t batch_width(const nc_column *col) {
    switch (col->type) {
    case NC_BOOL: return 1;
    case NC_SMALLINT: return 2;
    case NC_INTEGER: case NC_REAL: case NC_DATE: return 4;
    case NC_INT: case NC_FLOAT: case NC_TIMESTAMP: case NC_TIMESTAMPTZ: case NC_TIME: return 8;
    case NC_INTERVAL: case NC_UUID: return 16;
    case NC_NUMERIC: return 17;
    default: return 0;
    }
}

static size_t align8(size_t at) { return (at + 7) & ~(size_t)7; }

/* B: lays out the batch in body (taken); nonzero when malformed. */
static int read_batch(nc_cursor *cur, unsigned char *body, size_t len) {
    size_t n, at = 4, i, ncols = cur->res->ncolumns;
    free(cur->batch);
    free(cur->views);
    cur->batch = body;
    cur->batch_len = len;
    cur->batch_rows = 0;
    cur->views = calloc(ncols ? ncols : 1, sizeof *cur->views);
    if (!cur->views || len < 4) return -1;
    n = (size_t)body[0] | (size_t)body[1] << 8 | (size_t)body[2] << 16 | (size_t)body[3] << 24;
    for (i = 0; i < ncols; i++) {
        nc_view *v = &cur->views[i];
        size_t w = batch_width(&cur->res->columns[i]);
        if (at >= len) return -1;
        if (body[at++]) {
            at = align8(at);
            v->valid = at;
            at += (n + 7) / 8;
        }
        at = align8(at);
        if (w) {
            v->data = at;
            v->len = n * w;
        } else {
            size_t end;
            v->offsets = at;
            if (at + (n + 1) * 4 > len) return -1;
            end = (size_t)body[at + 4 * n] | (size_t)body[at + 4 * n + 1] << 8 | (size_t)body[at + 4 * n + 2] << 16 |
                  (size_t)body[at + 4 * n + 3] << 24;
            at = align8(at + (n + 1) * 4);
            v->data = at;
            v->len = end;
        }
        at = align8(v->data + v->len);
        if (at > len) return -1;
    }
    cur->batch_rows = n;
    return 0;
}

/* Ready: the statement and the cursor's hold on the connection end. */
static void cursor_end(nc_cursor *cur, const unsigned char *body, size_t len) {
    on_ready(cur->c, body, len);
    cur->ready = 1;
    cur->c->active = NULL;
}

static void clear_row(nc_result *res) {
    size_t i;
    for (i = 0; i < res->nrows * res->ncolumns; i++) free_value(&res->values[i]);
    res->nrows = 0;
}

static nc_cursor *cursor_open(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, int format,
                              unsigned fetch, nc_error *err);

nc_cursor *nc_cursor_open(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, unsigned fetch,
                          nc_error *err) {
    return cursor_open(c, sql, params, nparams, 0, c->version < 6 ? 0 : fetch ? fetch : NC_DEFAULT_FETCH, err);
}

nc_cursor *nc_batches_open(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, unsigned rows,
                           nc_error *err) {
    if (c->version < 7) {
        set_error(err, "0A000", "columnar results need protocol version 7");
        return NULL;
    }
    return cursor_open(c, sql, params, nparams, 2, rows ? rows : NC_DEFAULT_BATCH, err);
}

static nc_cursor *cursor_open(nc_conn *c, const char *sql, const nc_value *params, size_t nparams, int format,
                              unsigned fetch, nc_error *err) {
    nc_cursor *cur = calloc(1, sizeof *cur);
    if (!cur) {
        set_error(err, "", "out of memory");
        return NULL;
    }
    cur->c = c;
    cur->format = format;
    cur->fetch = fetch;
    if (send_query(c, sql, params, nparams, format, cur->fetch, err) != 0) {
        free(cur);
        return NULL;
    }
    for (;;) {
        char kind;
        unsigned char *body;
        size_t len;
        reader r;
        if (read_frame(c, &kind, &body, &len) != 0) {
            nc_cursor_close(cur);
            set_error(err, "08006", "connection lost");
            return NULL;
        }
        r.b = body;
        r.len = len;
        r.at = 0;
        r.bad = 0;
        switch (kind) {
        case 'C':
            nc_result_free(cur->res);
            cur->res = read_columns(&r);
            free(body);
            if (!cur->res || r.bad) {
                cur->ready = 1;
                nc_cursor_close(cur);
                set_error(err, "08P01", "malformed message from the server");
                return NULL;
            }
            c->active = cur;
            return cur;
        case 'K':
            if (!cur->res) cur->res = calloc(1, sizeof *cur->res);
            if (cur->res) {
                cur->res->command = get_str(&r);
                cur->res->count = get_le(&r, 8);
            }
            break;
        case 'E':
            server_error(err, body, len);
            cur->failed = 1;
            break;
        case 'I':
            refuse_copy(c);
            break;
        case 'R':
            cursor_end(cur, body, len);
            free(body);
            if (cur->failed) {
                nc_cursor_close(cur);
                return NULL;
            }
            if (!cur->res) cur->res = calloc(1, sizeof *cur->res);
            return cur;
        default:
            r.bad = 1;
        }
        free(body);
        if (r.bad) {
            cur->ready = 1;
            nc_cursor_close(cur);
            set_error(err, "08P01", "malformed message from the server");
            return NULL;
        }
    }
}

int nc_cursor_next(nc_cursor *cur, nc_error *err) {
    nc_conn *c = cur->c;
    if (cur->res) clear_row(cur->res);
    if (cur->stopped) {
        set_error(err, cur->stopped == 1 ? "" : "08006",
                  cur->stopped == 1 ? "this cursor was stopped: another statement ran on its connection"
                                    : "this cursor's connection was closed before its last row");
        return -1;
    }
    while (!cur->ready) {
        char kind;
        unsigned char *body;
        size_t len;
        reader r;
        if (read_frame(c, &kind, &body, &len) != 0) {
            cur->ready = 1;
            if (c->active == cur) c->active = NULL;
            set_error(err, "08006", "connection lost");
            return -1;
        }
        r.b = body;
        r.len = len;
        r.at = 0;
        r.bad = 0;
        switch (kind) {
        case 'D':
            if (cur->format != 0 || read_row(cur->res, &r) != 0) {
                r.bad = 1;
                break;
            }
            free(body);
            return 1;
        case 'B':
            /* The batch keeps its body: its buffers are read in place. */
            if (cur->format != 2 || read_batch(cur, body, len) != 0) {
                cur->ready = 1;
                if (c->active == cur) c->active = NULL;
                set_error(err, "08P01", "malformed batch from the server");
                return -1;
            }
            return 1;
        case 'S': {
            /* The batch is read: the next. */
            buf f = {0};
            put_le(&f, cur->fetch, 4);
            if (f.failed || send_frame(c, 'F', &f) != 0) r.bad = 1;
            free(f.b);
            break;
        }
        case 'K':
            free(cur->res->command);
            cur->res->command = get_str(&r);
            cur->res->count = get_le(&r, 8);
            break;
        case 'E':
            server_error(&cur->error, body, len);
            cur->failed = 1;
            break;
        case 'I':
            refuse_copy(c);
            break;
        case 'R':
            cursor_end(cur, body, len);
            free(body);
            if (cur->failed) {
                cur->failed = 0;
                if (err) *err = cur->error;
                return -1;
            }
            return 0;
        default:
            r.bad = 1;
        }
        free(body);
        if (r.bad) {
            cur->ready = 1;
            if (c->active == cur) c->active = NULL;
            set_error(err, "08P01", "malformed message from the server");
            return -1;
        }
    }
    return 0;
}

const nc_result *nc_cursor_result(const nc_cursor *cur) { return cur->res; }

size_t nc_batch_rows(const nc_cursor *cur) { return cur->batch ? cur->batch_rows : 0; }

const void *nc_batch_data(const nc_cursor *cur, size_t col, size_t *len) {
    if (!cur->batch || col >= cur->res->ncolumns) return NULL;
    if (len) *len = cur->views[col].len;
    return cur->batch + cur->views[col].data;
}

const uint32_t *nc_batch_offsets(const nc_cursor *cur, size_t col) {
    if (!cur->batch || col >= cur->res->ncolumns || !cur->views[col].offsets) return NULL;
    return (const uint32_t *)(const void *)(cur->batch + cur->views[col].offsets);
}

const uint8_t *nc_batch_validity(const nc_cursor *cur, size_t col) {
    if (!cur->batch || col >= cur->res->ncolumns || !cur->views[col].valid) return NULL;
    return cur->batch + cur->views[col].valid;
}

int nc_batch_is_null(const nc_cursor *cur, size_t col, size_t row) {
    const uint8_t *v = nc_batch_validity(cur, col);
    return v ? !(v[row / 8] >> (row % 8) & 1) : 0;
}

/* Reads to Ready, skipping rows and answering a pause with c. */
static void cursor_drain(nc_cursor *cur) {
    nc_conn *c = cur->c;
    if (cur->res) clear_row(cur->res);
    while (!cur->ready) {
        char kind;
        unsigned char *body;
        size_t len;
        if (read_frame(c, &kind, &body, &len) != 0) {
            cur->ready = 1;
            break;
        }
        if (kind == 'S') {
            send_frame(c, 'c', NULL);
        } else if (kind == 'K' && cur->res) {
            reader r = {body, len, 0, 0};
            free(cur->res->command);
            cur->res->command = get_str(&r);
            cur->res->count = get_le(&r, 8);
        } else if (kind == 'R') {
            cursor_end(cur, body, len);
        }
        free(body);
    }
    if (c && c->active == cur) c->active = NULL;
}

/* Another statement is to run on the connection: the cursor ended (what
 * is left skipped), its next read an error — not an end that looks like
 * its last row. */
static void cursor_stop(nc_cursor *cur) {
    if (!cur->ready) cur->stopped = 1;
    cursor_drain(cur);
}

void nc_cursor_stop(nc_cursor *cur) {
    if (cur) cursor_drain(cur);
}

void nc_cursor_close(nc_cursor *cur) {
    if (!cur) return;
    cursor_drain(cur);
    nc_result_free(cur->res);
    free(cur->batch);
    free(cur->views);
    free(cur);
}

int nc_copy_start(nc_conn *c, const char *sql, nc_error *err) {
    char kind;
    unsigned char *body;
    size_t len;
    if (c->version < 7) {
        set_error(err, "0A000", "COPY FROM STDIN needs protocol version 7");
        return -1;
    }
    if (send_query(c, sql, NULL, 0, 0, 0, err) != 0) return -1;
    if (read_frame(c, &kind, &body, &len) != 0) {
        set_error(err, "08006", "connection lost");
        return -1;
    }
    if (kind == 'I') {
        free(body);
        return 1;
    }
    free(c->copy_body);
    c->copy_kind = kind;
    c->copy_body = body;
    c->copy_len = len;
    return 0;
}

int nc_copy_write(nc_conn *c, const void *data, size_t len, nc_error *err) {
    buf d = {0};
    int rc;
    if (len == 0) return 0;
    put(&d, data, len);
    rc = d.failed || send_frame(c, 'd', &d) != 0 ? -1 : 0;
    free(d.b);
    if (rc) set_error(err, "08006", "connection lost");
    return rc;
}

int64_t nc_copy_end(nc_conn *c, const char *fail, nc_error *err) {
    int64_t count = 0;
    int failed = 0;
    if (!c->copy_body) {
        buf m = {0};
        if (fail) put_str(&m, fail);
        if (m.failed || send_frame(c, fail ? 'f' : 'e', &m) != 0) {
            free(m.b);
            set_error(err, "08006", "connection lost");
            return -1;
        }
        free(m.b);
    }
    for (;;) {
        char kind;
        unsigned char *body;
        size_t len;
        if (c->copy_body) {
            kind = c->copy_kind;
            body = c->copy_body;
            len = c->copy_len;
            c->copy_body = NULL;
        } else if (read_frame(c, &kind, &body, &len) != 0) {
            set_error(err, "08006", "connection lost");
            return -1;
        }
        if (kind == 'K') {
            reader r = {body, len, 0, 0};
            free(get_str(&r));
            count = (int64_t)get_le(&r, 8);
        } else if (kind == 'E') {
            server_error(err, body, len);
            failed = 1;
        } else if (kind == 'R') {
            on_ready(c, body, len);
            free(body);
            return failed ? -1 : count;
        }
        free(body);
    }
}

int64_t nc_copy(nc_conn *c, const char *sql, const void *data, size_t len, nc_error *err) {
    int rc = nc_copy_start(c, sql, err);
    if (rc < 0) return -1;
    if (rc == 1 && nc_copy_write(c, data, len, err) != 0) return -1;
    return nc_copy_end(c, NULL, err);
}

int nc_status(const nc_conn *c) { return c->status; }
int nc_role(const nc_conn *c) { return c->role; }
uint64_t nc_last_commit(const nc_conn *c) { return c->last_commit; }
const char *nc_server_host(const nc_conn *c) { return c->at_host; }
uint16_t nc_server_port(const nc_conn *c) { return c->at_port; }

/* ------------------------------------------------------------- a cluster */

/* A copy of cfg that owns its strings (one block, freed with free). */
static nc_config *config_keep(const nc_config *cfg) {
    const char **f[11];
    nc_config *k;
    size_t n = sizeof *k, i;
    char *at;
    k = malloc(sizeof *k);
    if (!k) return NULL;
    *k = *cfg;
    f[0] = &k->host, f[1] = &k->user, f[2] = &k->password, f[3] = &k->database;
    f[4] = &k->client_name, f[5] = &k->tls_ca, f[6] = &k->tls_cert, f[7] = &k->tls_key;
    f[8] = &k->token, f[9] = &k->hosts, f[10] = &k->target;
    for (i = 0; i < 11; i++)
        if (*f[i]) n += strlen(*f[i]) + 1;
    free(k);
    k = malloc(n);
    if (!k) return NULL;
    *k = *cfg;
    f[0] = &k->host, f[1] = &k->user, f[2] = &k->password, f[3] = &k->database;
    f[4] = &k->client_name, f[5] = &k->tls_ca, f[6] = &k->tls_cert, f[7] = &k->tls_key;
    f[8] = &k->token, f[9] = &k->hosts, f[10] = &k->target;
    at = (char *)(k + 1);
    for (i = 0; i < 11; i++) {
        if (*f[i]) {
            size_t len = strlen(*f[i]) + 1;
            memcpy(at, *f[i], len);
            *f[i] = at;
            at += len;
        }
    }
    return k;
}

/* Keeps on c what a second connection to its server needs: how it was
 * reached and its TLS, not what it logs in with.  (Out of memory: no
 * cancellation from this connection.) */
static void keep_made(nc_conn *c, const nc_config *cfg) {
    nc_config d = nc_default_config(), k = *cfg;
    if (!k.host) k.host = d.host;
    k.user = k.password = k.token = k.database = k.client_name = NULL;
    k.hosts = k.target = NULL;
    c->made = config_keep(&k);
}

struct nc_cancel_token {
    nc_config *cfg; /* NULL: of nc_connect_io's, for nc_cancel_io */
    struct sockaddr_storage at; /* the address reached, not its name */
    socklen_t at_len;
    char address[64]; /* the same, of a dial's */
    uint32_t session;
    unsigned char secret[16];
    uint64_t request;
};

nc_cancel_token *nc_cancel_token_new(const nc_conn *c) {
    nc_cancel_token *t;
    if (!c || c->version < 17) return NULL;
    if (c->dialed ? !c->made : !c->io.send && (!c->made || c->sock == NC_BAD_SOCKET)) return NULL;
    t = calloc(1, sizeof *t);
    if (!t) return NULL;
    t->session = c->session;
    memcpy(t->secret, c->secret, sizeof t->secret);
    t->request = c->requests + 1;
    if (c->io.send && !c->dialed) return t;
    t->cfg = config_keep(c->made);
    if (c->dialed) {
        memcpy(t->address, c->address, sizeof t->address);
        if (t->cfg) return t;
        nc_cancel_token_free(t);
        return NULL;
    }
#ifndef _WIN32
    if (t->cfg && t->cfg->host[0] == '/') {
        struct sockaddr_un local;
        memset(&local, 0, sizeof local);
        local.sun_family = AF_UNIX;
        memcpy(local.sun_path, t->cfg->host, strlen(t->cfg->host) + 1); /* (fitted when c connected) */
        memcpy(&t->at, &local, sizeof local);
        t->at_len = sizeof local;
    } else
#endif
    {
        t->at_len = sizeof t->at;
        if (getpeername(c->sock, (struct sockaddr *)&t->at, &t->at_len) != 0) t->at_len = 0;
    }
    if (!t->cfg || t->at_len == 0) {
        nc_cancel_token_free(t);
        return NULL;
    }
    return t;
}

void nc_cancel_token_free(nc_cancel_token *t) {
    if (!t) return;
    free(t->cfg);
    free(t);
}

/* The token's cancellation sent on c, a connection made for it (freed). */
static int ask_cancel(nc_conn *c, const nc_cancel_token *t, nc_error *err) {
    buf m = {0};
    char kind;
    unsigned char *body = NULL;
    size_t len;
    int stopped = -1;
    put_le(&m, NC_PROTOCOL_VERSION, 2);
    put_le(&m, t->session, 4);
    put(&m, t->secret, sizeof t->secret);
    put_le(&m, t->request, 8);
    if (!m.failed && send_frame(c, 'q', &m) == 0 && read_frame(c, &kind, &body, &len) == 0) {
        if (kind == 'K') {
            reader r = {body, len, 0, 0};
            free(get_str(&r));
            stopped = get_le(&r, 8) != 0;
            if (r.bad) stopped = -1;
        } else if (kind == 'E') {
            server_error(err, body, len);
            free(body);
            free(m.b);
            drop_conn(c);
            return -1;
        }
        free(body);
    }
    if (stopped < 0) set_error(err, "08006", "the cancellation was not answered");
    free(m.b);
    drop_conn(c);
    return stopped;
}

int nc_cancel_io(const nc_cancel_token *t, const nc_io *io, nc_error *err) {
    nc_conn *c = io && io->send && io->recv ? calloc(1, sizeof *c) : NULL;
    if (!c) {
        set_error(err, "", io && io->send && io->recv ? "out of memory" : "nc_cancel_io needs send and recv");
        if (io && io->close) io->close(io->context);
        return -1;
    }
    c->sock = NC_BAD_SOCKET;
    c->io = *io;
    return ask_cancel(c, t, err);
}

int nc_cancel(const nc_cancel_token *t, nc_error *err) {
    nc_conn *c;
    int one = 1;
#ifdef _WIN32
    DWORD wait = 10000;
#else
    struct timeval wait = {10, 0};
#endif
    if (!t->cfg) {
        set_error(err, "0A000", "a connection of nc_connect_io's: nc_cancel_io, over another of its kind");
        return -1;
    }
    if (t->cfg->dial) {
        c = dial(t->cfg, t->address, err);
        return c ? ask_cancel(c, t, err) : -1;
    }
    c = calloc(1, sizeof *c);
    if (!c) {
        set_error(err, "", "out of memory");
        return -1;
    }
    c->sock = socket(t->at.ss_family, SOCK_STREAM, 0);
    if (c->sock == NC_BAD_SOCKET) {
        set_error(err, "08001", "cannot connect to cancel the statement");
        drop_conn(c);
        return -1;
    }
#ifdef SO_NOSIGPIPE
    setsockopt(c->sock, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
#endif
    setsockopt(c->sock, SOL_SOCKET, SO_RCVTIMEO, (const char *)&wait, sizeof wait);
    if (t->at.ss_family != AF_UNIX) setsockopt(c->sock, IPPROTO_TCP, TCP_NODELAY, (const char *)&one, sizeof one);
    if (connect(c->sock, (const struct sockaddr *)&t->at, t->at_len) != 0) {
        set_error(err, "08001", "cannot connect to cancel the statement");
        drop_conn(c);
        return -1;
    }
    if ((t->cfg->tls || t->cfg->tls_ca) && start_tls(c, t->cfg, t->cfg->host, err) != 0) {
        drop_conn(c);
        return -1;
    }
    return ask_cancel(c, t, err);
}

#define NC_MAX_SERVERS 32

typedef struct {
    char host[256];
    uint16_t port;
} nc_server;

/* "host", "host:port", "[v6]", "[v6]:port" (len bytes of p). */
static int parse_server(const char *p, size_t len, nc_server *out) {
    const char *colon = NULL;
    size_t i, hl;
    out->port = NC_DEFAULT_PORT;
    if (len && p[0] == '[') {
        const char *end = memchr(p, ']', len);
        if (!end) return -1;
        hl = (size_t)(end - p - 1);
        if (hl >= sizeof out->host) return -1;
        memcpy(out->host, p + 1, hl);
        out->host[hl] = 0;
        if ((size_t)(end - p) + 1 < len) {
            if (end[1] != ':') return -1;
            out->port = (uint16_t)atoi(end + 2);
        }
        return 0;
    }
    for (i = 0; i < len; i++)
        if (p[i] == ':') colon = p + i;
    hl = colon ? (size_t)(colon - p) : len;
    if (hl == 0 || hl >= sizeof out->host) return -1;
    memcpy(out->host, p, hl);
    out->host[hl] = 0;
    if (colon) out->port = (uint16_t)atoi(colon + 1);
    return 0;
}

/* The target as a number: 0 primary, 1 any, 2 replica, 3 prefer-replica;
 * -1 unknown. */
static int target_of(const char *t) {
    if (!t || !strcmp(t, "primary")) return 0;
    if (!strcmp(t, "any")) return 1;
    if (!strcmp(t, "replica")) return 2;
    if (!strcmp(t, "prefer-replica")) return 3;
    return -1;
}

static void sleep_ms(unsigned ms) {
#ifdef _WIN32
    Sleep(ms);
#else
    struct timespec t;
    t.tv_sec = ms / 1000;
    t.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&t, NULL);
#endif
}

static uint64_t now_ms(void) {
#ifdef _WIN32
    return (uint64_t)GetTickCount64();
#else
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000u + (uint64_t)t.tv_nsec / 1000000u;
#endif
}

/* The first of cfg's servers that is what its target asks for. */
static nc_conn *connect_cluster(const nc_config *cfg, nc_error *err) {
    nc_server servers[NC_MAX_SERVERS];
    size_t n = 0, i;
    int target = target_of(cfg->target);
    const char *p = cfg->hosts;
    nc_conn *fallback = NULL;
    nc_error scratch;
    if (!err) err = &scratch;
    if (target < 0) {
        set_error(err, "22023", "target %s: primary, any, replica or prefer-replica", cfg->target);
        return NULL;
    }
    snprintf(servers[0].host, sizeof servers[0].host, "%s", cfg->host ? cfg->host : "127.0.0.1");
    servers[0].port = cfg->port ? cfg->port : NC_DEFAULT_PORT;
    n = 1;
    while (p && *p) {
        const char *end = strchr(p, ',');
        size_t len = end ? (size_t)(end - p) : strlen(p);
        if (len) {
            if (n == NC_MAX_SERVERS || parse_server(p, len, &servers[n]) != 0) {
                set_error(err, "22023", "hosts: not host:port,…");
                return NULL;
            }
            n++;
        }
        p = end ? end + 1 : NULL;
    }
    if (cfg->load_balance) {
        uint64_t x = now_ms() ^ (uint64_t)(uintptr_t)&x;
        for (i = n - 1; i > 0; i--) {
            nc_server t;
            size_t j;
            x ^= x << 13, x ^= x >> 7, x ^= x << 17;
            j = (size_t)(x % (i + 1));
            t = servers[i], servers[i] = servers[j], servers[j] = t;
        }
    }
    set_error(err, "08006", "no server to connect to");
    for (i = 0; i < n; i++) {
        nc_config one = *cfg;
        nc_conn *c;
        int role;
        one.host = servers[i].host;
        one.port = servers[i].port;
        c = connect_one(&one, err);
        if (!c) continue;
        memcpy(c->at_host, servers[i].host, sizeof c->at_host); /* both 256, NUL-ended */
        c->at_port = servers[i].port;
        /* Without a role (an older server): taken for a primary. */
        role = c->role < 0 ? NC_ROLE_PRIMARY : c->role;
        if (target == 1 || (target == 0 && role == NC_ROLE_PRIMARY) ||
            (target >= 2 && role == NC_ROLE_REPLICA)) {
            nc_close(fallback);
            c->again = config_keep(cfg);
            if (!c->again) {
                nc_close(c);
                set_error(err, "", "out of memory");
                return NULL;
            }
            return c;
        }
        if (target == 3 && role == NC_ROLE_PRIMARY && !fallback) {
            fallback = c;
            continue;
        }
        set_error(err, "08006", "%s:%u is %s", servers[i].host, (unsigned)servers[i].port,
                  role == NC_ROLE_REPLICA   ? "a replica"
                  : role == NC_ROLE_PRIMARY ? "a primary"
                                            : "a primary taking no writes");
        nc_close(c);
    }
    if (fallback) {
        fallback->again = config_keep(cfg);
        if (!fallback->again) {
            nc_close(fallback);
            set_error(err, "", "out of memory");
            return NULL;
        }
    }
    return fallback;
}

int nc_reconnect(nc_conn *c, nc_error *err) {
    nc_config d = nc_default_config();
    const nc_config *cfg = c->again ? c->again : &d;
    uint64_t until = now_ms() + (uint64_t)(cfg->failover_timeout_ms > 0 ? cfg->failover_timeout_ms : 30000);
    unsigned wait = 50;
    nc_conn *n;
    nc_config *again;
    uint64_t token;
    for (;;) {
        n = c->again ? connect_cluster(c->again, err) : NULL;
        if (n) break;
        if (!c->again) {
            set_error(err, "", "nc_reconnect: the connection was made with one host");
            return -1;
        }
        if (now_ms() + wait >= until) return -1;
        sleep_ms(wait);
        wait = wait * 2 > 1000 ? 1000 : wait * 2;
    }
    /* The old connection's transport closed; the new one in its place,
     * the configuration and the token kept. */
    if (c->active) {
        if (!c->active->ready) c->active->stopped = 2;
        c->active->ready = 1;
        c->active->c = NULL;
    }
#ifdef NC_WITH_OPENSSL
    if (c->ssl) SSL_free(c->ssl);
    if (c->ssl_ctx) SSL_CTX_free(c->ssl_ctx);
#endif
    if (c->sock != NC_BAD_SOCKET) nc_closesocket(c->sock);
    if (c->io.close) c->io.close(c->io.context);
    free(c->copy_body);
    free(c->made);
    free(n->again);
    again = c->again;
    token = c->last_commit;
    *c = *n;
    c->again = again;
    if (token > c->last_commit) c->last_commit = token;
    free(n);
    return 0;
}

int nc_wait_commit(nc_conn *c, uint64_t token, uint32_t timeout_ms, nc_error *err) {
    nc_value p[2];
    nc_result *r;
    const nc_value *v;
    int seen;
    p[0] = nc_int((int64_t)token);
    p[1] = nc_int((int64_t)timeout_ms);
    r = nc_query(c, "SELECT nc_wait_commit($1, $2)", p, 2, err);
    if (!r) return -1;
    v = nc_rows(r) > 0 ? nc_value_at(r, 0, 0) : NULL;
    seen = v && v->type == NC_BOOL ? (v->as.boolean ? 1 : 0) : -1;
    nc_result_free(r);
    if (seen < 0) set_error(err, "08P01", "nc_wait_commit gave no answer");
    return seen;
}
const char *nc_server_version(const nc_conn *c) { return c->server; }
uint32_t nc_session_id(const nc_conn *c) { return c->session; }

void nc_close(nc_conn *c) {
    if (!c) return;
    /* A cursor still open outlives it, ended. */
    if (c->active) {
        if (!c->active->ready) c->active->stopped = 2;
        c->active->ready = 1;
        c->active->c = NULL;
    }
    send_frame(c, 'X', NULL);
    free(c->copy_body);
    drop_conn(c);
}

size_t nc_columns(const nc_result *r) { return r->ncolumns; }
const char *nc_column_name(const nc_result *r, size_t col) { return col < r->ncolumns ? r->columns[col].name : NULL; }
nc_type nc_column_type(const nc_result *r, size_t col) { return col < r->ncolumns ? r->columns[col].type : NC_NULL; }
nc_type nc_column_element(const nc_result *r, size_t col) { return col < r->ncolumns ? r->columns[col].element : NC_NULL; }
const char *nc_column_type_name(const nc_result *r, size_t col) { return col < r->ncolumns ? r->columns[col].type_name : NULL; }
size_t nc_rows(const nc_result *r) { return r->nrows; }
const nc_value *nc_value_at(const nc_result *r, size_t row, size_t col) {
    return row < r->nrows && col < r->ncolumns ? &r->values[row * r->ncolumns + col] : NULL;
}
const char *nc_command(const nc_result *r) { return r->command ? r->command : ""; }
uint64_t nc_count(const nc_result *r) { return r->count; }

/* ----------------------------------------------------------------- values */

nc_value nc_null(void) { nc_value v; memset(&v, 0, sizeof v); return v; }
nc_value nc_bool(int b) { nc_value v = nc_null(); v.type = NC_BOOL; v.as.boolean = b != 0; return v; }
nc_value nc_int(int64_t i) { nc_value v = nc_null(); v.type = NC_INT; v.as.integer = i; return v; }
nc_value nc_float(double f) { nc_value v = nc_null(); v.type = NC_FLOAT; v.as.real = f; return v; }
nc_value nc_smallint(int16_t i) { nc_value v = nc_null(); v.type = NC_SMALLINT; v.as.integer = i; return v; }
nc_value nc_integer(int32_t i) { nc_value v = nc_null(); v.type = NC_INTEGER; v.as.integer = i; return v; }
nc_value nc_real(float f) { nc_value v = nc_null(); v.type = NC_REAL; v.as.real4 = f; return v; }
nc_value nc_bytea(const uint8_t *data, size_t len) {
    nc_value v = nc_null();
    v.type = NC_BYTEA;
    v.as.bytes.ptr = data;
    v.as.bytes.len = len;
    return v;
}
nc_value nc_time(int64_t us) { nc_value v = nc_null(); v.type = NC_TIME; v.as.time = us; return v; }
static nc_value net_value(nc_type t, int family, const uint8_t *addr, int bits) {
    nc_value v = nc_null();
    v.type = t;
    v.as.net.family = (uint8_t)(family == 6 ? 6 : 4);
    v.as.net.bits = (uint8_t)bits;
    memcpy(v.as.net.addr, addr, family == 6 ? 16 : 4);
    return v;
}
nc_value nc_inet(int family, const uint8_t *addr, int bits) { return net_value(NC_INET, family, addr, bits); }
nc_value nc_cidr(int family, const uint8_t *addr, int bits) { return net_value(NC_CIDR, family, addr, bits); }

static int hex_digit(char c);

static int parse_v4(const char *s, size_t n, uint8_t out[4]) {
    size_t i = 0;
    int k;
    for (k = 0; k < 4; k++) {
        unsigned x = 0, digits = 0;
        while (i < n && s[i] >= '0' && s[i] <= '9' && digits < 3) x = x * 10 + (unsigned)(s[i++] - '0'), digits++;
        if (!digits || x > 255) return -1;
        out[k] = (uint8_t)x;
        if (k < 3 && (i >= n || s[i++] != '.')) return -1;
    }
    return i == n ? 0 : -1;
}

int nc_inet_parse(const char *text, nc_value *out) {
    const char *slash = strchr(text, '/');
    size_t n = slash ? (size_t)(slash - text) : strlen(text);
    uint8_t addr[16] = {0};
    int family, bits;
    if (!memchr(text, ':', n)) {
        if (parse_v4(text, n, addr) != 0) return -1;
        family = 4;
    } else {
        /* Groups before and after "::", and an IPv4 tail. */
        uint16_t head[8], tail[8];
        size_t nh = 0, nt = 0, i = 0;
        int gap = 0;
        uint16_t *g = head;
        size_t *ng = &nh;
        if (n >= 2 && text[0] == ':' && text[1] == ':') {
            gap = 1;
            g = tail;
            ng = &nt;
            i = 2;
        }
        while (i < n) {
            size_t j = i;
            unsigned x = 0;
            while (j < n && text[j] != ':' && text[j] != '.') j++;
            if (j < n && text[j] == '.') {
                uint8_t v4[4];
                size_t end = i;
                while (end < n && text[end] != ':') end++;
                if (end != n || *ng > 6 || parse_v4(text + i, n - i, v4) != 0) return -1;
                g[(*ng)++] = (uint16_t)(v4[0] << 8 | v4[1]);
                g[(*ng)++] = (uint16_t)(v4[2] << 8 | v4[3]);
                i = n;
                break;
            }
            if (j == i || j - i > 4 || *ng >= 8) return -1;
            for (; i < j; i++) {
                int d = hex_digit(text[i]);
                if (d < 0) return -1;
                x = x * 16 + (unsigned)d;
            }
            g[(*ng)++] = (uint16_t)x;
            if (i < n) {
                i++; /* ':' */
                if (i < n && text[i] == ':') {
                    if (gap) return -1;
                    gap = 1;
                    g = tail;
                    ng = &nt;
                    i++;
                } else if (i == n) {
                    return -1;
                }
            }
        }
        if (gap ? nh + nt > 7 : nh != 8) return -1;
        for (i = 0; i < nh; i++) addr[2 * i] = (uint8_t)(head[i] >> 8), addr[2 * i + 1] = (uint8_t)head[i];
        for (i = 0; i < nt; i++) {
            size_t at = 8 - nt + i;
            addr[2 * at] = (uint8_t)(tail[i] >> 8);
            addr[2 * at + 1] = (uint8_t)tail[i];
        }
        family = 6;
    }
    bits = family == 4 ? 32 : 128;
    if (slash) {
        char *end;
        long b = strtol(slash + 1, &end, 10);
        if (*end || end == slash + 1 || b < 0 || b > bits) return -1;
        bits = (int)b;
    }
    *out = nc_inet(family, addr, bits);
    return 0;
}
nc_value nc_text(const char *s) {
    nc_value v = nc_null();
    if (!s) return v;
    v.type = NC_TEXT;
    v.as.text.ptr = s;
    v.as.text.len = strlen(s);
    return v;
}
nc_value nc_json(const char *text) {
    nc_value v = nc_text(text);
    if (text) v.type = NC_JSON;
    return v;
}
nc_value nc_date(int32_t days) { nc_value v = nc_null(); v.type = NC_DATE; v.as.date = days; return v; }
nc_value nc_timestamp(int64_t us) { nc_value v = nc_null(); v.type = NC_TIMESTAMP; v.as.timestamp = us; return v; }
nc_value nc_timestamptz(int64_t us) { nc_value v = nc_null(); v.type = NC_TIMESTAMPTZ; v.as.timestamp = us; return v; }
nc_value nc_interval(int32_t months, int32_t days, int64_t micros) {
    nc_value v = nc_null();
    v.type = NC_INTERVAL;
    v.as.interval.months = months;
    v.as.interval.days = days;
    v.as.interval.micros = micros;
    return v;
}
nc_value nc_array(const nc_value *items, size_t len) {
    nc_value v = nc_null();
    v.type = NC_ARRAY;
    v.as.array.items = items;
    v.as.array.len = len;
    return v;
}

nc_value nc_uuid_value(nc_uuid u) {
    nc_value v = nc_null();
    v.type = NC_UUID;
    v.as.uuid = u;
    return v;
}

nc_value nc_vector(const float *components, size_t dims) {
    nc_value v = nc_null();
    v.type = NC_VECTOR;
    v.as.vector.ptr = components;
    v.as.vector.len = dims;
    return v;
}

nc_value nc_sparsevec(uint32_t dims, const uint32_t *indices, const float *values, size_t nnz) {
    nc_value v = nc_null();
    v.type = NC_SPARSEVEC;
    v.as.sparse.dims = dims;
    v.as.sparse.indices = indices;
    v.as.sparse.values = values;
    v.as.sparse.nnz = nnz;
    return v;
}

nc_value nc_ext(const char *type_name, const uint8_t *data, size_t len) {
    nc_value v = nc_null();
    v.type = NC_EXT;
    v.as.ext.type_name = type_name;
    v.as.ext.data = data;
    v.as.ext.len = len;
    return v;
}

static int hex_digit(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

int nc_uuid_parse(const char *text, nc_uuid *out) {
    const char *p = text;
    size_t len = strlen(text);
    int n = 0, hyphen_ok = 0, braces = 0;
    memset(out, 0, sizeof *out);
    if (len && p[0] == '{') {
        if (p[len - 1] != '}') return -1;
        braces = 1;
        p++;
        len -= 2;
    }
    for (; len > 0; p++, len--) {
        int d;
        if (*p == '-') {
            if (!hyphen_ok) return -1;
            hyphen_ok = 0;
            continue;
        }
        d = hex_digit(*p);
        if (d < 0 || n == 32) return -1;
        out->bytes[n / 2] |= (uint8_t)(n % 2 == 0 ? d << 4 : d);
        n++;
        hyphen_ok = n % 4 == 0 && n < 32;
    }
    (void)braces;
    return n == 32 && p[-1] != '-' ? 0 : -1;
}

/* 128-bit magnitudes as four 32-bit limbs, most significant first. */
typedef struct { uint32_t l[4]; } u128;

static int mul10_add(u128 *x, unsigned d) {
    uint64_t carry = d;
    int i;
    for (i = 3; i >= 0; i--) {
        uint64_t t = (uint64_t)x->l[i] * 10 + carry;
        x->l[i] = (uint32_t)t;
        carry = t >> 32;
    }
    return carry != 0;
}

static unsigned divmod10(u128 *x) {
    uint64_t rem = 0;
    int i;
    for (i = 0; i < 4; i++) {
        uint64_t cur = (rem << 32) | x->l[i];
        x->l[i] = (uint32_t)(cur / 10);
        rem = cur % 10;
    }
    return (unsigned)rem;
}

static int is_zero(const u128 *x) { return !(x->l[0] | x->l[1] | x->l[2] | x->l[3]); }

static void negate(uint64_t *lo, uint64_t *hi) {
    *lo = ~*lo + 1;
    *hi = ~*hi + (*lo == 0);
}

int nc_numeric(const char *text, nc_value *out) {
    u128 m = {{0, 0, 0, 0}};
    int neg = 0, scale = 0, seen = 0, point = 0;
    uint64_t lo, hi;
    const char *p = text;
    if (!p) return -1;
    while (*p == ' ') p++;
    if (*p == '-' || *p == '+') neg = *p++ == '-';
    for (; *p; p++) {
        if (*p == '.' && !point) {
            point = 1;
        } else if (*p >= '0' && *p <= '9') {
            if (mul10_add(&m, (unsigned)(*p - '0'))) return -1;
            seen = 1;
            if (point) scale++;
        } else {
            break;
        }
    }
    while (*p == ' ') p++;
    if (!seen || *p || scale > 38 || (m.l[0] & 0x80000000u)) return -1;
    lo = (uint64_t)m.l[2] << 32 | m.l[3];
    hi = (uint64_t)m.l[0] << 32 | m.l[1];
    if (neg) negate(&lo, &hi);
    *out = nc_null();
    out->type = NC_NUMERIC;
    out->as.numeric.lo = lo;
    out->as.numeric.hi = (int64_t)hi;
    out->as.numeric.scale = (uint8_t)scale;
    return 0;
}

int32_t nc_days_from_ymd(int year, int month, int day) {
    int64_t y = month <= 2 ? year - 1 : year;
    int64_t era = (y >= 0 ? y : y - 399) / 400;
    int64_t yoe = y - era * 400;
    int64_t mp = (month + 9) % 12;
    int64_t doy = (153 * mp + 2) / 5 + day - 1;
    int64_t doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    return (int32_t)(era * 146097 + doe - 719468 - 10957);
}

void nc_ymd_from_days(int32_t days, int *year, int *month, int *day) {
    int64_t z = (int64_t)days + 10957 + 719468;
    int64_t era = (z >= 0 ? z : z - 146096) / 146097;
    int64_t doe = z - era * 146097;
    int64_t yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    int64_t doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    int64_t mp = (5 * doy + 2) / 153;
    int64_t d = doy - (153 * mp + 2) / 5 + 1;
    int64_t m = mp < 10 ? mp + 3 : mp - 9;
    *year = (int)(yoe + era * 400 + (m <= 2));
    *month = (int)m;
    *day = (int)d;
}

static size_t fmt_time(char *out, size_t size, uint64_t us) {
    unsigned long long h = us / 3600000000ULL, mi = us / 60000000 % 60, s = us / 1000000 % 60, f = us % 1000000;
    char frac[8];
    int n;
    if (f == 0) return (size_t)snprintf(out, size, "%02llu:%02llu:%02llu", h, mi, s);
    snprintf(frac, sizeof frac, "%06llu", f);
    for (n = 5; n > 0 && frac[n] == '0'; n--) frac[n] = 0;
    return (size_t)snprintf(out, size, "%02llu:%02llu:%02llu.%s", h, mi, s, frac);
}

/* The shortest digits (a point after the first) that read back to f, finite
 * and not 0, and the first one's power of ten. */
static int shortest(double f, int real, char digits[24]) {
    char tmp[40];
    int p, i, len = 0, most = real ? 9 : 17;
    for (p = 0; p < most; p++) {
        snprintf(tmp, sizeof tmp, "%.*e", p, f < 0 ? -f : f);
        if (real ? strtof(tmp, NULL) == (float)(f < 0 ? -f : f) : strtod(tmp, NULL) == (f < 0 ? -f : f)) break;
    }
    /* (Whatever the locale's decimal point is, it is not a digit.) */
    for (i = 0; tmp[i] != 'e'; i++)
        if (tmp[i] >= '0' && tmp[i] <= '9') digits[len++] = tmp[i];
    while (len > 1 && digits[len - 1] == '0') len--;
    digits[len] = 0;
    return atoi(tmp + i + 1);
}

/* Those digits written out. */
static size_t fmt_plain(char *out, size_t size, int neg, const char *digits, int exp) {
    static const char zeros[] = "0000000000000000000000000000000000000000000000"; /* (a real's 45 at most) */
    const char *sign = neg ? "-" : "";
    int len = (int)strlen(digits);
    if (exp < 0) return (size_t)snprintf(out, size, "%s0.%.*s%s", sign, -exp - 1, zeros, digits);
    if (len <= exp + 1) return (size_t)snprintf(out, size, "%s%s%.*s", sign, digits, exp + 1 - len, zeros);
    return (size_t)snprintf(out, size, "%s%.*s.%s", sign, exp + 1, digits, digits + exp + 1);
}

static size_t fmt_not_finite(char *out, size_t size, double f) {
    return (size_t)snprintf(out, size, "%s", f != f ? "NaN" : f < 0 ? "-Infinity" : "Infinity");
}

static size_t fmt_zero(char *out, size_t size, double f) {
    return (size_t)snprintf(out, size, "%s", 1 / f < 0 ? "-0" : "0");
}

/* A float as nucleus prints it: its shortest digits, written out if the
 * first one's power of ten is in -4 .. limit, else with an exponent (a
 * real: limit 6; a double: 15). */
static size_t fmt_float(char *out, size_t size, double f, int real) {
    char digits[24];
    int exp;
    if (f - f != 0) return fmt_not_finite(out, size, f);
    if (f == 0) return fmt_zero(out, size, f);
    exp = shortest(f, real, digits);
    if (exp >= -4 && exp < (real ? 6 : 15)) return fmt_plain(out, size, f < 0, digits, exp);
    return (size_t)snprintf(out, size, "%s%c%s%se%c%02d", f < 0 ? "-" : "", digits[0], digits[1] ? "." : "", digits + 1,
                            exp < 0 ? '-' : '+', exp < 0 ? -exp : exp);
}

/* A vector's component as nucleus prints it: the shorter of the two forms. */
static size_t fmt_component(char *out, size_t size, float f) {
    char digits[24], sci[40], plain[80];
    int exp;
    if (f - f != 0) return fmt_not_finite(out, size, f);
    if (f == 0) return fmt_zero(out, size, f);
    exp = shortest(f, 1, digits);
    snprintf(sci, sizeof sci, "%s%c%s%se%d", f < 0 ? "-" : "", digits[0], digits[1] ? "." : "", digits + 1, exp);
    fmt_plain(plain, sizeof plain, f < 0, digits, exp);
    return (size_t)snprintf(out, size, "%s", strlen(sci) < strlen(plain) ? sci : plain);
}

/* An interval as nucleus prints it: "1 year -2 mons +3 days 04:05:06", a
 * part after a negative one with its sign. */
static size_t fmt_interval(char *out, size_t size, int32_t months, int32_t days, int64_t micros) {
    static const char *const units[3] = {"year", "mon", "day"};
    int32_t parts[3];
    char tmp[128], time[40];
    int n = 0, i, negative = 0;
    uint64_t t = micros < 0 ? 0 - (uint64_t)micros : (uint64_t)micros;
    parts[0] = months / 12;
    parts[1] = months % 12;
    parts[2] = days;
    tmp[0] = 0;
    for (i = 0; i < 3; i++) {
        if (!parts[i]) continue;
        n += snprintf(tmp + n, sizeof tmp - (size_t)n, "%s%s%ld %s%s", n ? " " : "", negative && parts[i] > 0 ? "+" : "",
                      (long)parts[i], units[i], parts[i] == 1 ? "" : "s");
        negative = parts[i] < 0;
    }
    if (n && !micros) return (size_t)snprintf(out, size, "%s", tmp);
    fmt_time(time, sizeof time, t);
    return (size_t)snprintf(out, size, "%s%s%s%s", tmp, n ? " " : "", micros < 0 ? "-" : negative ? "+" : "", time);
}

/* Whether an array's element, its text s, is quoted: it would not read back
 * as it is — empty, NULL, or with a comma, brace, quote, backslash or a
 * space (Unicode's others in UTF-8 too: a reader trims them). */
static int element_quoted(const char *s) {
    const unsigned char *p = (const unsigned char *)s;
    if (!*p) return 1;
    if ((p[0] | 32) == 'n' && (p[1] | 32) == 'u' && (p[2] | 32) == 'l' && (p[3] | 32) == 'l' && !p[4]) return 1;
    for (; *p; p++) {
        if (*p == ' ' || (*p >= 9 && *p <= 13) || strchr(",{}\"\\", *p)) return 1;
        if (*p == 0xc2 && (p[1] == 0x85 || p[1] == 0xa0)) return 1;
        if (*p == 0xe1 && p[1] == 0x9a && p[2] == 0x80) return 1;
        if (*p == 0xe2 && p[1] == 0x80 && ((p[2] >= 0x80 && p[2] <= 0x8a) || p[2] == 0xa8 || p[2] == 0xa9 || p[2] == 0xaf))
            return 1;
        if (*p == 0xe2 && p[1] == 0x81 && p[2] == 0x9f) return 1;
        if (*p == 0xe3 && p[1] == 0x80 && p[2] == 0x80) return 1;
    }
    return 0;
}

static size_t put_char(char *buf, size_t size, size_t n, char c) {
    if (n + 1 < size) buf[n] = c, buf[n + 1] = 0;
    return n + 1;
}

/* An array's element at n of buf: the length after it; (size_t)-1 out of
 * memory. */
static size_t fmt_element(char *buf, size_t size, size_t n, const nc_value *e) {
    size_t len = nc_format(e, NULL, 0), i;
    char *text;
    int quoted;
    if (len == (size_t)-1 || !(text = malloc(len + 1))) return (size_t)-1;
    if (nc_format(e, text, len + 1) == (size_t)-1) {
        free(text);
        return (size_t)-1;
    }
    quoted = element_quoted(text);
    if (quoted) n = put_char(buf, size, n, '"');
    for (i = 0; text[i]; i++) {
        if (quoted && (text[i] == '"' || text[i] == '\\')) n = put_char(buf, size, n, '\\');
        n = put_char(buf, size, n, text[i]);
    }
    if (quoted) n = put_char(buf, size, n, '"');
    free(text);
    return n;
}

size_t nc_format(const nc_value *v, char *buf, size_t size) {
    char tmp[128];
    size_t n = 0, i;
    if (size) buf[0] = 0;
    switch (v->type) {
    case NC_NULL:
    case NC_CHAR: /* column types only: their values are NC_TEXT */
    case NC_ENUM: return 0;
    case NC_BOOL: return (size_t)snprintf(buf, size, "%s", v->as.boolean ? "t" : "f");
    case NC_INT: return (size_t)snprintf(buf, size, "%lld", (long long)v->as.integer);
    case NC_SMALLINT:
    case NC_INTEGER: return (size_t)snprintf(buf, size, "%lld", (long long)v->as.integer);
    case NC_FLOAT: return fmt_float(buf, size, v->as.real, 0);
    case NC_REAL: return fmt_float(buf, size, v->as.real4, 1);
    case NC_VECTOR:
        n = (size_t)snprintf(buf, size, "[");
        for (i = 0; i < v->as.vector.len; i++) {
            if (i) n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, ",");
            n += fmt_component(n < size ? buf + n : NULL, n < size ? size - n : 0, v->as.vector.ptr[i]);
        }
        return n + (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, "]");
    case NC_SPARSEVEC:
        n = (size_t)snprintf(buf, size, "{");
        for (i = 0; i < v->as.sparse.nnz; i++) {
            if (i) n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, ",");
            n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, "%llu:",
                                  (unsigned long long)v->as.sparse.indices[i] + 1);
            n += fmt_component(n < size ? buf + n : NULL, n < size ? size - n : 0, v->as.sparse.values[i]);
        }
        return n + (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, "}/%lu",
                                    (unsigned long)v->as.sparse.dims);
    case NC_BYTEA:
        n = (size_t)snprintf(buf, size, "\\x");
        for (i = 0; i < v->as.bytes.len; i++)
            n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, "%02x", v->as.bytes.ptr[i]);
        return n;
    case NC_TIME: return fmt_time(buf, size, (uint64_t)v->as.time);
    case NC_INET:
    case NC_CIDR: {
        const uint8_t *a = v->as.net.addr;
        int full = v->as.net.family == 4 ? 32 : 128;
        if (v->as.net.family == 4) {
            n = (size_t)snprintf(tmp, sizeof tmp, "%u.%u.%u.%u", a[0], a[1], a[2], a[3]);
        } else {
            /* The longest run of two or more zero groups as "::"; a mapped
             * or compatible IPv4 address dotted (as nucleus prints it). */
            unsigned w[8];
            int best = -1, len = 0, k;
            for (k = 0; k < 8; k++) w[k] = (unsigned)(a[2 * k] << 8 | a[2 * k + 1]);
            for (k = 0; k < 8;) {
                int start = k;
                if (w[k]) {
                    k++;
                    continue;
                }
                while (k < 8 && !w[k]) k++;
                if (k - start > len) best = start, len = k - start;
            }
            if (len < 2) best = -1;
            if (best == 0 && (len == 6 || (len == 5 && w[5] == 0xffff))) {
                n = (size_t)snprintf(tmp, sizeof tmp, "%s%u.%u.%u.%u", len == 5 ? "::ffff:" : "::", a[12], a[13], a[14], a[15]);
            } else {
                n = 0;
                tmp[0] = 0;
                for (k = 0; k < 8;) {
                    if (k == best) {
                        n += (size_t)snprintf(tmp + n, sizeof tmp - n, "::");
                        k += len;
                        continue;
                    }
                    if (n && tmp[n - 1] != ':') tmp[n++] = ':', tmp[n] = 0;
                    n += (size_t)snprintf(tmp + n, sizeof tmp - n, "%x", w[k]);
                    k++;
                }
            }
        }
        if (v->type == NC_INET && v->as.net.bits == full) return (size_t)snprintf(buf, size, "%s", tmp);
        return (size_t)snprintf(buf, size, "%s/%u", tmp, v->as.net.bits);
    }
    case NC_TEXT:
    case NC_JSON: return (size_t)snprintf(buf, size, "%s", v->as.text.ptr);
    case NC_NUMERIC: {
        uint64_t lo = v->as.numeric.lo, hi = (uint64_t)v->as.numeric.hi;
        int neg = v->as.numeric.hi < 0, len = 0, scale = v->as.numeric.scale, k;
        u128 m;
        char digits[48];
        if (neg) negate(&lo, &hi);
        m.l[0] = (uint32_t)(hi >> 32);
        m.l[1] = (uint32_t)hi;
        m.l[2] = (uint32_t)(lo >> 32);
        m.l[3] = (uint32_t)lo;
        do digits[len++] = (char)('0' + divmod10(&m)); while (!is_zero(&m));
        while (len <= scale) digits[len++] = '0';
        if (neg) tmp[n++] = '-';
        for (k = len - 1; k >= 0; k--) {
            tmp[n++] = digits[k];
            if (k == scale && scale > 0) tmp[n++] = '.';
        }
        tmp[n] = 0;
        return (size_t)snprintf(buf, size, "%s", tmp);
    }
    case NC_DATE: {
        int y, m, d;
        nc_ymd_from_days(v->as.date, &y, &m, &d);
        return (size_t)snprintf(buf, size, "%04d-%02d-%02d%s", y > 0 ? y : 1 - y, m, d, y > 0 ? "" : " BC");
    }
    case NC_TIMESTAMP:
    case NC_TIMESTAMPTZ: {
        const int64_t day = 86400000000LL;
        int64_t t = v->as.timestamp, days = t / day, rem = t % day;
        int y, m, d;
        if (rem < 0) {
            rem += day;
            days--;
        }
        nc_ymd_from_days((int32_t)days, &y, &m, &d);
        fmt_time(tmp, sizeof tmp, (uint64_t)rem);
        return (size_t)snprintf(buf, size, "%04d-%02d-%02d %s%s%s", y > 0 ? y : 1 - y, m, d, tmp,
                                v->type == NC_TIMESTAMPTZ ? "+00" : "", y > 0 ? "" : " BC");
    }
    case NC_INTERVAL:
        return fmt_interval(buf, size, v->as.interval.months, v->as.interval.days, v->as.interval.micros);
    case NC_UUID: {
        const uint8_t *b = v->as.uuid.bytes;
        return (size_t)snprintf(buf, size,
                                "%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x",
                                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10],
                                b[11], b[12], b[13], b[14], b[15]);
    }
    case NC_EXT:
        n = (size_t)snprintf(buf, size, "\\x");
        for (i = 0; i < v->as.ext.len; i++)
            n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, "%02x", v->as.ext.data[i]);
        return n;
    case NC_ARRAY:
        n = (size_t)snprintf(buf, size, "{");
        for (i = 0; i < v->as.array.len; i++) {
            const nc_value *e = &v->as.array.items[i];
            if (i) n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, ",");
            if (e->type == NC_NULL)
                n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, "NULL");
            else if ((n = fmt_element(buf, size, n, e)) == (size_t)-1)
                return n;
        }
        n += (size_t)snprintf(n < size ? buf + n : NULL, n < size ? size - n : 0, "}");
        return n;
    }
    return 0;
}

/* ----------------------------------------------------- a subject's key */

static int subject_key(nc_conn *c, int action, const char *subject, const uint8_t secret[32], nc_error *err) {
    buf m = {0};
    int failed = 0;
    if (c->version < 8) {
        set_error(err, "0A000", "the server speaks version %d of the protocol; subject keys need 8", c->version);
        return -1;
    }
    if (c->active) cursor_stop(c->active);
    put_le(&m, (uint64_t)action, 1);
    put_str(&m, subject);
    put_le(&m, 32, 4);
    put(&m, secret, 32);
    if (m.failed || send_frame(c, 'k', &m) != 0) {
        free(m.b);
        set_error(err, "08006", "connection lost");
        return -1;
    }
    free(m.b);
    for (;;) {
        char kind;
        unsigned char *body;
        size_t len;
        if (read_frame(c, &kind, &body, &len) != 0) {
            set_error(err, "08006", "connection lost");
            return -1;
        }
        if (kind == 'E') {
            server_error(err, body, len);
            failed = 1;
        } else if (kind == 'R') {
            on_ready(c, body, len);
            free(body);
            return failed ? -1 : 0;
        }
        free(body);
    }
}

int nc_present_subject_key(nc_conn *c, const char *subject, const uint8_t secret[32], nc_error *err) {
    return subject_key(c, 0, subject, secret, err);
}

int nc_hold_subject_key(nc_conn *c, const char *subject, const uint8_t secret[32], nc_error *err) {
    return subject_key(c, 1, subject, secret, err);
}

nc_result *nc_document(nc_conn *c, const nc_document_request *req, nc_error *err) {
    buf m = {0};
    int lost;
    if (c->version < 9) {
        set_error(err, "0A000", "the server speaks version %d of the protocol; document requests need 9", c->version);
        return NULL;
    }
    if (c->active) cursor_stop(c->active);
    put_u8(&m, (unsigned)req->op);
    put_u8(&m, req->flags & 3u);
    put_str(&m, req->collection);
    put_str(&m, req->filter);
    put_str(&m, req->body);
    put_str(&m, req->sort);
    put_le(&m, req->skip, 8);
    put_le(&m, req->limit, 8);
    if (m.failed || send_frame(c, 'O', &m) != 0) {
        free(m.b);
        set_error(err, "08006", "connection lost");
        return NULL;
    }
    free(m.b);
    return read_replies(c, err, &lost);
}

/* ---------------------------------------------------------------- streams */

int64_t nc_wait_stream(nc_conn *c, const char *stream, int64_t after, uint32_t timeout_ms, nc_error *err) {
    buf m = {0};
    int lost;
    nc_result *r;
    const nc_value *v;
    int64_t n;
    if (c->version < 10) {
        set_error(err, "0A000", "the server speaks version %d of the protocol; waiting on a stream needs 10",
                  c->version);
        return -1;
    }
    if (c->active) cursor_stop(c->active);
    put_str(&m, stream);
    put_le(&m, (uint64_t)after, 8);
    put_le(&m, timeout_ms, 4);
    if (m.failed || send_frame(c, 'w', &m) != 0) {
        free(m.b);
        set_error(err, "08006", "connection lost");
        return -1;
    }
    free(m.b);
    r = read_replies(c, err, &lost);
    if (!r) return -1;
    v = nc_rows(r) > 0 ? nc_value_at(r, 0, 0) : NULL;
    n = v && v->type == NC_INT ? v->as.integer : -1;
    nc_result_free(r);
    if (n < 0) set_error(err, "08P01", "a stream wait answered no seq");
    return n;
}

/* An identifier quoted for SQL, appended to b. */
static void put_ident(buf *b, const char *s) {
    put(b, "\"", 1);
    for (; *s; s++) {
        if (*s == '"') put(b, "\"", 1);
        put(b, s, 1);
    }
    put(b, "\"", 1);
}

/* Runs sql alone (no rows wanted): 0, or -1 with err. */
static int run_plain(nc_conn *c, const char *sql, const nc_value *params, size_t n, nc_error *err) {
    nc_result *r = nc_query(c, sql, params, n, err);
    if (!r) return -1;
    nc_result_free(r);
    return 0;
}

nc_result *nc_subscribe(nc_conn *c, const char *name, const char *sql, const nc_value *params, size_t nparams,
                        nc_error *err) {
    buf q = {0};
    nc_result *r;
    put(&q, "SUBSCRIBE ", 10);
    put_ident(&q, name);
    put(&q, " AS ", 4);
    put(&q, sql, strlen(sql));
    put(&q, "", 1);
    if (q.failed) {
        free(q.b);
        set_error(err, "", "out of memory");
        return NULL;
    }
    r = nc_query(c, (const char *)q.b, params, nparams, err);
    free(q.b);
    return r;
}

nc_result *nc_changes(nc_conn *c, const char *name, uint32_t timeout_ms, nc_error *err) {
    buf q = {0};
    nc_result *r;
    nc_value wait = nc_int((int64_t)timeout_ms);
    put(&q, "CHANGES ", 8);
    put_ident(&q, name);
    put(&q, " WAIT $1", 9);
    if (q.failed) {
        free(q.b);
        set_error(err, "", "out of memory");
        return NULL;
    }
    r = nc_query(c, (const char *)q.b, &wait, 1, err);
    free(q.b);
    return r;
}

int nc_unsubscribe(nc_conn *c, const char *name, nc_error *err) {
    buf q = {0};
    int r;
    put(&q, "UNSUBSCRIBE ", 12);
    put_ident(&q, name);
    put(&q, "", 1);
    if (q.failed) {
        free(q.b);
        set_error(err, "", "out of memory");
        return -1;
    }
    r = run_plain(c, (const char *)q.b, NULL, 0, err);
    free(q.b);
    return r;
}

int64_t nc_stream_process(nc_conn *c, const char *stream, const char *group, uint32_t limit,
                          uint32_t timeout_ms, nc_stream_work work, void *arg, nc_error *err) {
    buf consume = {0};
    int waited = 0;
    int64_t out = -1;
    nc_value params[2];
    put(&consume, "CONSUME FROM ", 13);
    put_ident(&consume, stream);
    put(&consume, " GROUP ", 7);
    put_ident(&consume, group);
    put(&consume, " LIMIT $1", 10); /* with its NUL */
    if (consume.failed) {
        free(consume.b);
        set_error(err, "", "out of memory");
        return -1;
    }
    for (;;) {
        nc_result *entries;
        size_t n;
        if (run_plain(c, "BEGIN", NULL, 0, err) != 0) break;
        params[0] = nc_int(limit);
        entries = nc_query(c, (const char *)consume.b, params, 1, err);
        if (!entries) {
            if (nc_status(c) != 0) run_plain(c, "ROLLBACK", NULL, 0, NULL);
            if (strcmp(err->code, "40001") == 0) continue;
            break;
        }
        n = nc_rows(entries);
        if (n == 0) {
            nc_result *at;
            int64_t pos = 0;
            nc_result_free(entries);
            params[0] = nc_text(stream);
            params[1] = nc_text(group);
            at = nc_query(c, "SELECT stream_position($1, $2)", params, 2, err);
            if (at && nc_rows(at) > 0 && nc_value_at(at, 0, 0)->type == NC_INT)
                pos = nc_value_at(at, 0, 0)->as.integer;
            if (at) nc_result_free(at);
            if (run_plain(c, "ROLLBACK", NULL, 0, err) != 0) break;
            if (waited || timeout_ms == 0) {
                out = 0;
                break;
            }
            if (nc_wait_stream(c, stream, pos, timeout_ms, err) < 0) break;
            waited = 1;
            continue;
        }
        if (work(c, entries, arg) != 0) {
            nc_result_free(entries);
            if (nc_status(c) != 0) run_plain(c, "ROLLBACK", NULL, 0, NULL);
            set_error(err, "38000", "the work on the stream's entries failed: rolled back");
            break;
        }
        nc_result_free(entries);
        if (run_plain(c, "COMMIT", NULL, 0, err) == 0) {
            out = (int64_t)n;
            break;
        }
        if (nc_status(c) != 0) run_plain(c, "ROLLBACK", NULL, 0, NULL);
        if (strcmp(err->code, "40001") != 0) break;
    }
    free(consume.b);
    return out;
}

static int lease_lost(const nc_error *e) {
    return strcmp(e->code, "40001") == 0 || strcmp(e->code, "55000") == 0;
}

int64_t nc_queue_process(nc_conn *c, const char *queue, uint32_t limit, uint32_t lease_ms,
                         nc_task_work work, void *arg, nc_error *err) {
    buf take = {0}, finish = {0}, fail = {0};
    char tail[80];
    nc_result *tasks = NULL;
    int64_t out = -1, finished = 0;
    size_t i, n;
    if (lease_ms)
        snprintf(tail, sizeof tail, " LIMIT %u LEASE interval '%u milliseconds'", limit ? limit : 1, lease_ms);
    else
        snprintf(tail, sizeof tail, " LIMIT %u", limit ? limit : 1);
    put(&take, "TAKE FROM ", 10);
    put_ident(&take, queue);
    put(&take, tail, strlen(tail) + 1);
    put(&finish, "FINISH TASK $1 OF ", 18);
    put_ident(&finish, queue);
    put(&finish, " ATTEMPT $2", 12);
    put(&fail, "FAIL TASK $1 OF ", 16);
    put_ident(&fail, queue);
    put(&fail, " ATTEMPT $2 ERROR $3", 21);
    if (take.failed || finish.failed || fail.failed) {
        set_error(err, "", "out of memory");
        goto done;
    }
    tasks = nc_query(c, (const char *)take.b, NULL, 0, err);
    if (!tasks) goto done;
    n = nc_rows(tasks);
    for (i = 0; i < n; i++) {
        nc_value p[3];
        nc_error e2;
        int worked = 0, tries, ok = 0;
        e2.code[0] = 0;
        p[0] = *nc_value_at(tasks, i, 0);
        p[1] = *nc_value_at(tasks, i, 1);
        /* A conflict (40001) runs the work again; a lease gone (55000) leaves it. */
        for (tries = 0; tries < 10 && !ok; tries++) {
            if (run_plain(c, "BEGIN", NULL, 0, err) != 0) goto done;
            worked = work(c, tasks, i, arg);
            if (worked == 0 && run_plain(c, (const char *)finish.b, p, 2, &e2) == 0 &&
                run_plain(c, "COMMIT", NULL, 0, &e2) == 0) {
                ok = 1;
                break;
            }
            if (nc_status(c) != 0) run_plain(c, "ROLLBACK", NULL, 0, NULL);
            if (worked != 0 || strcmp(e2.code, "40001") != 0) break;
        }
        if (ok) {
            finished++;
            continue;
        }
        if (worked == 0 && lease_lost(&e2)) continue;
        p[2] = nc_text(worked != 0 ? "the work on the task failed" : e2.message);
        if (run_plain(c, (const char *)fail.b, p, 3, &e2) != 0 && !lease_lost(&e2)) {
            *err = e2;
            goto done;
        }
    }
    out = finished;
done:
    if (tasks) nc_result_free(tasks);
    free(take.b);
    free(finish.b);
    free(fail.b);
    return out;
}

/* ------------------------------------------------ encrypted columns (K5) */

/* ChaCha20 and Poly1305 as RFC 8439 writes them, HChaCha20 as
 * draft-irtf-cfrg-xchacha does; Poly1305 in 26-bit limbs (poly1305-donna's
 * 32-bit form).  No table lookups or branches on secret data. */

static uint32_t le32_at(const uint8_t *b) {
    return (uint32_t)b[0] | (uint32_t)b[1] << 8 | (uint32_t)b[2] << 16 | (uint32_t)b[3] << 24;
}

static void put32_at(uint8_t *b, uint32_t v) {
    b[0] = (uint8_t)v;
    b[1] = (uint8_t)(v >> 8);
    b[2] = (uint8_t)(v >> 16);
    b[3] = (uint8_t)(v >> 24);
}

#define ROTL32(v, n) (((v) << (n)) | ((v) >> (32 - (n))))
#define QUARTER(a, b, c, d)                                                                                \
    s[a] += s[b], s[d] = ROTL32(s[d] ^ s[a], 16), s[c] += s[d], s[b] = ROTL32(s[b] ^ s[c], 12),            \
    s[a] += s[b], s[d] = ROTL32(s[d] ^ s[a], 8), s[c] += s[d], s[b] = ROTL32(s[b] ^ s[c], 7)

static void chacha_rounds(uint32_t s[16]) {
    int i;
    for (i = 0; i < 10; i++) {
        QUARTER(0, 4, 8, 12);
        QUARTER(1, 5, 9, 13);
        QUARTER(2, 6, 10, 14);
        QUARTER(3, 7, 11, 15);
        QUARTER(0, 5, 10, 15);
        QUARTER(1, 6, 11, 12);
        QUARTER(2, 7, 8, 13);
        QUARTER(3, 4, 9, 14);
    }
}

static void chacha_state(uint32_t s[16], const uint8_t key[32], const uint8_t words[16]) {
    int i;
    s[0] = 0x61707865;
    s[1] = 0x3320646e;
    s[2] = 0x79622d32;
    s[3] = 0x6b206574;
    for (i = 0; i < 8; i++) s[4 + i] = le32_at(key + 4 * i);
    for (i = 0; i < 4; i++) s[12 + i] = le32_at(words + 4 * i);
}

static void hchacha20(const uint8_t key[32], const uint8_t nonce16[16], uint8_t out[32]) {
    uint32_t s[16];
    int i;
    chacha_state(s, key, nonce16);
    chacha_rounds(s);
    for (i = 0; i < 4; i++) {
        put32_at(out + 4 * i, s[i]);
        put32_at(out + 16 + 4 * i, s[12 + i]);
    }
}

static void chacha20_xor(const uint8_t key[32], uint32_t counter, const uint8_t nonce12[12], uint8_t *data,
                         size_t len) {
    uint8_t words[16] = {0}, block[64];
    uint32_t init[16], s[16];
    size_t at, i;
    memcpy(words + 4, nonce12, 12);
    chacha_state(init, key, words);
    for (at = 0; at < len; at += 64) {
        init[12] = counter++;
        memcpy(s, init, sizeof s);
        chacha_rounds(s);
        for (i = 0; i < 16; i++) put32_at(block + 4 * i, s[i] + init[i]);
        for (i = 0; i < 64 && at + i < len; i++) data[at + i] ^= block[i];
    }
}

typedef struct poly1305 {
    uint32_t r[5], h[5], pad[4];
} poly1305;

static void poly1305_init(poly1305 *p, const uint8_t key[32]) {
    int i;
    p->r[0] = le32_at(key) & 0x3ffffff;
    p->r[1] = (le32_at(key + 3) >> 2) & 0x3ffff03;
    p->r[2] = (le32_at(key + 6) >> 4) & 0x3ffc0ff;
    p->r[3] = (le32_at(key + 9) >> 6) & 0x3f03fff;
    p->r[4] = (le32_at(key + 12) >> 8) & 0x00fffff;
    for (i = 0; i < 5; i++) p->h[i] = 0;
    for (i = 0; i < 4; i++) p->pad[i] = le32_at(key + 16 + 4 * i);
}

/* One 16-byte block; hibit 1 << 24 (the 2^128 every full block adds). */
static void poly1305_block(poly1305 *p, const uint8_t m[16], uint32_t hibit) {
    uint32_t r0 = p->r[0], r1 = p->r[1], r2 = p->r[2], r3 = p->r[3], r4 = p->r[4];
    uint32_t s1 = r1 * 5, s2 = r2 * 5, s3 = r3 * 5, s4 = r4 * 5;
    uint32_t h0 = p->h[0], h1 = p->h[1], h2 = p->h[2], h3 = p->h[3], h4 = p->h[4];
    uint64_t d0, d1, d2, d3, d4;
    uint32_t c;
    h0 += le32_at(m) & 0x3ffffff;
    h1 += (le32_at(m + 3) >> 2) & 0x3ffffff;
    h2 += (le32_at(m + 6) >> 4) & 0x3ffffff;
    h3 += (le32_at(m + 9) >> 6) & 0x3ffffff;
    h4 += (le32_at(m + 12) >> 8) | hibit;
    d0 = (uint64_t)h0 * r0 + (uint64_t)h1 * s4 + (uint64_t)h2 * s3 + (uint64_t)h3 * s2 + (uint64_t)h4 * s1;
    d1 = (uint64_t)h0 * r1 + (uint64_t)h1 * r0 + (uint64_t)h2 * s4 + (uint64_t)h3 * s3 + (uint64_t)h4 * s2;
    d2 = (uint64_t)h0 * r2 + (uint64_t)h1 * r1 + (uint64_t)h2 * r0 + (uint64_t)h3 * s4 + (uint64_t)h4 * s3;
    d3 = (uint64_t)h0 * r3 + (uint64_t)h1 * r2 + (uint64_t)h2 * r1 + (uint64_t)h3 * r0 + (uint64_t)h4 * s4;
    d4 = (uint64_t)h0 * r4 + (uint64_t)h1 * r3 + (uint64_t)h2 * r2 + (uint64_t)h3 * r1 + (uint64_t)h4 * r0;
    c = (uint32_t)(d0 >> 26);
    h0 = (uint32_t)d0 & 0x3ffffff;
    d1 += c;
    c = (uint32_t)(d1 >> 26);
    h1 = (uint32_t)d1 & 0x3ffffff;
    d2 += c;
    c = (uint32_t)(d2 >> 26);
    h2 = (uint32_t)d2 & 0x3ffffff;
    d3 += c;
    c = (uint32_t)(d3 >> 26);
    h3 = (uint32_t)d3 & 0x3ffffff;
    d4 += c;
    c = (uint32_t)(d4 >> 26);
    h4 = (uint32_t)d4 & 0x3ffffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x3ffffff;
    h1 += c;
    p->h[0] = h0, p->h[1] = h1, p->h[2] = h2, p->h[3] = h3, p->h[4] = h4;
}

/* AEAD's input: len bytes and zeros to a 16-byte boundary, as full blocks. */
static void poly1305_padded(poly1305 *p, const uint8_t *m, size_t len) {
    while (len >= 16) {
        poly1305_block(p, m, 1u << 24);
        m += 16;
        len -= 16;
    }
    if (len) {
        uint8_t last[16] = {0};
        memcpy(last, m, len);
        poly1305_block(p, last, 1u << 24);
    }
}

static void poly1305_finish(poly1305 *p, uint8_t out[16]) {
    uint32_t h0 = p->h[0], h1 = p->h[1], h2 = p->h[2], h3 = p->h[3], h4 = p->h[4];
    uint32_t g0, g1, g2, g3, g4, c, mask;
    uint64_t f;
    c = h1 >> 26, h1 &= 0x3ffffff, h2 += c;
    c = h2 >> 26, h2 &= 0x3ffffff, h3 += c;
    c = h3 >> 26, h3 &= 0x3ffffff, h4 += c;
    c = h4 >> 26, h4 &= 0x3ffffff, h0 += c * 5;
    c = h0 >> 26, h0 &= 0x3ffffff, h1 += c;
    /* h + -p: kept when it does not go below zero. */
    g0 = h0 + 5, c = g0 >> 26, g0 &= 0x3ffffff;
    g1 = h1 + c, c = g1 >> 26, g1 &= 0x3ffffff;
    g2 = h2 + c, c = g2 >> 26, g2 &= 0x3ffffff;
    g3 = h3 + c, c = g3 >> 26, g3 &= 0x3ffffff;
    g4 = h4 + c - (1u << 26);
    mask = (g4 >> 31) - 1; /* all ones: g; zero: h */
    h0 = (h0 & ~mask) | (g0 & mask);
    h1 = (h1 & ~mask) | (g1 & mask);
    h2 = (h2 & ~mask) | (g2 & mask);
    h3 = (h3 & ~mask) | (g3 & mask);
    h4 = (h4 & ~mask) | (g4 & mask);
    h0 = h0 | (h1 << 26);
    h1 = (h1 >> 6) | (h2 << 20);
    h2 = (h2 >> 12) | (h3 << 14);
    h3 = (h3 >> 18) | (h4 << 8);
    f = (uint64_t)h0 + p->pad[0];
    put32_at(out, (uint32_t)f);
    f = (uint64_t)h1 + p->pad[1] + (f >> 32);
    put32_at(out + 4, (uint32_t)f);
    f = (uint64_t)h2 + p->pad[2] + (f >> 32);
    put32_at(out + 8, (uint32_t)f);
    f = (uint64_t)h3 + p->pad[3] + (f >> 32);
    put32_at(out + 12, (uint32_t)f);
}

static void aead_tag(const uint8_t key[32], const uint8_t nonce12[12], const uint8_t *aad, size_t alen,
                     const uint8_t *ct, size_t clen, uint8_t tag[16]) {
    uint8_t otk[64] = {0}, lens[16];
    poly1305 p;
    chacha20_xor(key, 0, nonce12, otk, 64);
    poly1305_init(&p, otk);
    poly1305_padded(&p, aad, alen);
    poly1305_padded(&p, ct, clen);
    put32_at(lens, (uint32_t)alen);
    put32_at(lens + 4, (uint32_t)((uint64_t)alen >> 32));
    put32_at(lens + 8, (uint32_t)clen);
    put32_at(lens + 12, (uint32_t)((uint64_t)clen >> 32));
    poly1305_padded(&p, lens, 16);
    poly1305_finish(&p, tag);
}

static void xkey(const uint8_t key[32], const uint8_t nonce24[24], uint8_t sub[32], uint8_t nonce12[12]) {
    hchacha20(key, nonce24, sub);
    memset(nonce12, 0, 4);
    memcpy(nonce12 + 4, nonce24 + 16, 8);
}

static void column_hmac(const uint8_t key[32], nc_plain_type type, const void *data, size_t len, uint8_t out[32]) {
    unsigned char inner[32], pad[64];
    uint8_t t = (uint8_t)type, le[8];
    sha256_ctx c;
    int i;
    const void *bytes = data;
    if (type == NC_PLAIN_INT) {
        int64_t v;
        memcpy(&v, data, 8);
        for (i = 0; i < 8; i++) le[i] = (uint8_t)((uint64_t)v >> (8 * i));
        bytes = le;
        len = 8;
    }
    memset(pad, 0x36, 64);
    for (i = 0; i < 32; i++) pad[i] ^= key[i];
    sha256_init(&c);
    sha256_update(&c, pad, 64);
    sha256_update(&c, &t, 1);
    sha256_update(&c, bytes, len);
    sha256_final(&c, inner);
    memset(pad, 0x5c, 64);
    for (i = 0; i < 32; i++) pad[i] ^= key[i];
    sha256_init(&c);
    sha256_update(&c, pad, 64);
    sha256_update(&c, inner, 32);
    sha256_final(&c, out);
}

void nc_column_key_init(nc_column_key *k, const uint8_t master[32], const char *name) {
    static const char enc[] = "nucleus column 1 encrypt", idx[] = "nucleus column 1 index";
    size_t n = strlen(name);
    unsigned char *msg = malloc(sizeof enc + n);
    if (!msg) {
        memset(k, 0, sizeof *k);
        return;
    }
    memcpy(msg, enc, sizeof enc); /* the NUL included */
    memcpy(msg + sizeof enc, name, n);
    hmac_sha256(master, 32, msg, sizeof enc + n, k->encrypt);
    memcpy(msg, idx, sizeof idx);
    memcpy(msg + sizeof idx, name, n);
    hmac_sha256(master, 32, msg, sizeof idx + n, k->index);
    free(msg);
}

int nc_encrypt(const nc_column_key *k, nc_plain_type type, const void *data, size_t len, const uint8_t *nonce,
               uint8_t *out) {
    uint8_t sub[32], n12[12], *value = out + 25;
    int i;
    out[0] = 1;
    if (nonce) memcpy(out + 1, nonce, 24);
    else if (random_bytes(out + 1, 24) != 0) return -1;
    value[0] = (uint8_t)type;
    if (type == NC_PLAIN_INT) {
        int64_t v;
        memcpy(&v, data, 8);
        for (i = 0; i < 8; i++) value[1 + i] = (uint8_t)((uint64_t)v >> (8 * i));
        len = 8;
    } else if (len) {
        memcpy(value + 1, data, len);
    }
    xkey(k->encrypt, out + 1, sub, n12);
    chacha20_xor(sub, 1, n12, value, len + 1);
    aead_tag(sub, n12, out, 1, value, len + 1, value + len + 1);
    return 0;
}

int nc_decrypt(const nc_column_key *k, const uint8_t *sealed, size_t len, nc_plain_type *type, uint8_t *out,
               size_t *out_len) {
    uint8_t sub[32], n12[12], tag[16], diff = 0;
    size_t clen, i;
    uint8_t *plain;
    if (len < NC_COLUMN_OVERHEAD || sealed[0] != 1) return -1;
    clen = len - 41; /* the type byte and the value */
    xkey(k->encrypt, sealed + 1, sub, n12);
    aead_tag(sub, n12, sealed, 1, sealed + 25, clen, tag);
    for (i = 0; i < 16; i++) diff |= tag[i] ^ sealed[25 + clen + i];
    if (diff) return -1;
    plain = malloc(clen);
    if (!plain) return -1;
    memcpy(plain, sealed + 25, clen);
    chacha20_xor(sub, 1, n12, plain, clen);
    if (plain[0] > NC_PLAIN_INT || (plain[0] == NC_PLAIN_INT && clen != 9)) {
        free(plain);
        return -1;
    }
    *type = (nc_plain_type)plain[0];
    if (*type == NC_PLAIN_INT) {
        uint64_t v = 0;
        int64_t sv;
        for (i = 0; i < 8; i++) v |= (uint64_t)plain[1 + i] << (8 * i);
        sv = (int64_t)v;
        memcpy(out, &sv, 8);
        *out_len = 8;
    } else {
        memcpy(out, plain + 1, clen - 1);
        out[clen - 1] = 0;
        *out_len = clen - 1;
    }
    free(plain);
    return 0;
}

void nc_blind_index(const nc_column_key *k, nc_plain_type type, const void *data, size_t len,
                    uint8_t out[NC_BLIND_INDEX_LEN]) {
    uint8_t full[32];
    column_hmac(k->index, type, data, len, full);
    memcpy(out, full, NC_BLIND_INDEX_LEN);
}
