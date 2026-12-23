# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""A pool of connections (``nucleus.Pool``), safe to share between threads.

    pool = nucleus.Pool("nucleus://app:secret@db.internal/app", max_size=10)
    pool.execute("INSERT INTO t VALUES ($1)", [1])    # a connection for one statement
    with pool.transaction() as c:                     # … for one transaction
        c.execute("UPDATE t SET n = n + 1")
    with pool.connection() as c:                      # … for as long as the block
        c.execute("SET statement_timeout = '2s'")
        c.execute("SELECT …")

A connection given back is left as its login left it before it is lent
again: an open transaction rolled back, a stream left unread stopped, then
``DISCARD ALL`` — its settings, ``SET ROLE``, live queries, the subjects'
keys it presented and its sequence values gone (a server before 0.4.6,
which has no ``DISCARD ALL``: ``RESET ALL``, ``RESET ROLE`` and
``UNSUBSCRIBE ALL``).  One that fails at that, that broke, or that has
lived ``max_lifetime`` is closed instead; one idle past ``max_idle`` is
closed when next seen.  Waiting for a connection past ``timeout`` raises
``PoolTimeout``.
"""

import select
import ssl
import threading
import time
from collections import deque

from . import Error, OperationalError, connect


# The longest a condition is waited on at once (seconds).
_LONGEST_WAIT = 3600.0


def _hung_up(conn):
    """Whether the server ended an idle connection: something on its socket
    nobody asked for — its close (a server restarted), or an error saying
    it shuts down —, seen without a round trip.  False where it cannot
    tell (a database in this process)."""
    sock = getattr(conn, "_sock", None)
    if sock is None or not hasattr(sock, "fileno"):
        return sock is None
    try:
        if isinstance(sock, ssl.SSLSocket) and sock.pending():
            return True
        readable, _, _ = select.select([sock], [], [], 0)
        return bool(readable)
    except (OSError, ValueError):
        return True

class PoolTimeout(OperationalError):
    """No connection came free within the pool's ``timeout``."""


class PoolClosed(OperationalError):
    """The pool is closed."""


class _Slot:
    __slots__ = ("conn", "born", "idle_since")

    def __init__(self, conn):
        self.conn = conn
        self.born = self.idle_since = time.monotonic()


