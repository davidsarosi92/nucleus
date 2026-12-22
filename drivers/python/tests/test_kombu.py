# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""nucleus.kombu — Kombu's transport, Celery's broker — against the server
NUCLEUS_HOST/NUCLEUS_PORT (scripts/driver-tests.sh); skipped without
kombu (pip install nucleus-db[celery]) or a server."""

import os
import sys
import threading
import time
import unittest
import uuid

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

try:
    import kombu
    import nucleus.kombu  # noqa: F401 (makes nucleus:// known)
except ImportError:  # pragma: no cover
    kombu = None

try:
    import celery
except ImportError:  # pragma: no cover
    celery = None

import nucleus

HOST = os.environ.get("NUCLEUS_HOST")
PORT = os.environ.get("NUCLEUS_PORT", "20035")
URL = f"nucleus://nucleus:nucleus@{HOST}:{PORT}/nucleus"


@unittest.skipUnless(kombu and HOST, "kombu and a server (NUCLEUS_HOST) needed")
class KombuTests(unittest.TestCase):
    def setUp(self):
        self.name = "t" + uuid.uuid4().hex[:10]
        self.conn = kombu.Connection(URL, transport_options={"visibility_timeout": 1})
        self.queue = kombu.Queue(self.name, kombu.Exchange(self.name, type="direct"), self.name)
        self.addCleanup(self.conn.release)

    def put(self, body, **kw):
        with self.conn.Producer() as p:
            p.publish(body, exchange=self.queue.exchange, routing_key=self.name,
                      declare=[self.queue], **kw)

    def get(self, no_ack=False):
        return self.queue(self.conn.default_channel).get(no_ack=no_ack)

    def test_a_message_goes_through_and_is_gone_once_acknowledged(self):
        self.put({"hello": "world"})
        m = self.get()
        self.assertEqual(m.payload, {"hello": "world"})
        self.assertFalse(m.delivery_info["redelivered"])
        m.ack()
        self.assertIsNone(self.get())
        q = self.queue(self.conn.default_channel)
        self.assertEqual(q.queue_declare(passive=True).message_count, 0)

    def test_an_unacknowledged_message_comes_back_after_its_lease(self):
        self.put("again")
        first = self.get()
        self.assertEqual(first.payload, "again")
        self.assertIsNone(self.get())  # leased
        time.sleep(1.3)
        second = self.get()
        self.assertEqual(second.payload, "again")
        self.assertTrue(second.delivery_info["redelivered"])
        second.ack()
        # The first delivery's late ack finds it gone: no error.
        first.ack()
        self.assertIsNone(self.get())

    def test_reject_drops_or_requeues(self):
        self.put("one")
        m = self.get()
        m.reject(requeue=True)
        again = self.get()
        self.assertEqual(again.payload, "one")
        again.reject()
        self.assertIsNone(self.get())

    def test_priority_lower_first_and_purge(self):
        self.put("low", priority=9)
        self.put("high", priority=0)
        m = self.get()
        self.assertEqual(m.payload, "high")
        m.ack()
        q = self.queue(self.conn.default_channel)
        self.assertEqual(q.purge(), 1)
        self.assertIsNone(self.get())

    def test_a_consumer(self):
        got = []
        for i in range(3):
            self.put(i)
        with self.conn.Consumer(self.queue, callbacks=[lambda body, m: (got.append(body), m.ack())]):
            deadline = time.monotonic() + 10
            while len(got) < 3 and time.monotonic() < deadline:
                try:
                    self.conn.drain_events(timeout=1)
                except TimeoutError:
                    pass
        self.assertEqual(sorted(got), [0, 1, 2])

    def test_the_queue_is_a_nucleus_queue(self):
        self.put("x")
        db = nucleus.connect(HOST, int(PORT))
        try:
            (n,) = db.execute(f'SELECT count(*) FROM "kombu_{self.name}"').rows[0]
            self.assertEqual(n, 1)
        finally:
            db.close()


@unittest.skipUnless(celery and HOST, "celery and a server (NUCLEUS_HOST) needed")
class CeleryTests(unittest.TestCase):
    def test_a_celery_worker_runs_a_task_through_nucleus(self):
        from celery.contrib.testing.worker import start_worker

        table = "celery_done_" + uuid.uuid4().hex[:8]
        db = nucleus.connect(HOST, int(PORT))
        self.addCleanup(db.close)
        db.execute(f"CREATE TABLE {table} (n integer)")
        app = celery.Celery("t", broker=URL)
        app.conf.update(task_default_queue="q" + uuid.uuid4().hex[:8], task_acks_late=True,
                        broker_connection_retry_on_startup=True, worker_hijack_root_logger=False)

        @app.task
        def record(n):
            c = nucleus.connect(HOST, int(PORT))
            try:
                c.execute(f"INSERT INTO {table} VALUES ($1)", [n])
            finally:
                c.close()

        with start_worker(app, pool="solo", perform_ping_check=False, shutdown_timeout=20):
            for n in range(5):
                record.delay(n)
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                (count,) = db.execute(f"SELECT count(*) FROM {table}").rows[0]
                if count == 5:
                    break
                time.sleep(0.1)
        rows = sorted(r[0] for r in db.execute(f"SELECT n FROM {table}").rows)
        self.assertEqual(rows, [0, 1, 2, 3, 4])


if __name__ == "__main__":
    unittest.main()
