/* SPDX-FileCopyrightText: 2026 Dávid Sárosi */
/* SPDX-License-Identifier: MIT */

/* nc_connect_io over the embedded edition's session (nucleus_embedded.h). */
#include <stdio.h>

#include "nucleus_swift_embedded.h"
#include "NucleusEmbeddedC/nucleus_embedded.h"

static int io_send(void *context, const void *p, size_t n) {
    return nce_send((nce_connection *)context, (const uint8_t *)p, n);
}

static long io_recv(void *context, void *p, size_t n) {
    return (long)nce_recv((nce_connection *)context, (uint8_t *)p, n, -1);
}

static void io_close(void *context) { nce_disconnect((nce_connection *)context); }

/* A new session on db as a transport: 0, or -1 with err filled. */
static int session(struct NcDatabase *db, nc_io *io, nc_error *err) {
    char *error = NULL;
    nce_connection *c = nce_connect(db, &error);
    if (!c) {
        if (err) {
            err->code[0] = 0;
            err->hint[0] = 0;
            snprintf(err->message, sizeof err->message, "%s", error ? error : "cannot start a session");
        }
        nce_free_error(error);
        return -1;
    }
    io->context = c;
    io->send = io_send;
    io->recv = io_recv;
    io->close = io_close;
    return 0;
}

nc_conn *nc_connect_embedded(struct NcDatabase *db, const nc_config *cfg, nc_error *err) {
    nc_io io;
    return session(db, &io, err) == 0 ? nc_connect_io(cfg, &io, err) : NULL;
}

int nc_cancel_embedded(struct NcDatabase *db, const nc_cancel_token *t, nc_error *err) {
    nc_io io;
    return session(db, &io, err) == 0 ? nc_cancel_io(t, &io, err) : -1;
}