class Pool:
    """Up to ``max_size`` connections, made by ``nucleus.connect(*args,
    **kwargs)`` — or by ``connect``, a function of no arguments (a
    ``Database``'s ``connect`` for one in this process) — ``min_size`` of
    them kept open.  ``timeout`` (seconds): the longest wait for one;
    ``max_lifetime``: a connection's (closed when given back after it;
    None: no limit), ``max_idle``: an idle one's beyond ``min_size``.
    ``reset=False`` gives a connection back with only its transaction
    rolled back, its session as the borrower left it."""

    def __init__(self, *args, min_size=0, max_size=10, timeout=30.0, max_lifetime=3600.0,
                 max_idle=600.0, reset=True, connect=None, **kwargs):
        if max_size < 1 or min_size < 0 or min_size > max_size:
            raise ValueError("a pool needs 0 <= min_size <= max_size and max_size >= 1")
        self._make = connect if connect is not None else (lambda: _connect(*args, **kwargs))
        self.min_size, self.max_size = min_size, max_size
        self.timeout, self.max_lifetime, self.max_idle = timeout, max_lifetime, max_idle
        self.reset = reset
        self._idle = deque()   # _Slot, the most recently used last
        self._lent = {}        # id(conn) -> _Slot
        self._making = 0       # connections being made (counted in the size)
        self._waiting = 0
        self._lock = threading.Lock()
        self._freed = threading.Condition(self._lock)
        self._closed = False
        self._discard_all = True   # until a server says it has none
        for _ in range(min_size):
            self._idle.append(_Slot(self._make()))

    # --- lending ---------------------------------------------------------------

    def getconn(self, timeout=None):
        """A connection, the caller's until ``putconn``: one idle, a new one
        while the pool is under ``max_size``, or the first given back
        within ``timeout`` (the pool's by default)."""
        limit = self.timeout if timeout is None else timeout
        deadline = time.monotonic() + limit
        stale = []
        try:
            with self._lock:
                conn = self._take(deadline, limit, stale)
        finally:
            for slot in stale:
                _close(slot.conn)
            if stale and self.min_size:
                # Back to min_size beside the caller, not before it.
                threading.Thread(target=self._top_up, daemon=True).start()
        if conn is not None:
            return conn
        return self._new()

    def _take(self, deadline, limit, stale):
        """Under the lock: an idle connection lent (expired ones put in
        ``stale``), or None with a place reserved for a new one."""
        while True:
            if self._closed:
                raise PoolClosed("the pool is closed")
            now = time.monotonic()
            while self._idle:
                slot = self._idle.pop()
                if self._expired(slot, now) or _hung_up(slot.conn):
                    stale.append(slot)
                    continue
                self._lent[id(slot.conn)] = slot
                return slot.conn
            if self._size() < self.max_size:
                self._making += 1
                return None
            left = deadline - now
            if left <= 0:
                raise PoolTimeout(
                    f"no connection came free within {limit:g} s "
                    f"({self.max_size} lent; raise max_size, or give them back sooner)",
                    "53300")
            self._waiting += 1
            try:
                # A longer wait (``float("inf")``: none) wakes and waits
                # again: a condition's timeout past the platform's
                # ``time_t`` is an OverflowError.
                self._freed.wait(min(left, _LONGEST_WAIT))
            finally:
                self._waiting -= 1

    def _new(self):
        """A new connection, in the place ``_take`` reserved."""
        try:
            conn = self._make()
        except BaseException:
            with self._lock:
                self._making -= 1
                self._freed.notify()
            raise
        with self._lock:
            self._making -= 1
            slot = _Slot(conn)
            if self._closed:
                conn.close()
                raise PoolClosed("the pool is closed")
            self._lent[id(conn)] = slot
        return conn

    def putconn(self, conn):
        """Gives back a connection ``getconn`` lent: left clean, kept for
        the next borrower — or closed, if it broke, cannot be left clean,
        or has lived its ``max_lifetime``.  Lent until then: counted in
        the size while it is cleaned."""
        with self._lock:
            slot = self._lent.get(id(conn))
        if slot is None or slot.conn is not conn:
            raise ValueError("this connection is not one the pool lent")
        keep = not self._closed and self._clean(conn)
        if keep and self.max_lifetime is not None and time.monotonic() - slot.born >= self.max_lifetime:
            keep = False
        with self._lock:
            del self._lent[id(conn)]
            if keep and not self._closed:
                slot.idle_since = time.monotonic()
                self._idle.append(slot)
                self._freed.notify()
                return
            self._freed.notify()
        _close(conn)
        self._top_up()

    def _clean(self, conn):
        """Whether ``conn`` was left as its login left it."""
        if getattr(conn, "_broken", False) or getattr(conn, "_sock", True) is None:
            return False
        try:
            if conn._active is not None:
                # A stream or a cursor left unread: stopped, its rows dropped.
                conn._active.close()
            if conn.in_transaction:
                conn.execute("ROLLBACK")
            if self.reset:
                self._reset(conn)
            return conn.status == 0
        except Error:
            return False
        except OSError:
            return False

    def _reset(self, conn):
        if self._discard_all:
            try:
                conn.execute("DISCARD ALL")
                return
            except Error as e:
                # A server before 0.4.6: no DISCARD ALL (a syntax error).
                if e.code not in ("42601", "0A000"):
                    raise
                self._discard_all = False
        conn.execute("RESET ALL")
        conn.execute("RESET ROLE")
        conn.execute("UNSUBSCRIBE ALL")

    # --- in a block ------------------------------------------------------------

    def connection(self, timeout=None):
        """``with pool.connection() as c:`` — a connection for the block
        (session mode: what it sets holds until the block ends), given
        back at its end."""
        return _Lent(self, timeout)

    def transaction(self, timeout=None):
        """``with pool.transaction() as c:`` — a connection in a
        transaction block for the block: committed at its end, rolled back
        if it raises, then given back (transaction mode)."""
        return _LentTransaction(self, timeout)

    def execute(self, sql, params=(), timeout=None):
        """``Connection.execute`` on a connection lent for that statement."""
        conn = self.getconn(timeout)
        try:
            return conn.execute(sql, params)
        finally:
            self.putconn(conn)

    def query(self, sql, params=(), timeout=None):
        """``Connection.query`` on a connection lent for those statements."""
        conn = self.getconn(timeout)
        try:
            return conn.query(sql, params)
        finally:
            self.putconn(conn)

    # --- the pool itself --------------------------------------------------------

    def stats(self):
        """``size`` (open or being made), ``idle``, ``lent``, ``waiting``."""
        with self._lock:
            return {"size": self._size(), "idle": len(self._idle), "lent": len(self._lent),
                    "waiting": self._waiting}

    def close(self):
        """Closes the idle connections now and each lent one when it is
        given back; ``getconn`` raises ``PoolClosed`` from then on."""
        with self._lock:
            self._closed = True
            idle, self._idle = list(self._idle), deque()
            self._freed.notify_all()
        for slot in idle:
            _close(slot.conn)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()
        return False

    def _size(self):
        return len(self._idle) + len(self._lent) + self._making

    def _expired(self, slot, now):
        if self.max_lifetime is not None and now - slot.born >= self.max_lifetime:
            return True
        return (self.max_idle is not None and now - slot.idle_since >= self.max_idle
                and self._size() > self.min_size)

    def _top_up(self):
        """Back to ``min_size`` after a connection was closed."""
        while True:
            with self._lock:
                if self._closed or self._size() >= self.min_size:
                    return
                self._making += 1
            try:
                conn = self._make()
            except Error:
                with self._lock:
                    self._making -= 1
                return
            with self._lock:
                self._making -= 1
                self._idle.appendleft(_Slot(conn))
                self._freed.notify()


class _Lent:
    def __init__(self, pool, timeout):
        self._pool, self._timeout, self._conn = pool, timeout, None

    def __enter__(self):
        self._conn = self._pool.getconn(self._timeout)
        return self._conn

    def __exit__(self, *exc):
        conn, self._conn = self._conn, None
        self._pool.putconn(conn)
        return False


class _LentTransaction(_Lent):
    def __enter__(self):
        conn = super().__enter__()
        try:
            conn.execute("BEGIN")
        except BaseException:
            super().__exit__(None, None, None)
            raise
        return conn

    def __exit__(self, kind, value, tb):
        conn = self._conn
        try:
            if conn.in_transaction:
                conn.execute("ROLLBACK" if kind is not None else "COMMIT")
        finally:
            super().__exit__(kind, value, tb)
        return False


def _connect(*args, **kwargs):
    return connect(*args, **kwargs)


def _close(conn):
    try:
        conn.close()
    except (Error, OSError):
        pass


__all__ = ["Pool", "PoolTimeout", "PoolClosed"]
