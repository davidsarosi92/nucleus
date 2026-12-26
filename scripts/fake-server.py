#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""An impostor for the driver tests (scripts/driver-tests.sh): it speaks
just enough of nucleus's protocol (DOCS.md §10) to ask for a password by
SCRAM-SHA-256, takes the client's proof and welcomes it — without its own
proof that it knows the password, which it cannot make.  A driver refuses
it (RFC 5802 §5).  Prints the port it listens on (127.0.0.1), then serves
until killed."""

import base64
import socket
import struct
import sys
import threading


def text(s):
    b = s.encode()
    return struct.pack("<I", len(b)) + b


def send(conn, kind, body):
    conn.sendall(kind + struct.pack("<I", len(body)) + body)


def read(conn):
    def exactly(n):
        out = b""
        while len(out) < n:
            got = conn.recv(n - len(out))
            if not got:
                raise EOFError
            out += got
        return out

    kind, n = struct.unpack("<cI", exactly(5))
    return kind, exactly(n)


def serve(conn):
    with conn:
        try:
            conn.settimeout(30)
            read(conn)  # Hello
            send(conn, b"A", text("SCRAM-SHA-256"))
            _, first = read(conn)
            nonce = first[4:].decode().split("r=", 1)[1]
            salt = base64.b64encode(b"0123456789abcdef").decode()
            send(conn, b"A", text(f"r={nonce}impostor,s={salt},i=4096"))
            read(conn)  # the client's proof
            # Here a server that knows the password sends "v=…".
            send(conn, b"W", struct.pack("<H", 17) + text("impostor") + struct.pack("<IB", 1, 0) + bytes(16))
            send(conn, b"R", b"I" + struct.pack("<Q", 0))
            while True:
                read(conn)
        except (EOFError, OSError, IndexError):
            pass


def main():
    listener = socket.create_server(("127.0.0.1", 0))
    print(listener.getsockname()[1], flush=True)
    while True:
        conn, _ = listener.accept()
        threading.Thread(target=serve, args=(conn,), daemon=True).start()


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(0)
