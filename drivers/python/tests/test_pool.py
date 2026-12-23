# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""nucleus.Pool — against the server NUCLEUS_HOST/NUCLEUS_PORT
(scripts/driver-tests.sh), else a database in this process
(NUCLEUS_EMBEDDED_LIB)."""

import os
import socket
import sys
import threading
import time
import unittest
import uuid

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import nucleus

HOST = os.environ.get("NUCLEUS_HOST")
PORT = int(os.environ.get("NUCLEUS_PORT", "20035"))


def pool(**kw):
    if HOST:
        return nucleus.Pool(HOST, PORT, **kw)
    db = nucleus.Database(":memory:")
    p = nucleus.Pool(connect=db.connect, **kw)
    p._db = db
    return p


def table():
    return "pool_" + uuid.uuid4().hex[:10]


class PoolTests(unittest.TestCase):
    def test_a_connection_given_back_holds_nothing_of_its_borrower(self):
        with pool(max_size=1) as p:
            t = table()
            p.execute(f"CREATE TABLE {t} (id int PRIMARY KEY)")
            with p.connection() as c:
                first = c
                c.execute("SET statement_timeout = '7s'")
                c.execute("BEGIN")
                c.execute(f"INSERT INTO {t} VALUES (1)")
                # A stream left unread, too.
                c.stream("SELECT i FROM generate_series(1, 100000) i", fetch=10)
            with p.connection() as c:
                self.assertIs(c, first)  # the one connection, lent again
                self.assertEqual(c.status, 0)
                with self.assertRaises(nucleus.Error) as e:
                    c.execute("SHOW statement_timeout")
                self.assertEqual(e.exception.code, "42704")
                self.assertEqual(c.execute(f"SELECT count(*) FROM {t}").rows, [(0,)])

    def test_transactions_commit_or_roll_back_with_their_block(self):
        with pool(max_size=2) as p:
            t = table()
            p.execute(f"CREATE TABLE {t} (id int PRIMARY KEY)")
            with p.transaction() as c:
                c.execute(f"INSERT INTO {t} VALUES (1)")
            with self.assertRaises(RuntimeError):
                with p.transaction() as c:
                    c.execute(f"INSERT INTO {t} VALUES (2)")
                    raise RuntimeError("rolled back")
            self.assertEqual(p.execute(f"SELECT id FROM {t}").rows, [(1,)])

    def test_its_size_holds_and_a_wait_ends(self):
        with pool(max_size=3, timeout=5) as p:
            t = table()
            p.execute(f"CREATE TABLE {t} (id int PRIMARY KEY)")
            peak, errors, lock = [0], [], threading.Lock()

            def work(k):
                try:
                    for i in range(30):
                        with p.connection() as c:
                            with lock:
                                peak[0] = max(peak[0], p.stats()["size"])
                            c.execute(f"INSERT INTO {t} VALUES ($1)", [k * 1000 + i])
                except Exception as e:  # pragma: no cover - reported below
                    errors.append(e)

            threads = [threading.Thread(target=work, args=(k,)) for k in range(8)]
            for th in threads:
                th.start()
            for th in threads:
                th.join(60)
            self.assertEqual(errors, [])
            self.assertLessEqual(peak[0], 3)
            self.assertEqual(p.execute(f"SELECT count(*) FROM {t}").rows, [(240,)])
            held = [p.getconn() for _ in range(3)]
            start = time.monotonic()
            with self.assertRaises(nucleus.PoolTimeout) as e:
                p.getconn(timeout=0.2)
            self.assertEqual(e.exception.code, "53300")
            self.assertLess(time.monotonic() - start, 2)
            # One given back meanwhile ends a wait — one without a limit
            # too (a condition's timeout that long overflowed).
            threading.Timer(0.1, p.putconn, [held.pop()]).start()
            c = p.getconn(timeout=float("inf"))
            for h in [c, *held]:
                p.putconn(h)
            self.assertEqual(p.stats(), {"size": 3, "idle": 3, "lent": 0, "waiting": 0})

    @unittest.skipUnless(HOST, "a server's connection")
    def test_an_idle_connection_the_server_ended_is_not_lent(self):
        # As a server restarted: the idle connection's socket at its end
        # (here its read side shut) — seen before it is lent, no round trip.
        with pool(max_size=2) as p:
            c = p.getconn()
            p.putconn(c)
            c._sock.shutdown(socket.SHUT_RD)
            d = p.getconn()
            self.assertIsNot(d, c)
            self.assertEqual(d.execute("SELECT 1").rows, [(1,)])
            p.putconn(d)
            self.assertEqual(p.stats()["size"], 1)

    def test_a_broken_or_old_connection_is_closed_not_lent(self):
        with pool(max_size=2, max_lifetime=0.2) as p:
            with p.connection() as c:
                old = c
            time.sleep(0.3)
            with p.connection() as c:
                self.assertIsNot(c, old)
                # Broken: closed when given back.
                c._broken = True
            self.assertEqual(p.stats()["size"], 0)
            with self.assertRaises(ValueError):
                p.putconn(old)

    def test_min_size_and_close(self):
        p = pool(min_size=2, max_size=4)
        self.assertEqual(p.stats()["idle"], 2)
        c = p.getconn()
        p.close()
        with self.assertRaises(nucleus.PoolClosed):
            p.getconn()
        p.putconn(c)  # closed, not kept
        self.assertEqual(p.stats()["size"], 0)


if __name__ == "__main__":
    unittest.main()
