# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Sync (PLAN.md section M16.7): two devices — a phone and a laptop, each
a database in this process — hold a server's to-do list, write it
offline, and reach the same rows when they sync.

    python3 examples/sync/sync.py                      # the local server
    python3 examples/sync/sync.py file:server.db       # a server in this process too
    python3 examples/sync/sync.py nucleus://nucleus:nucleus@127.0.0.1:20035/nucleus

1. Each device keeps a shape — the rows of one query — and reads and
   writes it locally, connected or not.
2. Both change one row offline: the last writer by its clock wins
   (``sync_conflict = 'last_writer_wins'``), whatever order they come
   back in.
3. A write the server refuses (its CHECK) is undone on the device and
   kept in ``nc_sync_refused`` for the application.
"""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "drivers", "python"))
import nucleus  # noqa: E402

port = int(os.environ.get("NUCLEUS_PORT", nucleus.DEFAULT_PORT))
url = sys.argv[1] if len(sys.argv) > 1 else f"nucleus://nucleus:nucleus@127.0.0.1:{port}/nucleus"


def todos(c):
    # The server holds every list; a device, its shape's.
    return c.query("SELECT id, title, done FROM sync_todos WHERE list = 1 ORDER BY id")[-1].rows


with nucleus.connect(url) as server, \
        nucleus.connect(":memory:") as phone, nucleus.connect(":memory:") as laptop:
    print("server:", server.server_version)
    server.execute("DROP TABLE IF EXISTS sync_todos")
    server.execute(
        "CREATE TABLE sync_todos (id int PRIMARY KEY, list int NOT NULL, "
        "title text NOT NULL CHECK (length(title) <= 40), done bool NOT NULL DEFAULT false)")
    server.execute("ALTER TABLE sync_todos SET (sync_conflict = 'last_writer_wins')")
    server.execute("INSERT INTO sync_todos VALUES (1, 1, 'milk', false), (2, 1, 'eggs', false), "
                   "(3, 2, 'not on this list', false)")

    # ----------------------------------------- 1. shapes, read and written
    for device in (phone, laptop):
        device.execute("SYNC SHAPE groceries AS SELECT * FROM sync_todos WHERE list = 1")
        device.sync(server)
    print("the phone holds:", todos(phone))
    assert todos(phone) == todos(laptop) == [(1, "milk", False), (2, "eggs", False)]

    # Offline: each writes what it likes, and reads its own writes.
    phone.execute("INSERT INTO sync_todos VALUES (10, 1, 'bread', false)")
    phone.execute("UPDATE sync_todos SET done = true WHERE id = 1")
    laptop.execute("INSERT INTO sync_todos VALUES (11, 1, 'tea', false)")
    print("the phone's writes waiting:", phone.sync_pending())

    # ------------------------------- 2. one row changed on both, offline
    phone.execute("UPDATE sync_todos SET title = 'brown eggs' WHERE id = 2")
    laptop.execute("UPDATE sync_todos SET title = 'free-range eggs' WHERE id = 2")  # later
    # ------------------------------------- 3. a write the server refuses
    laptop.execute("UPDATE sync_todos SET title = 'a title far too long for the server to keep' WHERE id = 11")

    # Back online, the phone last: the laptop's later write still wins.
    for _ in range(2):
        for device in (laptop, phone):
            device.sync_settle(server)
    print("the server holds:", todos(server))
    assert todos(phone) == todos(laptop) == todos(server)
    assert dict((i, t) for i, t, _ in todos(server))[2] == "free-range eggs"
    refused = laptop.query("SELECT seq, op, code FROM nc_sync_refused")[-1].rows
    print("refused on the laptop:", refused)
    assert [code for _, _, code in refused] == ["23514"]
    laptop.execute("DELETE FROM nc_sync_refused")  # handled
    server.execute("DROP TABLE sync_todos")
    print("ok")
