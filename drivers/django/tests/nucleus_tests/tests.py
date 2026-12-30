# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""NucleusCache and NucleusTaskBackend (django_nucleus.cache, .tasks,
.worker) — on the database the settings name."""

import datetime
import os
import tempfile
import threading
import time
import unittest

from django.core.cache import caches
from django.core.exceptions import ImproperlyConfigured
from django.core.management import call_command
from django.db import DatabaseError, connection, connections, transaction
from django.db.utils import ConnectionHandler, OperationalError
from django.tasks import task_backends
from django.tasks.base import TaskResultStatus
from django.tasks.exceptions import TaskResultDoesNotExist
from django.test import TransactionTestCase
from django.utils import timezone

from django_nucleus.embedded import close_embedded_database
from django_nucleus.tasks import LeaseExpired
from django_nucleus.worker import Worker

from . import tasks

MISSING = object()


def run(sql, params=()):
    with connection.cursor() as c:
        c.execute(sql, params)
        return c.fetchall() if c.description else []


def effects():
    return [r[0] for r in run("SELECT name FROM effects ORDER BY name")]


class CacheTests(TransactionTestCase):
    def setUp(self):
        self.cache = caches["default"]
        self.cache.clear()

    def test_set_get_and_a_default(self):
        c = self.cache
        self.assertIsNone(c.get("nothing"))
        self.assertIs(c.get("nothing", MISSING), MISSING)
        c.set("k", {"a": [1, 2], "b": b"\x00\xff"})
        self.assertEqual(c.get("k"), {"a": [1, 2], "b": b"\x00\xff"})
        c.set("k", "again")
        self.assertEqual(c.get("k"), "again")
        c.set("none", None)
        self.assertIsNone(c.get("none", MISSING))
        self.assertTrue(c.has_key("none"))

    def test_many(self):
        c = self.cache
        self.assertEqual(c.set_many({"a": 1, "b": 2, "c": 3}), [])
        self.assertEqual(c.get_many(["a", "b", "x"]), {"a": 1, "b": 2})
        c.delete_many(["a", "b"])
        self.assertEqual(c.get_many(["a", "b", "c"]), {"c": 3})
        self.assertEqual(c.get_many([]), {})

    def test_delete_says_whether_there_was_an_entry(self):
        c = self.cache
        c.set("k", 1)
        self.assertTrue(c.delete("k"))
        self.assertFalse(c.delete("k"))
        self.assertFalse(c.has_key("k"))

    def test_timeouts_are_the_servers(self):
        c = self.cache
        c.set("short", 1, timeout=1)
        c.set("forever", 2, timeout=None)
        c.set("gone", 3, timeout=0)
        self.assertEqual(c.get("short"), 1)
        self.assertIsNone(c.get("gone"))
        time.sleep(1.3)
        self.assertIsNone(c.get("short"))
        self.assertFalse(c.has_key("short"))
        self.assertEqual(c.get("forever"), 2)
        # Past its time, the row is still there until the expiry deletes it.
        self.assertEqual(run("SELECT count(*) FROM test_cache WHERE key LIKE %s", ["%short"])[0][0], 1)

    def test_add_takes_a_free_or_an_expired_key(self):
        c = self.cache
        self.assertTrue(c.add("k", 1))
        self.assertFalse(c.add("k", 2))
        self.assertEqual(c.get("k"), 1)
        c.set("brief", 1, timeout=0.5)
        time.sleep(0.8)
        self.assertTrue(c.add("brief", 2))
        self.assertEqual(c.get("brief"), 2)
        self.assertEqual(c.get_or_set("made", lambda: "lazy"), "lazy")
        self.assertEqual(c.get_or_set("made", lambda: "other"), "lazy")

    def test_touch(self):
        c = self.cache
        self.assertFalse(c.touch("none"))
        c.set("k", 1, timeout=1)
        self.assertTrue(c.touch("k", timeout=None))
        time.sleep(1.3)
        self.assertEqual(c.get("k"), 1)
        self.assertTrue(c.touch("k", timeout=0))
        self.assertIsNone(c.get("k"))

    def test_incr_and_decr(self):
        c = self.cache
        c.set("n", 10)
        self.assertEqual(c.incr("n"), 11)
        self.assertEqual(c.incr("n", 5), 16)
        self.assertEqual(c.decr("n", 6), 10)
        with self.assertRaises(ValueError):
            c.incr("none")

    def test_incr_is_atomic_across_connections(self):
        self.cache.set("count", 0)
        errors = []

        def bump():
            try:
                for _ in range(25):
                    caches["default"].incr("count")
            except Exception as e:  # pragma: no cover - reported below
                errors.append(e)
            finally:
                connections.close_all()

        threads = [threading.Thread(target=bump) for _ in range(4)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(60)
        self.assertEqual(errors, [])
        self.assertEqual(self.cache.get("count"), 100)

    def test_writes_of_the_same_keys_at_once_do_not_fail(self):
        """Writers of the same keys at once — set_many, delete_many, set,
        delete — conflict and are tried again, none failing (16 threads
        failed once in a while before)."""
        errors = []

        def write(k):
            try:
                c = caches["default"]
                for i in range(10):
                    c.set_many({f"w{j}": k for j in range(10)})
                    c.delete_many([f"w{j}" for j in range(0, 10, 2)])
                    c.set("w0", i)
                    c.delete("w1")
            except Exception as e:  # pragma: no cover - reported below
                errors.append(e)
            finally:
                connections.close_all()

        threads = [threading.Thread(target=write, args=(k,)) for k in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(120)
        self.assertEqual(errors, [])

    def test_writes_are_the_transactions(self):
        c = self.cache
        c.set("kept", 1)
        try:
            with transaction.atomic():
                c.set("new", 1)
                c.delete("kept")
                self.assertEqual(c.get("new"), 1)
                raise RuntimeError("rolled back")
        except RuntimeError:
            pass
        self.assertIsNone(c.get("new"))
        self.assertEqual(c.get("kept"), 1)

    def test_versions_and_clear(self):
        c = self.cache
        c.set("k", "v1", version=1)
        c.set("k", "v2", version=2)
        self.assertEqual(c.get("k", version=1), "v1")
        self.assertEqual(c.get("k", version=2), "v2")
        c.clear()
        self.assertIsNone(c.get("k", version=1))

    def test_an_lsm_table(self):
        c = caches["lsm"]
        c.clear()
        c.set("k", [1])
        self.assertEqual(c.get("k"), [1])
        (engine,) = run("SELECT engine FROM nc_catalog.tables WHERE name = 'test_cache_lsm'")[0]
        self.assertEqual(engine, "lsm")


class ViewIntrospectionTests(TransactionTestCase):
    def test_a_view_is_told_from_a_table(self):
        try:
            run("CREATE VIEW seen_view AS SELECT 1 AS id, 'x' AS name")
        except DatabaseError:
            self.skipTest("a server from before 0.5.0")
        try:
            with connection.cursor() as cursor:
                names = connection.introspection
                self.assertNotIn("seen_view", names.table_names(cursor))
                self.assertIn("seen_view", names.table_names(cursor, include_views=True))
                columns = names.get_table_description(cursor, "seen_view")
            self.assertEqual([c.name for c in columns], ["id", "name"])
        finally:
            run("DROP VIEW seen_view")


class TaskTests(TransactionTestCase):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        run("CREATE TABLE IF NOT EXISTS effects (name text)")

    def setUp(self):
        run("DELETE FROM effects")
        for b in ("default", "brief", "plain"):
            backend = task_backends[b]
            for q in backend.queues:
                run(f'DELETE FROM "{backend.queue_table(q)}"')
            run(f"DELETE FROM {backend.results}")

    def worker(self, backend="default", **kw):
        return Worker(backend, interval=0.05, **kw)

    def test_a_task_runs_once_and_keeps_its_result(self):
        r = tasks.add.enqueue(2, 3)
        self.assertEqual(r.status, TaskResultStatus.READY)
        self.assertIsNotNone(r.enqueued_at)
        self.assertEqual(self.worker().run(until_empty=True), 1)
        self.assertEqual(self.worker().run(until_empty=True), 0)
        r.refresh()
        self.assertEqual(r.status, TaskResultStatus.SUCCESSFUL)
        self.assertEqual(r.return_value, 5)
        self.assertEqual(r.attempts, 1)
        self.assertIsNotNone(r.finished_at)
        self.assertEqual(effects(), ["add 2 3"])
        again = tasks.add.get_result(r.id)
        self.assertEqual(again.args, [2, 3])
        self.assertEqual(again.return_value, 5)

    def test_a_task_enqueued_in_a_rolled_back_transaction_does_not_exist(self):
        try:
            with transaction.atomic():
                r = tasks.add.enqueue(1, 1)
                raise RuntimeError("rolled back")
        except RuntimeError:
            pass
        with self.assertRaises(TaskResultDoesNotExist):
            tasks.add.get_result(r.id)
        self.assertEqual(self.worker().run(until_empty=True), 0)

    def test_a_failing_task_is_failed_its_work_rolled_back(self):
        r = tasks.breaks.enqueue("thing")
        self.worker().run(until_empty=True)
        r.refresh()
        self.assertEqual(r.status, TaskResultStatus.FAILED)
        self.assertEqual(r.errors[0].exception_class, ValueError)
        self.assertIn("no thing", r.errors[0].traceback)
        self.assertEqual(effects(), [])
        with self.assertRaises(ValueError):
            r.return_value

    def test_without_atomic_the_work_stays(self):
        r = tasks.outside.enqueue("kept")
        self.worker("plain").run(until_empty=True)
        r.refresh()
        self.assertEqual(r.status, TaskResultStatus.FAILED)
        self.assertEqual(effects(), ["kept"])

    def test_priority_first(self):
        tasks.later.enqueue("2 later")
        tasks.add.enqueue(0, 0)
        tasks.urgent.enqueue("1 urgent")
        order = []
        w = self.worker()
        while w.run_once():
            order.append(effects())
        self.assertEqual(order[0], ["1 urgent"])
        self.assertEqual(order[-1], ["1 urgent", "2 later", "add 0 0"])
        self.assertEqual(order[1], ["1 urgent", "add 0 0"])

    def test_run_after(self):
        when = timezone.now() + datetime.timedelta(seconds=1)
        r = tasks.add.using(run_after=when).enqueue(1, 2)
        self.assertEqual(self.worker().run(until_empty=True), 0)
        time.sleep(1.2)
        self.assertEqual(self.worker().run(until_empty=True), 1)
        r.refresh()
        self.assertEqual(r.return_value, 3)
        self.assertEqual(r.task.run_after, when)

    def test_context_async_and_queues(self):
        a = tasks.attempt.enqueue()
        b = tasks.asynchronous.enqueue(21)
        e = tasks.elsewhere.enqueue("other queue")
        self.assertEqual(self.worker(queues=["default"]).run(until_empty=True), 2)
        self.assertEqual(effects(), [])
        self.assertEqual(self.worker(queues=["other"]).run(until_empty=True), 1)
        for r in (a, b, e):
            r.refresh()
        self.assertEqual(a.return_value, 1)
        self.assertEqual(b.return_value, 42)
        self.assertEqual(e.status, TaskResultStatus.SUCCESSFUL)

    def test_a_worker_that_stops_leaves_the_task_failed_when_its_lease_runs_out(self):
        r = tasks.stuck.enqueue("never")
        backend = task_backends["brief"]
        # A worker takes it and dies: nothing finishes it.
        (taken,) = run(f'TAKE result_id FROM "{backend.queue_table("default")}"')
        self.assertEqual(taken[-1], r.id)
        time.sleep(1.3)
        self.assertEqual(self.worker("brief").run(until_empty=True), 0)
        r.refresh()
        self.assertEqual(r.status, TaskResultStatus.FAILED)
        self.assertEqual(r.errors[0].exception_class, LeaseExpired)
        self.assertEqual(effects(), [])
        # No result expiry for this backend (RESULT_TTL None).
        self.assertIsNone(run(f"SELECT expires FROM {backend.results}")[0][0])

    def test_results_expire(self):
        r = tasks.add.enqueue(1, 1)
        self.worker().run(until_empty=True)
        (expires,) = run(f"SELECT expires FROM {task_backends['default'].results} WHERE id = %s",
                         [r.id])[0]
        self.assertGreater(expires, timezone.now() + datetime.timedelta(days=6))

    def test_the_setup_command_is_idempotent(self):
        call_command("nucleus_setup", verbosity=0)
        call_command("nucleus_setup", verbosity=0)
        r = tasks.add.enqueue(4, 4)
        call_command("nucleus_worker", until_empty=True, verbosity=0)
        r.refresh()
        self.assertEqual(r.return_value, 8)


class PoolTests(TransactionTestCase):
    databases = {"default", "pooled"}

    def test_requests_share_the_pool_and_leave_nothing_behind(self):
        pooled = connections["pooled"]
        with pooled.cursor() as c:
            c.execute("SET statement_timeout = '9s'")
        pooled.close()  # a request's end: given back
        pool = pooled.pool
        self.assertEqual(pool.stats()["idle"], 1)
        with pooled.cursor() as c:
            # The same connection, as its login left it.
            with self.assertRaises(Exception):
                c.execute("SHOW statement_timeout")
        pooled.close()
        sizes, errors = [], []

        def request():
            try:
                for _ in range(10):
                    with connections["pooled"].cursor() as c:
                        c.execute("SELECT 1")
                        sizes.append(pool.stats()["size"])
                    connections["pooled"].close()
            except Exception as e:  # pragma: no cover - reported below
                errors.append(e)
            finally:
                connections.close_all()

        threads = [threading.Thread(target=request) for _ in range(5)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(60)
        self.assertEqual(errors, [])
        self.assertLessEqual(max(sizes), 2)

    def test_a_pool_wants_conn_max_age_0(self):
        from django.core.exceptions import ImproperlyConfigured

        pooled = connections["pooled"]
        pooled.settings_dict["CONN_MAX_AGE"] = 60
        try:
            with self.assertRaises(ImproperlyConfigured):
                pooled.pool
        finally:
            pooled.settings_dict["CONN_MAX_AGE"] = 0


def _has_embedded():
    import nucleus

    try:
        nucleus.open(":memory:").close()
        return True
    except nucleus.Error:
        return False


@unittest.skipUnless(_has_embedded(), "no embedded library")
class EncryptionTests(unittest.TestCase):
    def test_a_database_in_the_process_under_a_key(self):
        with tempfile.TemporaryDirectory() as tmp:
            name = "file:" + os.path.join(tmp, "app.db")

            def on(key, sql):
                options = {} if key is None else {"encryption_key": key}
                there = ConnectionHandler({"default": {"ENGINE": "django_nucleus", "NAME": name, "OPTIONS": options}})
                try:
                    with there["default"].cursor() as c:
                        c.execute(sql)
                        return c.fetchall() if c.description else None
                finally:
                    there["default"].close()

            on(b"k" * 32, "CREATE TABLE t AS SELECT 7 AS n")
            # Open: another key is refused, or none.
            for key in (b"o" * 32, None):
                with self.assertRaises(ImproperlyConfigured):
                    on(key, "SELECT 1")
            close_embedded_database(name)
            for key in (b"o" * 32, None):
                with self.assertRaises(OperationalError):
                    on(key, "SELECT 1")
            self.assertEqual(on(b"k" * 32, "SELECT n FROM t"), [(7,)])
            close_embedded_database(name)
