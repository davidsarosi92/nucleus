# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""nucleus as a Kombu transport — Celery's broker (``pip install
nucleus-db[celery]``).

    import nucleus.kombu                     # makes nucleus:// known
    app = Celery("app", broker="nucleus://user:password@host:20035/database")

Each Kombu queue is a nucleus task queue (``CREATE QUEUE``, nucleus
DOCS.md section 8.45), ``kombu_<queue>``, made when Kombu declares it.  A
message is taken under a lease — SQS's visibility timeout — and
acknowledged by finishing its task; a worker that dies leaves it to be
taken again when the lease runs out (``visibility_timeout``, seconds: 30
minutes), up to ``max_attempts`` times (100), then into the queue's dead
letters.  A rejected message is dropped, or with ``requeue`` available
again at once; a message taken but not yet delivered when a consumer
stops is given back at once.  So delivery is at least once, as with
Redis or SQS: Celery's ``acks_late`` tasks run again only when a worker
died.

``priority`` is the message's (lower first, as Kombu's Redis transport
has it).  Not supported: fanout and topic exchanges (Celery's remote
control and broadcasts — Celery leaves remote control out by itself).

Transport options (Celery's ``broker_transport_options``):
``visibility_timeout``, ``max_attempts``, ``queue_name_prefix``
(``"kombu_"``), ``polling_interval`` (seconds between looks at an empty
queue: 0.1), and the connection's ``tls``, ``tls_ca``, ``tls_cert``,
``tls_key``, ``token``.  ``nucleus://`` URLs with several hosts reach a
cluster's primary, as ``nucleus.connect`` does.
"""

import json
import threading
from queue import Empty

from kombu.transport import TRANSPORT_ALIASES, virtual
from kombu.utils.url import as_url

import nucleus

TRANSPORT_ALIASES.setdefault("nucleus", "nucleus.kombu:Transport")

_CONNECTION_OPTIONS = ("tls", "tls_ca", "tls_verify", "tls_cert", "tls_key", "token", "timeout",
                       "hosts", "target", "load_balance", "failover_timeout")


def _ident(name):
    return '"' + name.replace('"', '""') + '"'


class Channel(virtual.Channel):
    """A Kombu channel on one nucleus connection."""

    default_visibility_timeout = 1800
    default_max_attempts = 100
    default_queue_name_prefix = "kombu_"

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        options = self.transport_options
        self.visibility_timeout = int(float(options.get("visibility_timeout")
                                            or self.default_visibility_timeout))
        self.max_attempts = int(options.get("max_attempts") or self.default_max_attempts)
        self.prefix = options.get("queue_name_prefix", self.default_queue_name_prefix)
        self._lock = threading.Lock()
        self._conn = self._connect()
        self._declared = set()

    @property
    def transport_options(self):
        return self.connection.client.transport_options

    def _connect(self):
        info = self.connection.client
        database = info.virtual_host
        if database in (None, "", "/"):
            database = None
        elif database.startswith("/"):
            database = database[1:]
        params = {k: self.transport_options[k] for k in _CONNECTION_OPTIONS
                  if k in self.transport_options}
        return nucleus.connect(
            host=info.hostname or "127.0.0.1", port=info.port or None, user=info.userid or None,
            password=info.password if info.password is not None else nucleus._UNSET,
            database=database, **params)

    def _execute(self, sql, params=()):
        with self._lock:
            return self._conn.execute(sql, params)

    def _table(self, queue):
        return _ident(self.prefix + queue)

    # --- queues ------------------------------------------------------------------

    def _new_queue(self, queue, **kwargs):
        if queue in self._declared:
            return
        self._execute(
            f"CREATE QUEUE IF NOT EXISTS {self._table(queue)} (message json NOT NULL) WITH "
            f"(lease = '{self.visibility_timeout} seconds', max_attempts = {self.max_attempts})")
        self._declared.add(queue)

    def _has_queue(self, queue, **kwargs):
        rows = self._execute("SELECT 1 FROM nc_catalog.queues WHERE name = $1",
                             [self.prefix + queue]).rows
        return bool(rows)

    def _delete(self, queue, *args, **kwargs):
        self._execute(f"DROP QUEUE IF EXISTS {self._table(queue)}")
        self._declared.discard(queue)

    def _size(self, queue):
        return self._execute(f"SELECT count(*) FROM {self._table(queue)}").rows[0][0]

    def _purge(self, queue):
        with self._lock:
            conn = self._conn
            conn.execute("BEGIN")
            try:
                (n,) = conn.execute(f"SELECT count(*) FROM {self._table(queue)}").rows[0]
                conn.execute(f"DELETE FROM {self._table(queue)}")
                conn.execute("COMMIT")
            except BaseException:
                if conn.in_transaction:
                    conn.execute("ROLLBACK")
                raise
        return n

    # --- messages ----------------------------------------------------------------

    def _put(self, queue, message, **kwargs):
        priority = message.get("properties", {}).get("priority") or 0
        self._new_queue(queue)
        self._execute(f"INSERT INTO {self._table(queue)} (message, priority) VALUES ($1, $2)",
                      [json.dumps(message), int(priority)])

    def _get(self, queue, timeout=None):
        rows = self._execute(f"TAKE message FROM {self._table(queue)} LIMIT 1").records()
        if not rows:
            raise Empty()
        task = rows[0]
        message = task["message"]
        if isinstance(message, str):
            message = json.loads(message)
        info = message.setdefault("properties", {}).setdefault("delivery_info", {})
        info["nucleus_queue"] = queue
        info["nucleus_task"] = [task["id"], task["attempt"]]
        # Taken before (a lease ran out, or given back): as AMQP says it,
        # where Celery looks (a late-acked task's redelivery).
        info["redelivered"] = task["attempt"] > 1
        return message

    def _task_of(self, delivery_tag):
        try:
            info = self.qos.get(delivery_tag).delivery_info
        except KeyError:
            return None, None
        return info.get("nucleus_queue"), info.get("nucleus_task")

    def _finish(self, queue, task):
        try:
            self._execute(f"FINISH TASK $1 OF {self._table(queue)} ATTEMPT $2", list(task))
        except nucleus.DatabaseError as e:
            # 55000: its lease ran out and it was taken again (or is gone).
            if getattr(e, "code", None) != "55000":
                raise

    def _give_back(self, queue, task):
        try:
            self._execute(f"FAIL TASK $1 OF {self._table(queue)} ATTEMPT $2 "
                          "RETRY AFTER interval '0 seconds'", list(task))
        except nucleus.DatabaseError as e:
            if getattr(e, "code", None) != "55000":
                raise

    def basic_ack(self, delivery_tag, multiple=False):
        if multiple:
            raise NotImplementedError("multiple acks are not supported")
        queue, task = self._task_of(delivery_tag)
        if task is not None:
            self._finish(queue, task)
        super().basic_ack(delivery_tag)

    def basic_reject(self, delivery_tag, requeue=False):
        queue, task = self._task_of(delivery_tag)
        if task is None:
            return super().basic_reject(delivery_tag, requeue=requeue)
        if requeue:
            self._give_back(queue, task)
        else:
            self._finish(queue, task)
        self.qos.reject(delivery_tag, requeue=False)

    def _restore(self, message):
        """A message delivered and not acknowledged, given back (a consumer
        stopping, ``recover``): available again at once."""
        info = message.delivery_info
        queue, task = info.get("nucleus_queue"), info.get("nucleus_task")
        if task is not None:
            return self._give_back(queue, task)
        for key in ("nucleus_queue", "nucleus_task"):
            info.pop(key, None)
        return super()._restore(message)

    def close(self):
        try:
            super().close()
        finally:
            conn, self._conn = self._conn, None
            if conn is not None:
                conn.close()


class Transport(virtual.Transport):
    """The nucleus transport: ``nucleus://user:password@host:port/database``."""

    Channel = Channel
    default_port = nucleus.DEFAULT_PORT
    polling_interval = 0.1
    driver_type = "nucleus"
    driver_name = "nucleus-db"
    connection_errors = virtual.Transport.connection_errors + (
        nucleus.OperationalError, nucleus.InterfaceError, OSError)
    channel_errors = virtual.Transport.channel_errors + (nucleus.DatabaseError,)
    implements = virtual.Transport.implements.extend(exchange_type=frozenset(["direct"]))

    def __init__(self, client, **kwargs):
        super().__init__(client, **kwargs)
        interval = client.transport_options.get("polling_interval")
        if interval is not None:
            self.polling_interval = float(interval)

    def driver_version(self):
        return nucleus.__version__ if hasattr(nucleus, "__version__") else "unknown"

    @classmethod
    def as_uri(cls, uri, include_password=False, mask="**"):
        from kombu.utils.url import parse_url

        if "://" not in uri:
            return uri
        p = parse_url(uri)
        return as_url("nucleus", p["hostname"], p["port"] or cls.default_port, p["userid"],
                      p["password"] if include_password else mask, p["virtual_host"])
