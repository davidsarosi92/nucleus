# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The embedded edition (PLAN.md section M14.23): nucleus in this process.

The engine is a shared library (``nucleus_embedded``, its C API in
``editions/embedded/include/nucleus_embedded.h``) loaded with ctypes.  A
session on it speaks the nucleus protocol over a pipe in the process, so
``Connection`` runs over it exactly as over a socket: one API for both.

The library is looked for in ``NUCLEUS_EMBEDDED_LIB`` (a path), then
beside this file (where the platform wheel puts it).
"""

import ctypes as _ct
import os as _os
import sys as _sys

_NAMES = {
    "darwin": "libnucleus_embedded.dylib",
    "win32": "nucleus_embedded.dll",
}
_lib = None


def library_path():
    """Where the library is looked for first."""
    given = _os.environ.get("NUCLEUS_EMBEDDED_LIB")
    if given:
        return given
    name = _NAMES.get(_sys.platform, "libnucleus_embedded.so")
    return _os.path.join(_os.path.dirname(__file__), name)


def lib():
    """The library, loaded once (an OSError if it is not there)."""
    global _lib
    if _lib is not None:
        return _lib
    path = library_path()
    if not _os.path.exists(path):
        raise OSError(
            f"the embedded edition is not installed ({path} is missing): install the "
            "nucleus-db wheel for this platform, or set NUCLEUS_EMBEDDED_LIB")
    # CDLL releases the GIL in each call: a session waiting on its reply
    # holds up no other thread.
    l = _ct.CDLL(path)
    vp, sz, err = _ct.c_void_p, _ct.c_size_t, _ct.POINTER(_ct.c_void_p)
    l.nce_version.restype = _ct.c_char_p
    l.nce_version.argtypes = []
    l.nce_open.restype = vp
    l.nce_open.argtypes = [_ct.c_char_p, _ct.c_char_p, err]
    l.nce_connect.restype = vp
    l.nce_connect.argtypes = [vp, err]
    l.nce_send.restype = _ct.c_int
    l.nce_send.argtypes = [vp, _ct.c_char_p, sz]
    l.nce_recv.restype = _ct.c_int64
    l.nce_recv.argtypes = [vp, _ct.c_void_p, sz, _ct.c_int64]
    l.nce_disconnect.restype = None
    l.nce_disconnect.argtypes = [vp]
    l.nce_close.restype = _ct.c_int
    l.nce_close.argtypes = [vp, err]
    l.nce_free_error.restype = None
    l.nce_free_error.argtypes = [vp]
    _lib = l
    return l


def version():
    """The engine's version."""
    return lib().nce_version().decode()


def _message(l, e):
    text = _ct.cast(e, _ct.c_char_p).value.decode("utf-8", "replace")
    l.nce_free_error(e)
    return text


def open_database(path, options):
    """A database handle (an int), or OSError with the engine's message."""
    l = lib()
    if hasattr(l, "nce_open_key"):
        return open_with_key(path, options, None)
    e = _ct.c_void_p()
    db = l.nce_open(path.encode(), options.encode(), _ct.byref(e))
    if not db:
        raise OSError(_message(l, e))
    return db


class KeyTrouble(OSError):
    """A database that did not open for its key; ``code`` says why."""

    def __init__(self, message, code):
        super().__init__(message)
        self.code = code


# nce_open_key's `problem` as an SQLSTATE: the key needed, wrong, not needed.
_PROBLEMS = {1: "28000", 2: "28P01", 3: "55000"}


def _with_keys(l):
    """The library, its functions that take a key declared."""
    if not hasattr(l, "nce_open_key"):
        raise OSError(f"the embedded engine {version()} takes no key: 0.5.5 is needed")
    err = _ct.POINTER(_ct.c_void_p)
    l.nce_open_key.restype = _ct.c_void_p
    l.nce_open_key.argtypes = [_ct.c_char_p, _ct.c_char_p, _ct.c_char_p, _ct.c_size_t,
                               _ct.POINTER(_ct.c_int), err]
    l.nce_set_backup_key.restype = _ct.c_int
    l.nce_set_backup_key.argtypes = [_ct.c_char_p, _ct.c_size_t, err]
    return l


def _bytes(key):
    # (Not bytes(key): of a number that would be as many zeros.)
    return memoryview(key).tobytes()


def open_with_key(path, options, key):
    """``open_database`` of one encrypted under ``key`` (None: in the clear,
    but told by its code if it is not)."""
    key = None if key is None else _bytes(key)
    l = _with_keys(lib())
    e, problem = _ct.c_void_p(), _ct.c_int()
    db = l.nce_open_key(path.encode(), options.encode(), key, len(key or b""),
                        _ct.byref(problem), _ct.byref(e))
    if not db:
        raise KeyTrouble(_message(l, e), _PROBLEMS.get(problem.value))
    return db


def set_backup_key(key):
    key = None if key is None else _bytes(key)
    l = _with_keys(lib())
    e = _ct.c_void_p()
    if l.nce_set_backup_key(key, len(key or b""), _ct.byref(e)) != 0:
        raise OSError(_message(l, e))


def close_database(db):
    l = lib()
    e = _ct.c_void_p()
    if l.nce_close(db, _ct.byref(e)) != 0:
        raise OSError(_message(l, e))


class Pipe:
    """One session's bytes, behind the part of a socket's interface the
    driver uses."""

    _CAP = 1 << 16

    def __init__(self, db):
        l = lib()
        e = _ct.c_void_p()
        c = l.nce_connect(db, _ct.byref(e))
        if not c:
            raise OSError(_message(l, e))
        self._lib, self._c = l, c
        self._buf = _ct.create_string_buffer(self._CAP)

    def sendall(self, data):
        if self._c is None:
            raise OSError("the connection is closed")
        if not isinstance(data, bytes):
            data = bytes(data)
        if self._lib.nce_send(self._c, data, len(data)) != 0:
            raise OSError("the session has ended")

    def recv(self, n):
        if self._c is None:
            return b""
        k = self._lib.nce_recv(self._c, self._buf, min(n, self._CAP), -1)
        return _ct.string_at(self._buf, k) if k > 0 else b""

    def settimeout(self, _timeout):
        pass

    def close(self):
        if self._c is not None:
            self._lib.nce_disconnect(self._c)
            self._c = None
