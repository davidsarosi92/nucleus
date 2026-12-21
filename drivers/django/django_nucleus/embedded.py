# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The embedded edition: the databases this process has open, by NAME."""

import threading

import nucleus as Database


def is_embedded(name):
    """Whether ``NAME`` is a database in this process: ``file:…`` or
    ``:memory:`` (``:memory:<label>`` for several)."""
    return isinstance(name, str) and (name.startswith("file:") or name.startswith(":memory:"))


# The databases this process has open (the embedded edition), by NAME: a
# connection per thread is a session on one of them — several sessions
# on one database in memory, not one database each.
_databases = {}
_databases_lock = threading.Lock()


def embedded_database(name):
    """The ``nucleus.Database`` that ``NAME`` names, opened once."""
    with _databases_lock:
        db = _databases.get(name)
        if db is None or db._db is None:
            if name.startswith(":memory:"):
                db = Database.Database(":memory:")
            else:
                path, options = embedded_path(name)
                db = Database.Database(path, options)
            _databases[name] = db
        return db


def close_embedded_database(name):
    """Closes and forgets it (a test database destroyed)."""
    with _databases_lock:
        db = _databases.pop(name, None)
    if db is not None:
        db.close()


def embedded_path(name):
    """A ``file:`` NAME's directory and options (``None`` for memory)."""
    if not name.startswith("file:"):
        return None, ""
    path, _, options = name[len("file:"):].partition("?")
    if path.startswith("//"):
        path = path[2:]
    return path, options.replace("&", "; ")
