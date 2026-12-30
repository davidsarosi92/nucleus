# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The Python driver against a running nucleus server (NUCLEUS_HOST,
NUCLEUS_PORT; scripts/driver-tests.sh starts one) — or, given
NUCLEUS_URL, whatever that connection string names: "file:<dir>" runs
the same tests on a database in this process (the embedded edition)."""

import datetime as dt
import decimal
import os
import sys
import tempfile
import threading
import time
import unittest
import uuid

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import nucleus  # noqa: E402

HOST = os.environ.get("NUCLEUS_HOST", "127.0.0.1")
PORT = int(os.environ.get("NUCLEUS_PORT", str(nucleus.DEFAULT_PORT)))


URL = os.environ.get("NUCLEUS_URL")
EMBEDDED = bool(URL) and not URL.startswith("nucleus://")


def connect(**kw):
    if URL:
        return nucleus.connect(URL, **kw)
    return nucleus.connect(HOST, PORT, **kw)


# Logins: a database in the process has none.
server_only = unittest.skipIf(EMBEDDED, "a database in the process has no login")


def _has(module):
    try:
        __import__(module)
        return True
    except ImportError:
        return False


def table():
    return "py_" + uuid.uuid4().hex[:8]


LONG_QUERY = ("SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b "
              "WHERE a.a + b.b = -1")


@unittest.skipIf(os.environ.get("NUCLEUS_NO_CANCEL"), "a server from before protocol 17")
class Cancellation(unittest.TestCase):
    """A running statement cancelled: that one, and no other."""

    def check(self, connect=nucleus.connect, **kw):
        with connect(**kw) as c:
            for run in (lambda: c.execute(LONG_QUERY),
                        lambda: c.cursor().execute(LONG_QUERY).fetchall()):
                token, said = c.cancel_token(), []
                t = threading.Timer(0.2, lambda: said.append(token.cancel()))
                t.start()
                with self.assertRaises(nucleus.OperationalError) as e:
                    run()
                t.join()
                self.assertEqual((e.exception.code, said), ("57014", [True]))
                # The session goes on, and the token is spent.
                self.assertEqual(c.execute("SELECT 1").rows, [(1,)])
                self.assertFalse(token.cancel())
            # Early: the next statement, not the one after it.
            self.assertTrue(c.cancel_token().cancel())
            with self.assertRaises(nucleus.OperationalError) as e:
                c.execute("SELECT 1")
            self.assertEqual(e.exception.code, "57014")
            # Counted right past a pipeline.
            c.pipeline([("SELECT 1", ()), ("SELECT 2", ())])
            token = c.cancel_token()
            self.assertEqual(c.execute("SELECT 1").rows, [(1,)])
            self.assertFalse(token.cancel())

    def test_a_statement(self):
        # (Over TCP, or in this process.)
        self.check(connect)

    @server_only
    @unittest.skipUnless(os.environ.get("NUCLEUS_TLS_CA"), "no TLS server")
    def test_over_tls(self):
        self.check(host=HOST, port=PORT, tls_ca=os.environ["NUCLEUS_TLS_CA"])

    @server_only
    @unittest.skipUnless(os.environ.get("NUCLEUS_SOCKET"), "no Unix socket")
    def test_over_a_unix_socket(self):
        self.check(host=os.environ["NUCLEUS_SOCKET"], port=PORT)


class Databases(unittest.TestCase):
    @server_only
    def test_another_database_of_the_server(self):
        shop = table()
        with connect() as here:
            try:
                here.execute(f"CREATE DATABASE {shop}")
            except nucleus.Error as e:
                if e.code != "42601":
                    raise
                self.skipTest("a server from before 0.5.0 has one database")
            try:
                with connect(database=shop) as there:
                    self.assertEqual(there.execute("SELECT current_database()").rows[0][0], shop)
                    there.execute("CREATE TABLE sold (name TEXT)")
                    there.execute("INSERT INTO sold VALUES ('Tihany')")
                    with self.assertRaises(nucleus.Error) as e:
                        here.execute("SELECT * FROM sold")
                    self.assertEqual(e.exception.code, "42P01")
                self.assertEqual(here.execute(f"SELECT name FROM {shop}.public.sold").rows[0][0], "Tihany")
            finally:
                here.execute(f"DROP DATABASE {shop} WITH (FORCE)")
            with self.assertRaises(nucleus.Error) as e:
                connect(database=shop)
            self.assertEqual(e.exception.code, "3D000")


class Conformance(unittest.TestCase):
    def test_types_both_ways(self):
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id BIGINT PRIMARY KEY, b BOOLEAN, f FLOAT, s TEXT, n NUMERIC(10, 2), "
                      "d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, iv INTERVAL, tags TEXT[])")
            row = (
                1, True, 0.5, "héllo", decimal.Decimal("123.45"), dt.date(2024, 2, 29),
                dt.datetime(2024, 3, 10, 14, 5, 6, 500000),
                dt.datetime(2024, 3, 10, 12, 0, tzinfo=dt.timezone.utc),
                nucleus.Interval(1, 2, 3_000_000), ["a", None, "c"],
            )
            r = c.execute(f"INSERT INTO {t} VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)", row)
            self.assertEqual((r.command, r.count), ("INSERT", 1))
            r = c.execute(f"SELECT * FROM {t}")
            self.assertEqual(r.rows, [row])
            self.assertEqual([col.type for col in r.columns][4:6], ["numeric", "date"])
            self.assertEqual(r.columns[9].type, "text[]")
            # NULLs, big integers, timedelta and text parameters.
            c.execute(f"INSERT INTO {t} (id, iv) VALUES ($1, $2)", [2**62, dt.timedelta(days=1, seconds=5)])
            self.assertEqual(c.execute(f"SELECT b, iv FROM {t} WHERE id = $1", [2**62]).rows,
                             [(None, nucleus.Interval(0, 1, 5_000_000))])
            self.assertEqual(c.execute(f"SELECT id FROM {t} WHERE d = $1", ["2024-02-29"]).rows, [(1,)])
            self.assertEqual(c.execute("SELECT 1.50 + 1, 7 / 2.0").rows,
                             [(decimal.Decimal("2.50"), decimal.Decimal("3.5000000000000000"))])

    def test_uuid(self):
        t = table()
        u = uuid.UUID("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id UUID PRIMARY KEY, n INT)")
            c.execute(f"INSERT INTO {t} VALUES ($1, 1)", [u])
            r = c.execute(f"SELECT id, id::text, gen_random_uuid() FROM {t}")
            self.assertEqual(r.columns[0].type, "uuid")
            self.assertEqual(r.rows[0][:2], (u, str(u)))
            self.assertIsInstance(r.rows[0][2], uuid.UUID)
            self.assertEqual(r.rows[0][2].version, 4)
            self.assertEqual(c.execute(f"SELECT n FROM {t} WHERE id = $1", [str(u).upper()]).rows, [(1,)])

    def test_json(self):
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, doc JSON)")
            c.execute_many(f"INSERT INTO {t} VALUES ($1, $2)", [
                (1, {"name": "Ann", "tags": ["a", "b"], "n": 2.5}),
                (2, nucleus.Json([1, "two", None])),
                (3, nucleus.Json("just text")),
                (4, None)])
            r = c.execute(f"SELECT doc, doc::text FROM {t} ORDER BY id")
            self.assertEqual(r.columns[0].type, "json")
            self.assertEqual([row[0] for row in r.rows],
                             [{"name": "Ann", "tags": ["a", "b"], "n": 2.5}, [1, "two", None], "just text", None])
            self.assertEqual(r.rows[0][1], '{"n": 2.5, "name": "Ann", "tags": ["a", "b"]}')
            # A dict is json; a list stays an array.
            self.assertEqual(c.execute("SELECT $1::text", [{"b": 1, "a": {}}]).rows, [('{"a": {}, "b": 1}',)])
            with self.assertRaises(nucleus.DataError) as e:
                c.execute("SELECT '{bad'::json")
            self.assertEqual(e.exception.code, "22P02")
            # In batches, and back in by a columnar load.
            for b in c.batches(f"SELECT doc FROM {t} ORDER BY id"):
                self.assertEqual(b.column(0).to_list()[:2], [{"name": "Ann", "tags": ["a", "b"], "n": 2.5},
                                                          [1, "two", None]])

    def test_json_and_uuid_arrays(self):
        with connect() as c:
            try:
                c.execute("SELECT ARRAY['1'::json]")
            except nucleus.Error as e:
                self.assertEqual(e.code, "0A000")
                self.skipTest("arrays of json came with 0.5.0")
            t, u = table(), uuid.UUID("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, docs JSON[], ids UUID[])")
            docs = [{"a": [1, "x"]}, None, nucleus.Json("two"), nucleus.Json([3])]
            c.execute(f"INSERT INTO {t} VALUES (1, $1, $2), (2, NULL, '{{}}')", [docs, [u, None]])
            r = c.execute(f"SELECT docs, ids, docs[1] FROM {t} ORDER BY id")
            want = [([{"a": [1, "x"]}, None, "two", [3]], [u, None], {"a": [1, "x"]}), (None, [], None)]
            self.assertEqual(r.rows, want)
            for b in c.batches(f"SELECT docs, ids FROM {t} ORDER BY id"):
                self.assertEqual(b.column(0).to_list(), [w[0] for w in want])
                self.assertEqual(b.column(1).to_list(), [w[1] for w in want])
                if _has("pyarrow"):
                    self.assertEqual(b.column(0).to_arrow().to_pylist(), [['{"a": [1, "x"]}', None, '"two"', "[3]"], None])
                    self.assertEqual(b.column(1).to_arrow().to_pylist(), [[str(u), None], []])

    def test_sparse_vector(self):
        t = table()
        sv = nucleus.SparseVector
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, v sparsevec(100000))")
            a = sv.of({0: 1, 99999: 2}, 100000)
            c.execute_many(f"INSERT INTO {t} VALUES ($1, $2)", [
                (1, a), (2, sv.of({5: -3.5}, 100000)), (3, sv.of({}, 100000))])
            r = c.execute(f"SELECT id, v, v <-> $1 FROM {t} ORDER BY v <-> $1 LIMIT 2",
                          [sv.of({99999: 2.5, 0: 1}, 100000)])
            self.assertEqual(r.columns[1].type, "sparsevec")
            self.assertEqual([row[0] for row in r.rows], [1, 3])
            self.assertEqual(r.rows[0][1], a)
            self.assertEqual(r.rows[0][2], 0.5)
            self.assertEqual(str(r.rows[0][1]), "{1:1,100000:2}/100000")
            self.assertEqual(r.rows[0][1].to_dict(), {0: 1.0, 99999: 2.0})
            batch = next(iter(c.batches(f"SELECT v FROM {t} ORDER BY id")))
            self.assertEqual(batch.column(0).to_list()[1], sv(100000, (5,), (-3.5,)))
            # A position past the dimensions: the server's check refuses it.
            with self.assertRaises(nucleus.DataError):
                c.execute(f"INSERT INTO {t} VALUES (4, $1)", [sv(3, (3,), (1.0,))])

    def test_memory(self):
        t = table()
        with connect() as c:
            c.execute(f"CREATE MODEL {t}_h USING hashing WITH (dimensions = 64)")
            c.execute(f"CREATE MEMORY STORE {t} USING {t}_h WITH (merge = 0.99)")
            c.execute("SET embedding.pending = wait")
            a, did = c.remember(t, "u1", "likes green tea", kind="preference", confidence=0.6)
            self.assertEqual(did, "inserted")
            self.assertEqual(c.remember(t, "u1", "likes green tea"), (a, "merged"))
            c.remember(t, "u1", "lives in Budapest", source="chat")
            c.remember(t, "u1", "a one-off code", expires=dt.timedelta(minutes=-1))
            c.remember(t, "u1", "meeting on Friday", expires="1 day")
            b, did = c.remember(t, "u1", "lives in Szeged",
                                replaces=c.recall(t, "u1", "Budapest", 1)[0]["id"])
            self.assertEqual(did, "replaced")
            found = c.recall(t, "u1", "where does the user live")
            self.assertEqual(sorted(m["content"] for m in found),
                             ["likes green tea", "lives in Szeged", "meeting on Friday"])
            tea = [m for m in found if m["content"] == "likes green tea"][0]
            self.assertEqual((tea["id"], tea["kind"], tea["seen"]), (a, "preference", 2))
            self.assertEqual(c.recall(t, "u2", "tea"), [])
            self.assertTrue(c.forget(t, a))
            self.assertFalse(c.forget(t, a))
            self.assertEqual(len(c.recall(t, "u1", "tea", k=1)), 1)
            c.remember(t, f"{t}-s", "a secret of hers")
            c.remember(t, f"{t}-s", "another one")
            erasure, rows, scrubbed, found = c.forget_subject(f"{t}-s")
            self.assertEqual((rows, scrubbed, found), (2, True, 0))
            self.assertEqual(c.execute("SELECT rows FROM nc_catalog.erasures WHERE erasure = $1",
                                       (erasure,)).rows, [(2,)])
            c.execute(f"DROP TABLE {t}")
            c.execute(f"DROP MODEL {t}_h")

    def test_vector(self):
        import array
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, v vector(3))")
            c.execute_many(f"INSERT INTO {t} VALUES ($1, $2)", [
                (1, array.array("f", [1, 2, 3])), (2, array.array("f", [4, 6, 3])),
                (3, array.array("f", [-1, 0.5, 1e-7]))])
            r = c.execute(f"SELECT id, v, v <-> $1 FROM {t} ORDER BY v <-> $1 LIMIT 2",
                          [array.array("f", [1, 2, 3.5])])
            self.assertEqual(r.columns[1].type, "vector")
            self.assertEqual([row[0] for row in r.rows], [1, 3])
            self.assertEqual(r.rows[0][1], array.array("f", [1, 2, 3]))
            self.assertEqual(r.rows[0][2], 0.5)
            self.assertEqual(c.execute(f"SELECT v::text FROM {t} WHERE id = 3").rows, [("[-1,0.5,1e-7]",)])
            with self.assertRaises(nucleus.DataError):
                c.execute(f"INSERT INTO {t} VALUES (4, $1)", [array.array("f", [1])])
            batch = next(iter(c.batches(f"SELECT v FROM {t} ORDER BY id")))
            self.assertEqual(batch.column(0).to_list()[2], array.array("f", [-1, 0.5, 1e-7]))
            self.assertEqual(c.load(t, {"id": [5, 6], "v": [array.array("f", [0, 0, 1]), array.array("f", [0, 1, 0])]}), 2)
            self.assertEqual(c.execute(f"SELECT id FROM {t} WHERE v <-> '[0,0,1]' < 1.5 ORDER BY id").rows, [(3,), (5,), (6,)])
            if _has("numpy"):
                import numpy as np
                q = np.array([4, 6, 3], dtype=np.float32)
                self.assertEqual(c.execute(f"SELECT id FROM {t} WHERE v = $1", [q]).rows, [(2,)])
                # A column of vectors: an (n, d) float32 array, read in place.
                m = next(iter(c.batches(f"SELECT v FROM {t} ORDER BY id"))).column(0).to_numpy()
                self.assertEqual((m.shape, m.dtype), ((5, 3), np.float32))
                self.assertFalse(m.flags.owndata)
                self.assertEqual(m[1].tolist(), [4, 6, 3])
                c.execute(f"INSERT INTO {t} VALUES (7, NULL)")
                m = next(iter(c.batches(f"SELECT v FROM {t} ORDER BY id"))).column(0).to_numpy()
                self.assertTrue(np.ma.is_masked(m[5, 0]))
                self.assertEqual(m[4].tolist(), [0, 1, 0])
                if _has("pyarrow"):
                    a = c.arrow(f"SELECT v FROM {t} ORDER BY id").column("v")
                    self.assertEqual(str(a.type), "fixed_size_list<item: float>[3]")
                    self.assertEqual(a.to_pylist()[1], [4, 6, 3])
                    self.assertIsNone(a.to_pylist()[5])
            # Components by position.
            self.assertEqual(c.execute(f"SELECT v[2], v[2:3]::text FROM {t} WHERE id = 2").rows, [(6.0, "[6,3]")])
            c.execute(f"UPDATE {t} SET v[3] = 9 WHERE id = 2")
            self.assertEqual(c.execute(f"SELECT v FROM {t} WHERE id = 2").rows[0][0], array.array("f", [4, 6, 9]))

    def test_encrypted_columns(self):
        # The format's vectors, shared by every driver (nucleus PLAN.md
        # §M14.30 K5), then a column through the database.
        from nucleus.columns import ColumnKey
        # (Beside the driver in its own repository, nucleus-python; in
        # nucleus's, drivers/ holds it.)
        here = os.path.dirname(__file__)
        path = os.environ.get("NUCLEUS_VECTORS") or next(
            p for p in (os.path.join(here, "..", "encrypted-columns.txt"),
                        os.path.join(here, "..", "..", "encrypted-columns.txt"))
            if os.path.exists(p))
        with open(path, encoding="utf-8") as f:
            lines = [l.split(" ") for l in f.read().splitlines() if not l.startswith("#")]
        master = bytes.fromhex(lines[0][1])
        for name, kind, value, nonce, sealed, index in lines[1:]:
            value = "" if value == "-" else value
            v = {"bytes": lambda: bytes.fromhex(value), "text": lambda: bytes.fromhex(value).decode(),
                 "int": lambda: int(value)}[kind]()
            k = ColumnKey(master, name)
            self.assertEqual(k.encrypt(v, bytes.fromhex(nonce)).hex(), sealed, name)
            self.assertEqual(k.blind_index(v).hex(), index, name)
            self.assertEqual(k.decrypt(bytes.fromhex(sealed)), v)
        email, balance = ColumnKey(b"\x5a" * 32, "users.email"), ColumnKey(b"\x5a" * 32, "users.balance")
        with self.assertRaises(ValueError):
            ColumnKey(b"\x5a" * 32, "users.phone").decrypt(email.encrypt("x"))
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id BIGINT PRIMARY KEY, email BYTEA, email_index BYTEA, balance BYTEA)")
            for i, who, money in [(1, "ann@example.com", 100), (2, "bob@example.com", -5), (3, "ann@example.com", 7)]:
                c.execute(f"INSERT INTO {t} VALUES ($1, $2, $3, $4)",
                          [i, email.encrypt(who), email.blind_index(who), balance.encrypt(money)])
            rows = c.execute(f"SELECT id, email, balance FROM {t} WHERE email_index = $1 ORDER BY id",
                             [email.blind_index("ann@example.com")]).rows
            self.assertEqual([(r[0], email.decrypt(r[1]), balance.decrypt(r[2])) for r in rows],
                             [(1, "ann@example.com", 100), (3, "ann@example.com", 7)])

    def test_subject_key(self):
        # A sealed table's rows of a subject whose key its user holds open
        # only for a session that presents it (the k message, protocol 8).
        t, who = table(), "py-" + uuid.uuid4().hex[:8]
        secret = bytes(range(32))
        with connect() as admin, connect() as other:
            try:
                admin.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)")
                admin.execute(f"ALTER TABLE {t} SET SUBJECT (owner)")
                admin.execute(f"INSERT INTO {t} VALUES (1, $1, 'held')", [who])
                admin.hold_subject_key(who, secret)
            except nucleus.DatabaseError as e:
                if e.code == "55000":
                    self.skipTest("no store of subject keys here")
                raise
            with self.assertRaises(nucleus.OperationalError) as e:
                other.execute(f"SELECT body FROM {t}")
            self.assertEqual(e.exception.code, "28000")
            with self.assertRaises(nucleus.OperationalError) as e:
                other.present_subject_key(who, b"\x01" * 32)
            self.assertEqual(e.exception.code, "28000")
            other.present_subject_key(who, secret)
            self.assertEqual(other.execute(f"SELECT body FROM {t}").rows, [("held",)])

    def test_core_types(self):
        import ipaddress
        t = table()
        mood = t + "_mood"
        with connect() as c:
            c.execute(f"CREATE TYPE {mood} AS ENUM ('sad', 'happy')")
            c.execute(f"CREATE TABLE {t} (s SMALLINT, i INTEGER, r REAL, b BYTEA, tm TIME, "
                      f"ch CHAR(3), ip INET, net CIDR, m {mood})")
            row = (-2, 70000, 0.1, b"\x00\xff", dt.time(12, 34, 56, 500000), "ab ",
                   ipaddress.ip_interface("10.1.2.3/8"), ipaddress.ip_network("2001:db8::/32"),
                   "happy")
            c.execute(f"INSERT INTO {t} VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)", list(row))
            r = c.execute(f"SELECT * FROM {t}")
            self.assertEqual(r.rows, [row])
            self.assertEqual([col.type for col in r.columns],
                             ["smallint", "integer", "real", "bytea", "time", "character",
                              "inet", "cidr", mood])
            # A plain address is a host; 24:00:00 is the end of the day.
            r = c.execute("SELECT $1::inet, time '24:00'", [ipaddress.ip_address("::1")])
            self.assertEqual(r.rows, [(ipaddress.ip_interface("::1/128"), dt.time.max)])
            self.assertEqual(c.execute(f"SELECT count(*) FROM {t} WHERE b = $1 AND ip <<= $2",
                                       [bytearray(b"\x00\xff"), ipaddress.ip_network("10.0.0.0/8")]).rows,
                             [(1,)])

    def test_errors(self):
        with connect() as c:
            with self.assertRaises(nucleus.ProgrammingError) as e:
                c.execute("SELECT * FROM nosuch")
            self.assertEqual(e.exception.code, "42P01")
            with self.assertRaises(nucleus.DataError):
                c.execute("SELECT 1 / 0")
            t = table()
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY)")
            c.execute(f"INSERT INTO {t} VALUES (1)")
            with self.assertRaises(nucleus.IntegrityError) as e:
                c.execute(f"INSERT INTO {t} VALUES (1)")
            self.assertEqual(e.exception.code, "23505")
            # What to do about it: the hint (protocol version 5).
            with self.assertRaises(nucleus.ProgrammingError) as e:
                c.execute(f"SELECT ib FROM {t}")
            self.assertEqual(e.exception.hint, 'Perhaps you meant column "id".')
            with self.assertRaises(nucleus.DataError) as e:
                c.execute("SELECT 'x'::integer")
            self.assertIsNone(e.exception.hint)
            # Several statements: results, until the first error.
            self.assertEqual(len(c.query("SELECT 1; SELECT 2")), 2)
            self.assertEqual(c.execute("SELECT 3").rows, [(3,)])

    def test_a_value_python_cannot_hold(self):
        # A date past year 9999 (the database has them; Python does not):
        # a DataError, and the connection keeps its place — the next
        # query reads its own replies, not the rest of this one's.
        with connect() as c:
            far = "SELECT 1, DATE '9999-12-31' + 10 UNION ALL SELECT 2, DATE '2020-01-01'"
            for q in [far, "SELECT TIMESTAMP '9999-12-31 23:00' + INTERVAL '2 days'",
                      "SELECT DATE '0001-01-01' - 1"]:
                with self.assertRaises(nucleus.DataError) as e:
                    c.execute(q)
                self.assertEqual(e.exception.code, "22008")
                self.assertEqual(c.execute("SELECT 42").rows, [(42,)])
            out = c.pipeline([far, "SELECT 43"])
            self.assertIsInstance(out[0], nucleus.DataError)
            self.assertEqual(out[1].rows, [(43,)])
            # A stream: that row fails, the rest come.
            s = c.stream(far)
            with self.assertRaises(nucleus.DataError):
                next(s)
            self.assertEqual(next(s), (2, dt.date(2020, 1, 1)))
            self.assertEqual(list(s), [])
            self.assertEqual(c.execute("SELECT 44").rows, [(44,)])

    def test_documents(self):
        # A collection's documents by MongoDB's requests (protocol 9).
        t = table()
        with connect() as c:
            c.execute(f"CREATE COLLECTION {t}")
            c.execute(f"CREATE TABLE {t}_audit (n INT)")
            p = c.collection(t)
            self.assertEqual(p.insert_one({"_id": 1, "name": "ann", "age": 34}), 1)
            self.assertEqual(p.insert_many([{"_id": 2, "name": "bob", "age": 25, "tags": ["x"]},
                                            {"_id": 3, "name": "cy", "age": 40}]), [2, 3])
            self.assertEqual(p.find({"age": {"$gte": 25}}, {"name": 1, "_id": 0}, {"age": -1}, 1, 1),
                             [{"name": "ann"}])
            self.assertEqual(p.find(sort=[("age", 1)], projection={"_id": 1}), [{"_id": 2}, {"_id": 1}, {"_id": 3}])
            self.assertEqual(p.count_documents({"age": {"$gt": 30}}), 2)
            u = p.update_many({}, {"$max": {"age": 30}})
            self.assertEqual((u.matched, u.modified, u.upserted_id), (3, 1, None))
            u = p.update_one({"name": "dan"}, {"$set": {"age": 5}}, upsert=True)
            self.assertEqual((u.matched, u.modified), (0, 0))
            self.assertIsNotNone(u.upserted_id)
            u = p.replace_one({"_id": 3}, {"name": "cyrus"})
            self.assertEqual((u.matched, u.modified), (1, 1))
            self.assertEqual(p.find_one({"_id": 3}), {"_id": 3, "name": "cyrus"})
            # An update needs operators; a replacement has none.
            for call in (lambda: p.update_one({}, {"name": "x"}), lambda: p.replace_one({}, {"$set": {"a": 1}})):
                with self.assertRaises(nucleus.Error) as e:
                    call()
                self.assertEqual(e.exception.code, "22023")
            self.assertEqual(p.delete_one({"age": {"$gte": 30}}), 1)
            self.assertEqual(p.delete_many({}), 3)
            # In a transaction with a table: rolled back, then committed.
            for commit in (False, True):
                c.execute("BEGIN")
                c.execute(f"INSERT INTO {t}_audit VALUES (1)")
                p.insert_one({"_id": 9})
                c.execute("COMMIT" if commit else "ROLLBACK")
                self.assertEqual(p.count_documents({}), int(commit))
                self.assertEqual(c.execute(f"SELECT count(*) FROM {t}_audit").rows, [(int(commit),)])
            with self.assertRaises(nucleus.ProgrammingError) as e:
                c.collection("py_nosuch").count_documents({})
            self.assertEqual(e.exception.code, "42P01")

    def test_queues(self):
        # Tasks added, a priority first, taken under a lease, finished
        # with their work, failed into a retry and a dead letter; process
        # doing each once.
        t = table()
        with connect() as c:
            c.execute(f"CREATE QUEUE {t} (kind TEXT NOT NULL) "
                      "WITH (max_attempts = 2, backoff = '1 millisecond')")
            c.execute(f"CREATE TABLE {t}_worked (id BIGINT PRIMARY KEY, kind TEXT)")
            q = c.queue_of(t)
            first = q.add({"kind": "one"})
            urgent = q.add({"kind": "urgent", "priority": -1})
            [task] = q.take(lease_ms=60000)
            self.assertEqual((task["id"], task["attempt"], task["kind"]), (urgent, 1, "urgent"))
            q.finish(task)
            [task] = q.take(5)
            self.assertEqual(task["id"], first)
            self.assertEqual(q.fail(task, "try later", retry_after_ms=0), "retry")
            [again] = q.take()
            self.assertEqual(again["attempt"], 2)
            with self.assertRaises(nucleus.DatabaseError) as e:
                q.finish(task)
            self.assertEqual(e.exception.code, "55000")
            self.assertEqual(q.fail(again), "dead")
            for i in range(6):
                q.add({"kind": "bad" if i == 2 else f"t{i}"})

            def work(task):
                c.execute(f"INSERT INTO {t}_worked VALUES ($1, $2)", [task["id"], task["kind"]])
                if task["kind"] == "bad":
                    raise RuntimeError("bad work")

            finished = 0
            for _ in range(200):
                if c.execute(f"SELECT count(*) FROM {t}").rows == [(0,)]:
                    break
                finished += q.process(work, limit=4)
                time.sleep(0.002)
            self.assertEqual(finished, 5)
            self.assertEqual(c.execute(f"SELECT count(*) FROM {t}_worked").rows, [(5,)])
            self.assertEqual(
                c.execute(f"SELECT kind, attempts, error FROM {t}_dead ORDER BY seq").rows,
                [("one", 2, "failed on attempt 2"), ("bad", 2, "bad work")])
            with self.assertRaises(nucleus.ProgrammingError) as e:
                c.queue_of("py_nosuch").take()
            self.assertEqual(e.exception.code, "42P01")

    @unittest.skipIf(EMBEDDED, "one connection to a database in the process")
    def test_queue_conflict_runs_the_work_again(self):
        # A conflict at the commit runs the task's work again; the task is
        # finished once, the first try's writes gone.
        t = table()
        with connect() as c, connect() as other:
            c.execute(f"CREATE QUEUE {t} (kind TEXT)")
            c.execute(f"CREATE TABLE {t}_count (id INT PRIMARY KEY, n INT)")
            c.execute(f"INSERT INTO {t}_count VALUES (1, 0)")
            q = c.queue_of(t)
            q.add({"kind": "counted"})
            tries = []

            def counting(task):
                tries.append(task["attempt"])
                c.execute(f"UPDATE {t}_count SET n = n + 1 WHERE id = 1")
                if len(tries) == 1:
                    other.execute(f"UPDATE {t}_count SET n = n + 100 WHERE id = 1")

            self.assertEqual(q.process(counting), 1)
            self.assertEqual(tries, [1, 1])
            self.assertEqual(c.execute(f"SELECT n FROM {t}_count").rows, [(101,)])
            self.assertEqual(c.execute(f"SELECT count(*) FROM {t}").rows, [(0,)])

    def test_live_queries(self):
        # A subscription's result kept as commits change it (DOCS.md 8.47).
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, title TEXT, done BOOLEAN)")
            c.execute(f"INSERT INTO {t} VALUES (1, 'a', false), (2, 'b', true)")
            with c.subscribe(f"SELECT id, title FROM {t} WHERE done = $1 ORDER BY id", [False]) as s:
                self.assertEqual([col.name for col in s.columns], ["id", "title"])
                self.assertEqual(s.rows, [(1, "a")])
                self.assertEqual(s.records(), [{"id": 1, "title": "a"}])
                first = s.at
                self.assertEqual(s.changes(), [])
                c.execute(f"INSERT INTO {t} VALUES (3, 'c', false)")
                c.execute(f"UPDATE {t} SET title = 'A' WHERE id = 1")
                got = s.changes(1000)
                self.assertIn((-1, (1, "a")), got)
                self.assertIn((1, (1, "A")), got)
                self.assertEqual(sorted(s.rows), [(1, "A"), (3, "c")])
                self.assertGreater(s.at, first)
                name = s.name
            with self.assertRaises(nucleus.ProgrammingError) as e:
                c.execute(f"CHANGES {name}")
            self.assertEqual(e.exception.code, "42704")

    @unittest.skipIf(EMBEDDED, "one connection to a database in the process")
    def test_live_query_wakes_on_another_session_s_commit(self):
        import threading
        t = table()
        with connect() as c, connect() as other:
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY)")
            s = c.subscribe(f"SELECT count(*) FROM {t}")
            self.assertEqual(s.rows, [(0,)])

            def writer():
                time.sleep(0.05)
                other.execute(f"INSERT INTO {t} VALUES (1)")

            th = threading.Thread(target=writer)
            th.start()
            started = time.monotonic()
            got = s.changes(10000)
            th.join()
            self.assertLess(time.monotonic() - started, 10)
            self.assertEqual(got, [(-1, (0,)), (1, (1,))])
            self.assertEqual(s.rows, [(1,)])
            s.close()

    def test_streams(self):
        # A stream appended, a group's batches processed exactly once with
        # their work, waits (protocol 10).
        t = table()
        with connect() as c:
            c.execute(f"CREATE STREAM {t} (name TEXT NOT NULL, n INT)")
            c.execute(f"CREATE TABLE {t}_done (seq BIGINT PRIMARY KEY, name TEXT)")
            s = c.stream_of(t)
            self.assertEqual(s.wait(0, 20), 0)
            for i in range(5):
                s.append({"name": f"job{i}", "n": i})
            self.assertEqual(s.wait(0, 20), 5)
            done = []

            def work(entries):
                for e in entries:
                    c.execute(f"INSERT INTO {t}_done VALUES ($1, $2)", [e["seq"], e["name"]])
                    done.append(e["seq"])

            self.assertEqual(s.process("workers", work, limit=3), 3)
            self.assertEqual(s.process("workers", work, limit=3), 2)
            self.assertEqual(s.process("workers", work, limit=3, timeout_ms=20), 0)
            self.assertEqual(done, [1, 2, 3, 4, 5])
            self.assertEqual(s.position("workers"), 5)
            # The work failing: all rolled back, the error raised.
            s.append({"name": "bad"})

            def failing(entries):
                c.execute(f"INSERT INTO {t}_done VALUES (99, 'x')")
                raise RuntimeError("the work failed")

            with self.assertRaises(RuntimeError):
                s.process("workers", failing)
            self.assertFalse(c.in_transaction)
            self.assertEqual(s.position("workers"), 5)
            self.assertEqual(c.execute(f"SELECT count(*) FROM {t}_done").rows, [(5,)])
            # consume in the caller's transaction; another group apart.
            c.execute("BEGIN")
            self.assertEqual([e["n"] for e in s.consume("audit", 2)], [0, 1])
            c.execute("ROLLBACK")
            self.assertEqual(s.position("audit"), 0)
            with self.assertRaises(nucleus.ProgrammingError) as e:
                c.wait_stream("py_nosuch", 0, 10)
            self.assertEqual(e.exception.code, "42P01")

    @server_only
    def test_stream_wait_wakes(self):
        import threading
        import time

        t = table()
        with connect() as c:
            c.execute(f"CREATE STREAM {t} (n INT)")
            got = {}

            def waiter():
                with connect() as w:
                    began = time.monotonic()
                    got["n"] = w.wait_stream(t, 0, 20000)
                    got["took"] = time.monotonic() - began

            th = threading.Thread(target=waiter)
            th.start()
            time.sleep(0.05)
            c.stream_of(t).append({"n": 1})
            th.join()
            self.assertEqual(got["n"], 1)
            self.assertLess(got["took"], 10)

    def test_transactions(self):
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY)")
            with c.transaction():
                c.execute(f"INSERT INTO {t} VALUES (1)")
                self.assertTrue(c.in_transaction)
            with self.assertRaises(RuntimeError):
                with c.transaction():
                    c.execute(f"INSERT INTO {t} VALUES (2)")
                    raise RuntimeError("roll back")
            self.assertFalse(c.in_transaction)
            self.assertEqual(c.execute(f"SELECT id FROM {t}").rows, [(1,)])
            c.execute("BEGIN")
            with self.assertRaises(nucleus.DataError):
                c.execute("SELECT 1 / 0")
            self.assertEqual(c.status, 2)
            c.rollback()
            self.assertEqual(c.status, 0)

    def test_cursor(self):
        t = table()
        with connect() as c:
            cur = c.cursor()
            cur.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, name TEXT)")
            cur.executemany(f"INSERT INTO {t} VALUES ($1, $2)", [(1, "a"), (2, "b")])
            self.assertEqual(cur.rowcount, 2)
            cur.execute(f"SELECT id, name FROM {t} ORDER BY id")
            self.assertEqual(cur.description[1][0], "name")
            self.assertEqual(cur.fetchone(), (1, "a"))
            self.assertEqual(cur.fetchall(), [(2, "b")])

    def test_pipeline(self):
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (k INT PRIMARY KEY, v TEXT)")
            r = c.pipeline([(f"INSERT INTO {t} VALUES ($1, $2)", [i, f"v{i}"]) for i in range(3000)])
            self.assertEqual(len(r), 3000)
            self.assertTrue(all(x.count == 1 for x in r))
            reads = [(f"SELECT v FROM {t} WHERE k = $1", [i]) for i in reversed(range(3000))]
            reads.insert(10, "SELECT * FROM nosuch")
            reads.insert(20, "")
            reads.insert(30, "SELECT 1; SELECT 2")
            r = c.pipeline(reads)
            self.assertEqual(len(r), 3003)
            self.assertIsInstance(r[10], nucleus.ProgrammingError)
            self.assertEqual(r[10].code, "42P01")
            self.assertEqual(r[20].command, "")
            self.assertEqual(r[30].rows, [(2,)])
            values = [x.rows[0][0] for i, x in enumerate(r) if i not in (10, 20, 30)]
            self.assertEqual(values, [f"v{i}" for i in reversed(range(3000))])
            r = c.pipeline(["BEGIN", f"INSERT INTO {t} VALUES (5000, 'x')", "SELECT 1 / 0",
                            f"INSERT INTO {t} VALUES (5001, 'y')", "ROLLBACK", f"SELECT count(*) FROM {t}"])
            self.assertEqual((r[2].code, r[3].code), ("22012", "25P02"))
            self.assertEqual(r[5].rows, [(3000,)])
            self.assertEqual(c.status, 0)
            self.assertEqual(c.execute("SELECT 7").rows, [(7,)])

    def test_execute_many_all_or_none(self):
        t = table()
        with connect() as c:
            c.execute(f"CREATE TABLE {t} (k INT PRIMARY KEY, v TEXT)")
            sql = f"INSERT INTO {t} VALUES ($1, $2)"
            self.assertEqual(c.execute_many(sql, ([i, "x"] for i in range(5000))), 5000)
            self.assertEqual(c.status, 0)
            count = lambda: c.execute(f"SELECT count(*) FROM {t}").rows[0][0]  # noqa: E731
            self.assertEqual(count(), 5000)
            # A duplicate key in the middle: none of them stays.
            keys = list(range(5000, 6000)) + [10] + list(range(6000, 7000))
            with self.assertRaises(nucleus.IntegrityError):
                c.execute_many(sql, [[k, "y"] for k in keys])
            self.assertEqual((c.status, count()), (0, 5000))
            self.assertEqual(c.execute_many(sql, []), 0)
            # Inside a block: in it, and a failure fails the block.
            c.execute("BEGIN")
            self.assertEqual(c.execute_many(sql, [[k, "y"] for k in keys[:1000]]), 1000)
            self.assertEqual(c.status, 1)
            with self.assertRaises(nucleus.IntegrityError):
                c.execute_many(sql, [[10, "z"]])
            self.assertEqual(c.status, 2)
            c.rollback()
            self.assertEqual(count(), 5000)

    def test_stream(self):
        with connect() as c:
            big = "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b"
            # Ten billion rows: only what is read is produced.
            with c.stream(big, fetch=500) as s:
                self.assertEqual([col.name for col in s.columns], ["a", "b"])
                for i, row in enumerate(s):
                    if i == 1200:
                        break
            self.assertEqual(s.count, 1500)
            self.assertEqual(c.execute("SELECT 1").rows, [(1,)])
            s = c.stream("SELECT i FROM generate_series(1, 2500) i", fetch=100)
            self.assertEqual(sum(1 for _ in s), 2500)
            self.assertEqual((s.command, s.count), ("SELECT", 2500))
            # An error before the first row raises at once; after rows,
            # from the iteration.
            with self.assertRaises(nucleus.ProgrammingError):
                c.stream("SELECT nope")
            got = []
            with self.assertRaises(nucleus.DataError) as e:
                for row in c.stream("SELECT 1 / (300 - i) FROM generate_series(1, 400) i", fetch=64):
                    got.append(row)
            self.assertEqual(e.exception.code, "22012")
            self.assertEqual(len(got), 299)
            # A stream left unread is closed by the next statement, and
            # read after that it raises (not an end that looks like its
            # last row); a DB-API cursor reads lazily.
            unread = c.stream(big)
            self.assertEqual(c.execute("SELECT 2").rows, [(2,)])
            with self.assertRaisesRegex(nucleus.InterfaceError, "another statement"):
                next(unread)
            # Cursors stay independent: what one has not fetched is read
            # in when another statement runs, its rows all there after.
            one, two = c.cursor(), c.cursor()
            one.itersize = 10
            one.execute("SELECT i FROM generate_series(1, 250) i")
            self.assertEqual(len(one.fetchmany(5)), 5)
            two.execute("SELECT 7")
            self.assertEqual(two.fetchall(), [(7,)])
            self.assertEqual(c.execute("SELECT 8").rows, [(8,)])
            self.assertEqual([r[0] for r in one.fetchall()], list(range(6, 251)))
            self.assertEqual(one.rowcount, 250)
            # An error met while read in is raised where the cursor
            # reaches it, after its rows.
            one.execute("SELECT 1 / (200 - i) FROM generate_series(1, 300) i")
            one.fetchmany(3)
            c.execute("SELECT 9")
            with self.assertRaises(nucleus.DataError):
                one.fetchall()
            cur = c.cursor()
            cur.itersize = 10
            cur.execute("SELECT i FROM generate_series(1, 25) i")
            self.assertEqual(cur.rowcount, -1)
            self.assertEqual(len(cur.fetchmany(12)), 12)
            self.assertEqual(len(cur.fetchall()), 13)
            self.assertEqual(cur.rowcount, 25)
            with self.assertRaises(nucleus.ProgrammingError):
                c.stream("SELECT 1; SELECT 2")
            self.assertEqual(c.status, 0)

    def _columnar_table(self, c):
        t = table()
        c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, b BOOLEAN, s SMALLINT, big BIGINT, r REAL, f FLOAT, "
                  "n NUMERIC(10, 2), tx TEXT, ch CHAR(3), bt BYTEA, d DATE, tm TIME, ts TIMESTAMP, tz TIMESTAMPTZ, "
                  "iv INTERVAL, u UUID, ip INET, net CIDR, arr INT[])")
        c.execute(f"INSERT INTO {t} SELECT i, i % 2 = 0, i::smallint, i * 1000000000000, i / 4.0, i / 8.0, i / 3.0, "
                  "'v' || i, 'c' || (i % 10), decode('ff00', 'hex'), DATE '2024-01-01' + i, "
                  "TIME '12:00' + i * INTERVAL '1 second', TIMESTAMP '2024-01-01' + i * INTERVAL '1 hour', "
                  "TIMESTAMPTZ '2024-01-01 00:00Z' + i * INTERVAL '1 minute', i * INTERVAL '1 day', "
                  "gen_random_uuid(), '10.0.0.1'::inet, '10.0.0.0/8'::cidr, ARRAY[i, NULL] "
                  "FROM generate_series(1, 300) i")
        c.execute(f"UPDATE {t} SET b = NULL, s = NULL, big = NULL, r = NULL, f = NULL, n = NULL, tx = NULL, "
                  "ch = NULL, bt = NULL, d = NULL, tm = NULL, ts = NULL, tz = NULL, iv = NULL, u = NULL, "
                  "ip = NULL, net = NULL, arr = NULL WHERE id % 3 = 0")
        return t

    def test_columnar(self):
        with connect() as c:
            t = self._columnar_table(c)
            sql = f"SELECT * FROM {t} ORDER BY id"
            want = c.execute(sql).rows
            got, sizes = [], []
            with c.batches(sql, rows=128) as bs:
                for b in bs:
                    sizes.append(len(b))
                    got += b.rows()
            self.assertEqual(sizes, [128, 128, 44])
            self.assertEqual(bs.count, 300)
            self.assertEqual(got, want)
            # An empty result has no batch; an error after batches raises.
            self.assertEqual(list(c.batches(f"SELECT * FROM {t} WHERE false")), [])
            n = 0
            with self.assertRaises(nucleus.DataError):
                for b in c.batches("SELECT 1 / (250 - i) FROM generate_series(1, 400) i", rows=100):
                    n += len(b)
            self.assertEqual(n, 249)

    def test_text_columns(self):
        # Text cut from one decoded buffer: ASCII, other letters, NULLs.
        with connect() as c:
            sql = ("SELECT CASE WHEN i % 3 = 0 THEN NULL WHEN i % 3 = 1 THEN 'a' || i "
                   "ELSE 'árvíz' || i END FROM generate_series(1, 50) i")
            want = [r[0] for r in c.stream(sql)]
            got = [v for b in c.batches(sql, rows=7) for v in b.column(0).to_list()]
            self.assertEqual(got, want)
            ascii_sql = "SELECT 'x' || i FROM generate_series(1, 9) i"
            self.assertEqual([v for b in c.batches(ascii_sql) for v in b.column(0).to_list()],
                             [f"x{i}" for i in range(1, 10)])

    @unittest.skipUnless(_has("numpy"), "numpy is not installed")
    def test_numpy(self):
        import numpy as np
        with connect() as c:
            t = self._columnar_table(c)
            b = next(iter(c.batches(f"SELECT id, f, d, ts, tm, iv, tx FROM {t} ORDER BY id")))
            ids = b.column("id").to_numpy()
            # Read in place: the array is a view of the batch.
            self.assertFalse(ids.flags.owndata)
            self.assertEqual(ids.dtype, np.int32)
            self.assertEqual(ids[:3].tolist(), [1, 2, 3])
            f = b.column("f").to_numpy()
            self.assertTrue(np.ma.is_masked(f[2]))
            self.assertEqual(float(f[3]), 0.5)
            self.assertEqual(str(b.column("d").to_numpy()[0]), "2024-01-02")
            self.assertEqual(str(b.column("ts").to_numpy()[0]), "2024-01-01T01:00:00.000000")
            self.assertEqual(int(b.column("tm").to_numpy()[0] / np.timedelta64(1, "s")), 12 * 3600 + 1)
            self.assertEqual(int(b.column("iv").to_numpy()[0]["days"]), 1)
            self.assertEqual(b.column("tx").to_numpy()[0], "v1")
            self.assertIsNone(b.column("tx").to_numpy()[2])
            cols = c.numpy(f"SELECT id, big FROM {t} ORDER BY id")
            self.assertEqual(len(cols["id"]), 300)
            self.assertEqual(int(cols["big"].sum()), sum(i * 10**12 for i in range(1, 301) if i % 3))

    @unittest.skipUnless(_has("pyarrow"), "pyarrow is not installed")
    def test_arrow(self):
        import datetime as dt
        with connect() as c:
            t = self._columnar_table(c)
            sql = f"SELECT * FROM {t} ORDER BY id"
            want = c.execute(sql).rows
            tab = c.arrow(sql)
            self.assertEqual(tab.num_rows, 300)
            self.assertEqual(str(tab.schema.field("tx").type), "string")
            self.assertEqual(str(tab.schema.field("tz").type), "timestamp[us, tz=UTC]")
            got = tab.to_pylist()
            for w, g in zip(want, got):
                self.assertEqual(g["id"], w[0])
                self.assertEqual(g["big"], w[3])
                self.assertEqual(g["n"], w[6])
                self.assertEqual(g["tx"], w[7])
                self.assertEqual(g["d"], w[10])
                self.assertEqual(g["ts"], w[12])
                self.assertEqual(g["tz"], w[13])
                self.assertEqual(g["tm"], w[11])
                self.assertEqual(g["arr"], w[18])
            self.assertEqual(got[0]["iv"].days, 1)
            self.assertEqual(c.arrow(f"SELECT id FROM {t} WHERE false").num_rows, 0)
            if _has("pandas"):
                df = c.pandas(sql)
                self.assertEqual(df.shape, (300, 19))
                self.assertEqual(df["id"].iloc[0], 1)
            if _has("polars"):
                pl = c.polars(f"SELECT id, tx FROM {t} ORDER BY id")
                self.assertEqual(pl.shape, (300, 2))
                self.assertEqual(pl["tx"][0], "v1")
            self.assertIsInstance(got[0]["d"], dt.date)

    def test_copy_and_load(self):
        import datetime as dt
        with connect() as c:
            t = table()
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, name TEXT DEFAULT 'none', score FLOAT, "
                      "born DATE, at TIMESTAMPTZ, n NUMERIC(8, 2), ok BOOLEAN, u UUID, tags TEXT[])")
            self.assertEqual(c.copy(f"COPY {t} (id, name) FROM STDIN", "1\tann\n2\t\\N\n"), 2)
            self.assertEqual(c.copy(f"COPY {t} (id, score) FROM STDIN WITH (FORMAT csv, HEADER)",
                                    iter([b"id,score\n3,", b"1.5\n"])), 1)
            with self.assertRaises(nucleus.IntegrityError) as e:
                c.copy(f"COPY {t} (id) FROM STDIN", b"9\n1\n")
            self.assertIn("line 2", str(e.exception))
            # Rows, as columnar batches.
            u = uuid.uuid4()
            n = c.load(t, [(10, "x", 0.5, dt.date(2024, 1, 2), dt.datetime(2024, 1, 2, 3, 4, tzinfo=dt.timezone.utc),
                            decimal.Decimal("1.25"), True, u, ["a", None]),
                           (11, None, None, None, None, None, None, None, None)])
            self.assertEqual(n, 2)
            got = c.execute(f"SELECT name, score, born, at, n, ok, u, tags FROM {t} WHERE id = 10").rows[0]
            self.assertEqual(got, ("x", 0.5, dt.date(2024, 1, 2), dt.datetime(2024, 1, 2, 3, 4, tzinfo=dt.timezone.utc),
                                   decimal.Decimal("1.25"), True, u, ["a", None]))
            # A dict of lists, some columns only (the rest default).
            self.assertEqual(c.load(t, {"id": [20, 21], "score": [1, 2]}), 2)
            self.assertEqual(c.execute(f"SELECT name, score FROM {t} WHERE id = 21").rows, [("none", 2.0)])
            with self.assertRaises(nucleus.DataError):
                c.load(t, {"id": [30], "born": ["not a date"]})
            self.assertEqual(c.execute(f"SELECT count(*) FROM {t} WHERE id = 30").rows, [(0,)])
            # A COPY without data, through a plain query, is refused.
            with self.assertRaises(nucleus.OperationalError):
                c.execute(f"COPY {t} FROM STDIN")
            self.assertEqual(c.execute("SELECT 1").rows, [(1,)])

    @unittest.skipUnless(_has("numpy") and _has("pandas"), "numpy and pandas are not installed")
    def test_load_dataframes(self):
        import numpy as np
        import pandas as pd
        with connect() as c:
            t = table()
            c.execute(f"CREATE TABLE {t} (id BIGINT PRIMARY KEY, small SMALLINT, x FLOAT, r REAL, d DATE, "
                      "ts TIMESTAMP, tz TIMESTAMPTZ, label TEXT, flag BOOLEAN)")
            n = 200_000
            ids = np.arange(n, dtype=np.int64)
            df = pd.DataFrame({
                "id": ids,
                "small": (ids % 1000).astype(np.int16),
                "x": ids * 0.5,
                "r": (ids % 7).astype(np.float32),
                "d": pd.Timestamp("2024-01-01") + pd.to_timedelta(ids % 365, unit="D"),
                "ts": pd.Timestamp("2024-01-01") + pd.to_timedelta(ids, unit="s"),
                "tz": pd.Timestamp("2024-01-01", tz="Europe/Budapest") + pd.to_timedelta(ids, unit="m"),
                "label": ["l" + str(i % 10) for i in range(n)],
                "flag": ids % 2 == 0,
            })
            df.loc[3, "x"] = np.nan          # pandas' missing value: NULL
            df["small"] = df["small"].astype("Int16")
            df.loc[4, "small"] = pd.NA
            self.assertEqual(c.load(t, df), n)
            back = c.pandas(f"SELECT * FROM {t} ORDER BY id")
            self.assertEqual(len(back), n)
            self.assertTrue(pd.isna(back["x"][3]) and pd.isna(back["small"][4]))
            self.assertEqual(int(back["small"][1999]), 999)
            self.assertEqual(float(back["x"][10]), 5.0)
            self.assertEqual(str(back["d"][1].date() if hasattr(back["d"][1], "date") else back["d"][1]), "2024-01-02")
            self.assertEqual(str(pd.Timestamp(back["ts"][61])), "2024-01-01 00:01:01")
            # 2024-01-01 00:00 in Budapest is 2023-12-31 23:00 UTC.
            self.assertEqual(pd.Timestamp(back["tz"][0]).tz_convert("UTC").strftime("%Y-%m-%d %H:%M"), "2023-12-31 23:00")
            self.assertEqual(back["label"][12], "l2")
            self.assertEqual(bool(back["flag"][2]), True)
            # numpy arrays (a masked one for NULLs) in a dict.
            t2 = table()
            c.execute(f"CREATE TABLE {t2} (id INT, v FLOAT)")
            v = np.ma.masked_array(np.arange(5, dtype=float), mask=[0, 1, 0, 0, 0])
            self.assertEqual(c.load(t2, {"id": np.arange(5, dtype=np.int32), "v": v}), 5)
            self.assertEqual(c.execute(f"SELECT count(v), sum(v) FROM {t2}").rows, [(4, 9.0)])
            with self.assertRaises(nucleus.DataError):
                c.load(t2, {"id": np.array([2**40]), "v": np.array([1.0])})
            if _has("pyarrow"):
                import pyarrow as pa
                self.assertEqual(c.load(t2, pa.table({"id": pa.array([7, None], pa.int32()), "v": [1.5, 2.5]})), 2)
                self.assertEqual(c.execute(f"SELECT count(*), count(id) FROM {t2} WHERE v > 1").rows, [(5, 4)])

    @unittest.skipUnless(_has("numpy"), "numpy is not installed")
    def test_load_vectors(self):
        # Vectors as a 2-D array, a list of arrays (both a block a batch),
        # and lists with a NULL, another dimension or plain floats (a value
        # at a time): what is read back is what was loaded.
        import numpy as np
        with connect() as c:
            t = table()
            c.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, v vector)")
            rng = np.random.default_rng(3)
            block = rng.standard_normal((70_000, 8)).astype(np.float32)
            block[5, 2] = -0.0
            self.assertEqual(c.load(t, {"id": np.arange(70_000, dtype=np.int32), "v": block}), 70_000)
            listed = [rng.standard_normal(8).astype(np.float32) for _ in range(100)]
            ids = np.arange(100_000, 100_100, dtype=np.int32)
            self.assertEqual(c.load(t, {"id": ids, "v": listed}), 100)
            mixed = [np.ones(3, dtype=np.float32), None, np.array([1.5, 2.5], dtype=np.float32)]
            self.assertEqual(c.load(t, {"id": [200_000, 200_001, 200_002], "v": mixed}), 3)
            back = c.numpy(f"SELECT id, v FROM {t} WHERE id < 70000 ORDER BY id")
            got = np.stack([np.asarray(x, dtype=np.float32) for x in back["v"]])
            self.assertTrue(np.array_equal(got, block))
            self.assertEqual(c.execute(f"SELECT v FROM {t} WHERE id = 100007").rows[0][0].tolist(),
                             listed[7].tolist())
            self.assertEqual(c.execute(f"SELECT id FROM {t} WHERE id >= 200000 AND v IS NULL").rows,
                             [(200_001,)])
            self.assertEqual(c.execute(f"SELECT vector_dims(v) FROM {t} WHERE id = 200002").rows, [(2,)])
            with self.assertRaises(nucleus.DataError):
                c.load(t, {"id": [300_000], "v": [np.array([np.nan], dtype=np.float32)]})

    @server_only
    def test_authentication(self):
        with self.assertRaises(nucleus.OperationalError) as e:
            connect(password="wrong")
        self.assertEqual(e.exception.code, "28P01")

    @unittest.skipUnless(os.environ.get("NUCLEUS_IMPOSTOR"), "no impostor (scripts/fake-server.py)")
    @server_only
    def test_impostor(self):
        with self.assertRaisesRegex(nucleus.Error, "could not prove"):
            nucleus.connect(host="127.0.0.1", port=int(os.environ["NUCLEUS_IMPOSTOR"]), password="nucleus")

    @unittest.skipUnless(os.environ.get("NUCLEUS_LDAP_USER"), "the server has no directory")
    @server_only
    def test_directory(self):
        user, pw = os.environ["NUCLEUS_LDAP_USER"], os.environ["NUCLEUS_LDAP_PASSWORD"]
        ca = os.environ["NUCLEUS_TLS_CA"]
        with connect(user=user, password=pw, tls_ca=ca) as c:
            self.assertEqual(c.execute("SELECT current_user").rows, [(user,)])
        with self.assertRaises(nucleus.OperationalError):
            connect(user=user, password="wrong", tls_ca=ca)
        # Not without TLS.
        with self.assertRaises(nucleus.Error):
            connect(user=user, password=pw)

    @unittest.skipUnless(os.environ.get("NUCLEUS_TOKEN"), "the server has no issuer")
    @server_only
    def test_token(self):
        with connect(user="", password=None, token=os.environ["NUCLEUS_TOKEN"]) as c:
            got = c.execute("SELECT current_user, current_setting('nucleus.claims.tenant')").rows
            self.assertEqual(got, [("drivers_oidc", "acme")])
        with self.assertRaises(nucleus.OperationalError) as e:
            connect(token="not.a.token")
        self.assertEqual(e.exception.code, "28000")

    @unittest.skipUnless(os.environ.get("NUCLEUS_SOCKET"), "the server has no socket")
    @server_only
    def test_unix_socket(self):
        path = os.environ["NUCLEUS_SOCKET"]
        with nucleus.connect(path) as c:
            self.assertEqual(c.execute("SELECT 'by the socket'").rows, [("by the socket",)])
        with self.assertRaises(nucleus.InterfaceError):
            nucleus.connect(path, tls=True)

    @unittest.skipUnless(os.environ.get("NUCLEUS_TLS_CA"), "the server has no TLS")
    @server_only
    def test_tls(self):
        ca = os.environ["NUCLEUS_TLS_CA"]
        with connect(tls_ca=ca) as c:
            self.assertEqual(c.execute("SELECT 'over tls'").rows, [("over tls",)])
        with connect(tls=True, tls_verify=False) as c:
            self.assertEqual(c.execute("SELECT 1").rows, [(1,)])
        # The test CA is not among the system's.
        with self.assertRaises(nucleus.OperationalError):
            connect(tls=True)
        # A client certificate naming the user stands in for its password.
        cert, key = os.environ.get("NUCLEUS_TLS_CERT"), os.environ.get("NUCLEUS_TLS_KEY")
        if cert:
            with connect(tls_ca=ca, tls_cert=cert, tls_key=key, password="wrong") as c:
                self.assertEqual(c.execute("SELECT current_user").rows, [("nucleus",)])



def _has_embedded():
    try:
        nucleus.open(":memory:").close()
        return True
    except Exception:
        return False


class Encryption(unittest.TestCase):
    @unittest.skipUnless(_has_embedded(), "no embedded library")
    def test_a_database_under_a_key(self):
        key, other = bytes(range(32)), b"\x07" * 32
        with tempfile.TemporaryDirectory() as tmp:
            sealed, plain = os.path.join(tmp, "sealed"), os.path.join(tmp, "plain")

            def refused(code, path, k):
                with self.assertRaises(nucleus.OperationalError) as e:
                    nucleus.open(path, encryption_key=k)
                self.assertEqual(e.exception.code, code, e.exception)

            def found(path):
                n = 0
                for at, _, names in os.walk(path):
                    for name in names:
                        try:
                            with open(os.path.join(at, name), "rb") as f:
                                n += f.read().count(b"SECRETWORD")
                        except PermissionError:
                            pass  # (The lock, on Windows.)
                return n

            with nucleus.open(sealed, encryption_key=key) as c:
                c.execute("CREATE TABLE t (v text)")
                c.execute("INSERT INTO t VALUES ('SECRETWORD')")
                refused("28000", sealed, None)
                refused("28P01", sealed, other)
                with self.assertRaises(nucleus.Error) as e:
                    c.execute(f"BACKUP TO '{tmp}/backup'")
                self.assertEqual(e.exception.code, "55000")
                nucleus.set_backup_key(other)
                try:
                    c.execute(f"BACKUP TO '{tmp}/backup'")
                finally:
                    nucleus.set_backup_key(None)
            self.assertEqual(found(sealed) + found(os.path.join(tmp, "backup")), 0)
            refused("28000", sealed, None)
            refused("28P01", sealed, other)
            with nucleus.connect(f"file:{sealed}", encryption_key=bytearray(key)) as c:
                self.assertEqual(c.execute("SELECT v FROM t").rows, [("SECRETWORD",)])
            with nucleus.open(plain) as c:
                c.execute("CREATE TABLE t AS SELECT 'SECRETWORD' AS v")
            self.assertGreater(found(plain), 0)
            refused("55000", plain, key)
            refused(None, sealed, b"short")
            with self.assertRaises(TypeError):
                nucleus.open(sealed, encryption_key=32)
            with self.assertRaises(nucleus.InterfaceError):
                nucleus.connect("nucleus://127.0.0.1:1", encryption_key=key)


class Sync(unittest.TestCase):
    @unittest.skipUnless(_has_embedded(), "no embedded library")
    def test_a_device_in_the_process_syncs_with_the_server(self):
        t = table()
        with connect() as server, nucleus.open(":memory:") as device:
            server.execute(f"CREATE TABLE {t} (id int PRIMARY KEY, title text, done bool)")
            server.execute(f"INSERT INTO {t} VALUES (1, 'milk', false), (2, 'eggs', false)")
            device.execute(f"SYNC SHAPE s AS SELECT * FROM {t}")
            device.sync(server)
            self.assertEqual(device.query(f"SELECT * FROM {t} ORDER BY id")[-1].rows,
                             [(1, "milk", False), (2, "eggs", False)])
            # Offline writes on both sides; a write the server refuses.
            device.execute(f"UPDATE {t} SET done = true WHERE id = 1")
            device.execute(f"UPDATE {t} SET title = 'mine' WHERE id = 2")
            server.execute(f"UPDATE {t} SET title = 'theirs' WHERE id = 2")
            self.assertEqual(device.sync_pending(), 2)
            self.assertTrue(device.sync_settle(server))
            want = [(1, "milk", True), (2, "theirs", False)]
            self.assertEqual(server.query(f"SELECT * FROM {t} ORDER BY id")[-1].rows, want)
            self.assertEqual(device.query(f"SELECT * FROM {t} ORDER BY id")[-1].rows, want)
            self.assertEqual(device.query("SELECT code FROM nc_sync_refused")[-1].rows, [("23N01",)])

    @unittest.skipUnless(_has_embedded(), "no embedded library")
    def test_one_round_takes_a_copy_in_parts(self):
        t = table()
        with connect() as server, nucleus.open(":memory:") as device:
            server.execute(f"CREATE TABLE {t} (id int PRIMARY KEY)")
            server.execute(f"INSERT INTO {t} SELECT g FROM generate_series(1, 20) g")
            # (Parts of a few rows, for tests: else a shape past 100,000 is.)
            server.execute("SET sync_changes = 'parts'")
            device.execute(f"SYNC SHAPE s AS SELECT * FROM {t}")
            device.sync(server)
            self.assertEqual(device.query(f"SELECT count(*), max(id) FROM {t}")[-1].rows, [(20, 20)])
            self.assertEqual(device.query("SELECT whole FROM nc_catalog.sync_shapes")[-1].rows, [(True,)])


@server_only
class Targets(unittest.TestCase):
    """Targets against the one server (a primary)."""

    def test_a_target_settles_or_refuses(self):
        with self.assertRaises(nucleus.OperationalError) as e:
            connect(target="replica")
        self.assertIn("is a primary", str(e.exception))
        with connect(target="prefer-replica") as c:
            self.assertEqual(c.role, nucleus.ROLE_PRIMARY)
        with connect(target="any") as c:
            self.assertEqual(c.execute("SELECT 1").rows, [(1,)])
        with self.assertRaises(nucleus.Error) as e:
            connect(target="neither")
        self.assertEqual(e.exception.code, "22023")

    def test_a_rollback_is_told_apart(self):
        for yes in ("ROLLBACK", "  rollback;", "Abort", "\nROLLBACK WORK"):
            self.assertTrue(nucleus._is_rollback(yes), yes)
        for no in ("INSERT INTO t VALUES (1)", "rollbacks", "COMMIT", "", "SELECT 'rollback'"):
            self.assertFalse(nucleus._is_rollback(no), no)

    def test_a_connection_string_names_several_servers(self):
        self.assertEqual(
            nucleus._target("nucleus://u:p@a:1,b:2,[::1]:3/db?target=replica&load_balance=random"),
            ("net", {"host": "a", "port": 1, "hosts": "b:2,[::1]:3", "user": "u",
                     "password": "p", "database": "db", "target": "replica",
                     "load_balance": True}))


CLUSTER = os.environ.get("NUCLEUS_CLUSTER")


@unittest.skipUnless(CLUSTER, "no cluster (scripts/cluster-tests.sh)")
class Cluster(unittest.TestCase):
    """A primary and two replicas (scripts/cluster-tests.sh): the target
    settled on whatever the order, one's writes read on a replica by the
    commit token, the new primary found after the primary is killed, and a
    transaction block the kill cut off not continued there."""

    def test_a_failover(self):
        import signal
        servers = CLUSTER.split(",")
        primary_port = nucleus._server(servers[0])[1]
        url = "nucleus://nucleus:nucleus@" + ",".join(reversed(servers)) + "/nucleus"
        # The reader from the primary: passed by.
        forwards = "nucleus://nucleus:nucleus@" + CLUSTER + "/nucleus?target=replica"
        with nucleus.connect(url) as writer, nucleus.connect(forwards) as reader, \
                nucleus.connect(url) as txn, nucleus.connect(url) as undo:
            self.assertEqual(writer.server_port, primary_port)
            self.assertEqual(writer.role, nucleus.ROLE_PRIMARY)
            self.assertEqual(reader.role, nucleus.ROLE_REPLICA)
            t = table()
            writer.execute(f"CREATE TABLE {t} (id bigint PRIMARY KEY)")
            writer.execute(f"INSERT INTO {t} VALUES (1)")
            token = writer.last_commit
            self.assertGreater(token, 0)
            self.assertTrue(reader.wait_commit(token, 5000))
            self.assertEqual(reader.execute(f"SELECT count(*) FROM {t}").rows, [(1,)])
            had = reader.last_commit
            reader.reconnect()
            self.assertEqual(reader.last_commit, had, "the token outlives the session")
            txn.execute("BEGIN")
            undo.execute("BEGIN")
            txn.execute(f"INSERT INTO {t} VALUES (100)")
            token = writer.last_commit
            os.kill(int(os.environ["NUCLEUS_CLUSTER_PRIMARY_PID"]), signal.SIGKILL)
            ok = False
            for i in range(2, 5):
                try:
                    writer.execute(f"INSERT INTO {t} VALUES ({i})")
                    ok = True
                    break
                except nucleus.OperationalError as e:
                    print("after the kill:", e)
            self.assertTrue(ok)
            self.assertNotEqual(writer.server_port, primary_port)
            self.assertEqual(writer.role, nucleus.ROLE_PRIMARY)
            self.assertGreater(writer.last_commit, token)
            # The transaction block went with its connection: the statement
            # that finds it gone fails, the next is refused (not run alone
            # on the new primary), the one after runs there.
            for i, code in ((101, "08006"), (102, "08007")):
                with self.assertRaises(nucleus.OperationalError) as e:
                    txn.execute(f"INSERT INTO {t} VALUES ({i})")
                self.assertEqual(e.exception.code, code)
            txn.execute(f"INSERT INTO {t} VALUES (103)")
            self.assertEqual(txn.server_port, writer.server_port)
            # A ROLLBACK passes.
            with self.assertRaises(nucleus.OperationalError) as e:
                undo.execute(f"INSERT INTO {t} VALUES (104)")
            self.assertEqual(e.exception.code, "08006")
            undo.execute(" rollback")
            self.assertEqual(writer.execute(f"SELECT count(*) FROM {t} WHERE id >= 100").rows, [(1,)])
            # The new primary alone: the last replica killed, it loses its
            # lease and refuses writes (25006). A statement refused so runs
            # again on the primary looked for anew — there is none, so
            # after the failover timeout the error says that.
            pids = os.environ["NUCLEUS_CLUSTER_PIDS"].split(",")
            other = next(n for n in (1, 2) if nucleus._server(servers[n])[1] != writer.server_port)
            with nucleus.connect(url + "?failover_timeout=1.5") as lone:
                self.assertEqual(lone.server_port, writer.server_port)
                os.kill(int(pids[other]), signal.SIGKILL)
                code = None
                for i in range(100):
                    try:
                        lone.execute(f"INSERT INTO {t} VALUES ({1000 + i})")
                    except nucleus.Error as e:
                        code = e.code
                        print("alone:", e)
                        break
                    time.sleep(0.1)
                self.assertIsNotNone(code)
                self.assertNotEqual(code, "25006")


if __name__ == "__main__":
    unittest.main()
