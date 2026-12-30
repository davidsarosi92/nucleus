# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Python driver for nucleus: the nucleus protocol (ncp, DOCS.md section 10).

Pure Python, no dependencies.  The API follows DB-API 2.0 where it fits::

    import nucleus

    conn = nucleus.connect()            # 127.0.0.1:20035, user/password "nucleus"
    conn.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)")
    conn.execute("INSERT INTO t VALUES ($1, $2)", [1, "one"])
    conn.execute_many("INSERT INTO t VALUES ($1, $2)",   # one round trip,
                      [[2, "two"], [3, "three"]])        # all or none
    for row in conn.execute("SELECT id, name FROM t").rows:
        print(row)
    with conn.stream("SELECT id FROM t") as rows:   # a large result
        for row in rows:                           # read as it arrives
            print(row)
    df = conn.pandas("SELECT * FROM t")           # columnar: numpy, Arrow,
                                                  # pandas, polars
    conn.load("t", df)                            # and back, in one call
    conn.copy("COPY t FROM STDIN WITH (FORMAT csv)", open("t.csv", "rb"))
    with conn.transaction():
        conn.execute("UPDATE t SET name = $1 WHERE id = $2", ["uno", 1])

Values map to Python types: boolean -> bool, smallint, integer and bigint
-> int, real and double -> float (a real by its shortest digits), numeric
-> decimal.Decimal, text, char(n) and enums -> str, bytea -> bytes, date
-> datetime.date, time -> datetime.time (24:00:00, which it cannot hold,
as time.max), timestamp -> datetime.datetime (naive), timestamptz ->
datetime.datetime (UTC), interval -> nucleus.Interval, inet ->
ipaddress.ip_interface, cidr -> ipaddress.ip_network, uuid -> uuid.UUID,
json -> what json.loads makes (dict, list, str, int, float, bool, None),
vector -> array.array('f'), sparsevec -> nucleus.SparseVector, arrays -> list, NULL -> None; another registered type -> nucleus.Ext (its
name and binary form).  Parameters take the same types (and
datetime.timedelta for intervals, bytearray for bytea, an ipaddress
address for an inet, a float32 numpy array for a vector, a dict for json —
or nucleus.Json(x) to send any value as json, a list or a string too).

The connection runs each statement in its own transaction unless a
transaction block is open (``BEGIN`` or ``with conn.transaction()``).
"""

import array as _array
from collections import deque as _deque
import datetime as _dt
import sys as _sys
import base64 as _b64
import decimal as _decimal
import hashlib as _hashlib
import hmac as _hmac
import ipaddress as _ip
import json as _json
import os as _os
import re as _re
import socket as _socket
import ssl as _ssl
import struct as _struct
import threading as _threading
import uuid as _uuid
from dataclasses import dataclass as _dataclass
from dataclasses import field as _field

__all__ = [
    "connect", "open", "Database", "Connection", "Cursor", "Stream", "Batches", "Batch", "ColumnBatch",
    "Result", "Column", "Interval", "Ext", "Json", "SparseVector",
    "Collection", "UpdateResult", "Subscription",
    "Warning", "Error", "InterfaceError", "DatabaseError", "DataError",
    "OperationalError", "IntegrityError", "InternalError", "ProgrammingError",
    "NotSupportedError", "DEFAULT_PORT", "DEFAULT_FETCH",
    "Binary", "Date", "Time", "Timestamp", "DateFromTicks", "TimeFromTicks", "TimestampFromTicks",
    "Pool", "PoolTimeout", "PoolClosed", "set_backup_key",
]

apilevel = "2.0"
threadsafety = 1
paramstyle = "numeric"  # $1, $2, ...

# DB-API 2.0's type constructors: the Python values the driver binds.
Binary = bytes


def Date(year, month, day):
    return _dt.date(year, month, day)


def Time(hour, minute, second):
    return _dt.time(hour, minute, second)


def Timestamp(year, month, day, hour, minute, second):
    return _dt.datetime(year, month, day, hour, minute, second)


def DateFromTicks(ticks):
    return _dt.date.fromtimestamp(ticks)


def TimeFromTicks(ticks):
    return _dt.datetime.fromtimestamp(ticks).time()


def TimestampFromTicks(ticks):
    return _dt.datetime.fromtimestamp(ticks)


# 2: registered types (uuid, modules' types) arrive in their binary form;
# 3: smallint, integer, real, bytea, time, inet and cidr in theirs;
# 4: the password is proved by SCRAM-SHA-256, never sent; 5: errors carry
# a hint; 6: results stream, fetched in batches; 7: columnar results; 8: a
# subject's key presented (present_subject_key); 9: requests on a
# collection's documents (collection); 10: waiting on a stream
# (wait_stream, stream_of).
PROTOCOL_VERSION = 17
# A server's role (the Welcome, protocol version 12).
ROLE_PRIMARY = 0
ROLE_REPLICA = 1
ROLE_READ_ONLY = 2  # a primary taking no writes (no lease, stepped down; a witness)
DEFAULT_PORT = 20035
# Rows a stream asks the server for at a time.
DEFAULT_FETCH = 1000
# Rows a columnar batch holds when none is given.
DEFAULT_BATCH = 65536
# Bytes of statements a pipeline sends before it reads their replies: less
# than the sockets' buffers hold (DOCS.md section 10, Pipelining).
PIPELINE_WINDOW = 32 << 10

_EPOCH_DATE = _dt.date(2000, 1, 1)
_EPOCH = _dt.datetime(2000, 1, 1)
_EPOCH_TZ = _dt.datetime(2000, 1, 1, tzinfo=_dt.timezone.utc)
_TYPE_NAMES = {
    0: "unknown", 1: "boolean", 2: "bigint", 3: "double precision", 4: "text",
    5: "numeric", 6: "date", 7: "timestamp", 8: "timestamptz", 9: "interval",
    10: "array", 12: "smallint", 13: "integer", 14: "real", 15: "bytea",
    16: "time", 17: "character", 18: "inet", 19: "cidr",
}
_ENUM = 20
_DAY_US = 86_400_000_000
_EXT = 11


def _is_rollback(sql):
    """Whether ``sql`` is a ROLLBACK (or ABORT): what a lost transaction
    block's next statement may be."""
    m = _re.match(r"\s*([A-Za-z]+)", sql)
    return m is not None and m.group(1).lower() in ("rollback", "abort")


class Warning(Exception):  # noqa: A001 — DB-API 2.0's name
    """DB-API 2.0's warning class; nucleus raises none (a notice is not an
    exception)."""


class Error(Exception):
    """A nucleus error; ``code`` is the SQLSTATE (or None), ``hint`` what
    to do about it (or None): the name meant, the cast that would work."""

    def __init__(self, message, code=None, hint=None):
        super().__init__(f"{message} ({code})" if code else message)
        self.message = message
        self.code = code
        self.hint = hint


class InterfaceError(Error):
    """A problem with the driver or the connection itself."""


class DatabaseError(Error):
    """An error the server reported."""


class DataError(DatabaseError):
    """Bad data: SQLSTATE class 22."""


class OperationalError(DatabaseError):
    """Connection, authentication, serialization, cancellation: classes 08,
    28, 40, 57, …"""


class IntegrityError(DatabaseError):
    """A constraint: class 23."""


class InternalError(DatabaseError):
    """The transaction's state or the engine's own: classes 25 (a statement
    in a failed or the wrong kind of block), 2D, XX."""


class ProgrammingError(DatabaseError):
    """Syntax, names, types: class 42."""


class NotSupportedError(DatabaseError):
    """A feature nucleus does not have: 0A000."""


def _server_error(r):
    """The error an E message reports (its hint from protocol version 5)."""
    code, message = r.str(), r.str()
    hint = (r.str() or None) if r.at < len(r.b) else None
    cls = {
        "22": DataError, "23": IntegrityError, "42": ProgrammingError,
        "0A": NotSupportedError, "08": OperationalError,
        "28": OperationalError, "40": OperationalError, "57": OperationalError,
        "25": InternalError, "2D": InternalError, "XX": InternalError,
    }.get(code[:2], DatabaseError)
    return cls(message, code, hint)


@_dataclass(frozen=True)
class Interval:
    """An interval: months, days and microseconds, kept apart (a month is
    not a fixed number of days)."""

    months: int = 0
    days: int = 0
    microseconds: int = 0

    def to_timedelta(self):
        """As a timedelta; fails if there are months."""
        if self.months:
            raise ValueError("an interval with months has no fixed length")
        return _dt.timedelta(days=self.days, microseconds=self.microseconds)


@_dataclass(frozen=True)
class Ext:
    """A value of a registered type this driver has no Python type for:
    the type's name and the value's binary (canonical) form."""

    type_name: str
    data: bytes


class Json:
    """A value to send as ``json``: a ``dict`` goes as json by itself; a
    list goes as an array, a string as text, unless wrapped —
    ``Json([1, 2])``, ``Json("a")``."""

    __slots__ = ("value",)

    def __init__(self, value):
        self.value = value

    def __eq__(self, other):
        return isinstance(other, Json) and self.value == other.value

    def __repr__(self):
        return f"Json({self.value!r})"


def _json_bytes(v):
    """A value's json text, as UTF-8."""
    return _json.dumps(v, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


@_dataclass(frozen=True)
class SparseVector:
    """A ``sparsevec``: its dimensions and its non-zero components —
    positions from 0, ascending, each with its value (the text form counts
    from 1: ``{1:0.5,4:2}/10``).  ``SparseVector.of({0: 0.5, 3: 2}, 10)``
    from a dict, ``to_dict()``, ``to_list()`` the dense components."""

    dims: int
    indices: tuple
    values: tuple

    @classmethod
    def of(cls, components, dims):
        """From a dict of position (from 0) to value; zeros left out."""
        pairs = sorted((int(i), float(v)) for i, v in components.items() if v != 0)
        return cls(int(dims), tuple(i for i, _ in pairs), tuple(v for _, v in pairs))

    def to_dict(self):
        return dict(zip(self.indices, self.values))

    def to_list(self):
        out = [0.0] * self.dims
        for i, v in zip(self.indices, self.values):
            out[i] = v
        return out

    def __str__(self):
        body = ",".join(f"{i + 1}:{_shortest(v)}" for i, v in zip(self.indices, self.values))
        return "{" + body + "}/" + str(self.dims)


def _shortest(v):
    """A float32's shortest digits, as nucleus prints it."""
    r = repr(_real(_struct.pack("<f", v)))
    return r[:-2] if r.endswith(".0") else r


def _sparse_bytes(v):
    """A sparse vector's binary form: dimensions, count, positions, values."""
    if len(v.indices) != len(v.values):
        raise InterfaceError("a sparse vector's indices and values differ in number")
    n = len(v.indices)
    return _struct.pack(f"<II{n}I{n}f", v.dims, n, *v.indices, *v.values)


def _sparse_of(data):
    dims, n = _struct.unpack_from("<II", data)
    if len(data) != 8 + 8 * n:
        return None
    return SparseVector(dims, _struct.unpack_from(f"<{n}I", data, 8),
                        tuple(_real(data[8 + 4 * n + 4 * k:12 + 4 * n + 4 * k]) for k in range(n)))


@_dataclass(frozen=True)
class Column:
    """A result column: its name and type name."""

    name: str
    type: str
    # The protocol's type tag (tells an enum from a registered type).
    tag: int = _field(default=0, compare=False, repr=False)


@_dataclass
class Result:
    """One statement's result."""

    columns: list
    rows: list
    command: str
    count: int

    def records(self):
        """The rows as dicts by column name."""
        names = [c.name for c in self.columns]
        return [dict(zip(names, r)) for r in self.rows]


# ------------------------------------------------------------------ values

def _frame(kind, body):
    return kind + _struct.pack("<I", len(body)) + bytes(body)


def _server(s):
    """``host``, ``host:port``, ``[v6]``, ``[v6]:port`` → (host, port)."""
    if s.startswith("["):
        end = s.index("]")
        rest = s[end + 1:]
        return s[1:end], int(rest[1:]) if rest.startswith(":") else DEFAULT_PORT
    host, sep, port = s.rpartition(":")
    return (host, int(port)) if sep and port.isdigit() and ":" not in host else (s, DEFAULT_PORT)


def _put_str(out, s):
    b = s.encode("utf-8")
    out += _struct.pack("<I", len(b))
    out += b


def _encode(out, v):
    if v is None:
        out.append(0)
    elif isinstance(v, bool):
        out += bytes([1, 1 if v else 0])
    elif isinstance(v, int):
        if not -(1 << 63) <= v < (1 << 63):
            raise DataError("integer out of range for bigint", "22003")
        out.append(2)
        out += _struct.pack("<q", v)
    elif isinstance(v, float):
        out.append(3)
        out += _struct.pack("<d", v)
    elif isinstance(v, str):
        out.append(4)
        _put_str(out, v)
    elif isinstance(v, _decimal.Decimal):
        if not v.is_finite():
            raise DataError("NaN and infinity are not numeric values", "22003")
        sign, digits, exp = v.as_tuple()
        mantissa = int("".join(map(str, digits)) or "0")
        if exp > 0:
            mantissa *= 10 ** exp
            exp = 0
        if sign:
            mantissa = -mantissa
        out.append(5)
        out += (mantissa & ((1 << 128) - 1)).to_bytes(16, "little")
        out.append(-exp)
    elif isinstance(v, _dt.datetime):
        if v.tzinfo is None:
            out.append(7)
            delta = v - _EPOCH
        else:
            out.append(8)
            delta = v - _EPOCH_TZ
        out += _struct.pack("<q", (delta.days * 86400 + delta.seconds) * 1_000_000 + delta.microseconds)
    elif isinstance(v, _dt.date):
        out.append(6)
        out += _struct.pack("<i", (v - _EPOCH_DATE).days)
    elif isinstance(v, _dt.time):
        out.append(16)
        out += _struct.pack("<q", ((v.hour * 60 + v.minute) * 60 + v.second) * 1_000_000 + v.microsecond)
    elif isinstance(v, (bytes, bytearray, memoryview)):
        data = bytes(v)
        out.append(15)
        out += _struct.pack("<I", len(data))
        out += data
    elif isinstance(v, (_ip.IPv4Interface, _ip.IPv6Interface)):
        # (Before addresses: an interface is a kind of address.)
        _encode_net(out, 18, v.ip, v.network.prefixlen)
    elif isinstance(v, (_ip.IPv4Address, _ip.IPv6Address)):
        _encode_net(out, 18, v, v.max_prefixlen)
    elif isinstance(v, (_ip.IPv4Network, _ip.IPv6Network)):
        _encode_net(out, 19, v.network_address, v.prefixlen)
    elif isinstance(v, _dt.timedelta):
        out.append(9)
        out += _struct.pack("<iiq", 0, v.days, v.seconds * 1_000_000 + v.microseconds)
    elif isinstance(v, Interval):
        out.append(9)
        out += _struct.pack("<iiq", v.months, v.days, v.microseconds)
    elif isinstance(v, _uuid.UUID):
        _encode_ext(out, "uuid", v.bytes)
    elif _is_vector(v):
        _encode_ext(out, "vector", _vector_bytes(v))
    elif isinstance(v, SparseVector):
        _encode_ext(out, "sparsevec", _sparse_bytes(v))
    elif isinstance(v, Ext):
        _encode_ext(out, v.type_name, v.data)
    elif isinstance(v, Json):
        _encode_ext(out, "json", _json_bytes(v.value))
    elif isinstance(v, dict):
        _encode_ext(out, "json", _json_bytes(v))
    elif isinstance(v, (list, tuple)):
        out.append(10)
        out += _struct.pack("<I", len(v))
        for item in v:
            _encode(out, item)
    else:
        raise InterfaceError(f"cannot send a {type(v).__name__} as a nucleus value")


def _is_vector(v):
    """An ``array('f')``, or a one-dimensional float32 numpy array."""
    if isinstance(v, _array.array):
        return v.typecode == "f"
    dtype = getattr(v, "dtype", None)
    return dtype is not None and str(dtype) == "float32" and getattr(v, "ndim", 0) == 1


def _vector_bytes(v):
    """A vector's binary form: little-endian float32s."""
    if isinstance(v, _array.array):
        if _sys.byteorder == "big":
            v = _array.array("f", v)
            v.byteswap()
        return v.tobytes()
    return v.astype("<f4").tobytes()


def _vector_of(data):
    """A vector from its binary form, as ``array('f')``."""
    a = _array.array("f")
    a.frombytes(data)
    if _sys.byteorder == "big":
        a.byteswap()
    return a


def _encode_net(out, tag, addr, bits):
    out.append(tag)
    out += bytes([addr.version, bits])
    out += addr.packed


def _real(bits):
    """A real (its 4 bytes) as the float of its shortest digits."""
    (f,) = _struct.unpack("<f", bits)
    if f != f or f in (float("inf"), float("-inf")):
        return f
    for digits in range(1, 10):
        s = "%.*g" % (digits, f)
        if _struct.pack("<f", float(s)) == bits:
            return float(s)
    return f


def _encode_ext(out, name, data):
    out.append(_EXT)
    _put_str(out, name)
    out += _struct.pack("<I", len(data))
    out += data


class _Reader:
    def __init__(self, b, json_text=False):
        self.b = b
        self.at = 0
        # json as its text, not decoded (Connection.json_as_text).
        self.json_text = json_text

    def take(self, n):
        if self.at + n > len(self.b):
            raise InterfaceError("message too short")
        s = self.b[self.at:self.at + n]
        self.at += n
        return s

    def u8(self):
        return self.take(1)[0]

    def unpack(self, fmt):
        return _struct.unpack(fmt, self.take(_struct.calcsize(fmt)))

    def str(self):
        (n,) = self.unpack("<I")
        return self.take(n).decode("utf-8")

    def value(self):
        tag = self.u8()
        if tag == 0:
            return None
        if tag == 1:
            return self.u8() != 0
        if tag == 2:
            return self.unpack("<q")[0]
        if tag == 3:
            return self.unpack("<d")[0]
        if tag == 4:
            return self.str()
        if tag == 5:
            mantissa = int.from_bytes(self.take(16), "little", signed=True)
            scale = self.u8()
            return _decimal.Decimal(mantissa).scaleb(-scale)
        if tag == 6:
            return _EPOCH_DATE + _dt.timedelta(days=self.unpack("<i")[0])
        if tag == 7:
            return _EPOCH + _dt.timedelta(microseconds=self.unpack("<q")[0])
        if tag == 8:
            return _EPOCH_TZ + _dt.timedelta(microseconds=self.unpack("<q")[0])
        if tag == 9:
            months, days, micros = self.unpack("<iiq")
            return Interval(months, days, micros)
        if tag == 10:
            (n,) = self.unpack("<I")
            return [self.value() for _ in range(n)]
        if tag == 12:
            return self.unpack("<h")[0]
        if tag == 13:
            return self.unpack("<i")[0]
        if tag == 14:
            return _real(self.take(4))
        if tag == 15:
            (n,) = self.unpack("<I")
            return bytes(self.take(n))
        if tag == 16:
            (us,) = self.unpack("<q")
            if us >= _DAY_US:
                return _dt.time.max
            s, us = divmod(us, 1_000_000)
            m, s = divmod(s, 60)
            return _dt.time(m // 60, m % 60, s, us)
        if tag in (18, 19):
            family, bits = self.u8(), self.u8()
            addr = _ip.ip_address(bytes(self.take(4 if family == 4 else 16)))
            if tag == 18:
                return _ip.ip_interface(f"{addr}/{bits}")
            return _ip.ip_network(f"{addr}/{bits}")
        if tag == _EXT:
            name = self.str()
            (n,) = self.unpack("<I")
            data = bytes(self.take(n))
            if name == "uuid" and n == 16:
                return _uuid.UUID(bytes=data)
            if name == "vector":
                return _vector_of(data)
            if name == "json":
                return data.decode("utf-8") if self.json_text else _json.loads(data)
            if name == "sparsevec" and n >= 8:
                sv = _sparse_of(data)
                if sv is not None:
                    return sv
            return Ext(name, data)
        raise InterfaceError(f"unknown value tag {tag}")


# -------------------------------------------------------------- connection

def _der(b):
    """One DER element: (tag, contents, the rest)."""
    tag, n, i = b[0], b[1], 2
    if n & 0x80:
        k = n & 0x7F
        n, i = int.from_bytes(b[2:2 + k], "big"), 2 + k
    return tag, b[i:i + n], b[i + n:]


# Signature algorithm OIDs (DER) → the hash of their tls-server-end-point
# (RFC 5929: SHA-256 for MD5 and SHA-1).
_END_POINT_HASHES = {
    bytes.fromhex("2a864886f70d010104"): "sha256",  # md5WithRSA
    bytes.fromhex("2a864886f70d010105"): "sha256",  # sha1WithRSA
    bytes.fromhex("2a864886f70d01010b"): "sha256",
    bytes.fromhex("2a864886f70d01010c"): "sha384",
    bytes.fromhex("2a864886f70d01010d"): "sha512",
    bytes.fromhex("2a8648ce3d0401"): "sha256",  # ecdsa-with-SHA1
    bytes.fromhex("2a8648ce3d040302"): "sha256",
    bytes.fromhex("2a8648ce3d040303"): "sha384",
    bytes.fromhex("2a8648ce3d040304"): "sha512",
}


def _server_end_point(cert):
    """A certificate's tls-server-end-point value, or None."""
    try:
        _, body, _ = _der(cert)
        _, _, rest = _der(body)  # the to-be-signed part
        _, algorithm, _ = _der(rest)
        _, oid, _ = _der(algorithm)
    except IndexError:
        return None
    name = _END_POINT_HASHES.get(bytes(oid))
    return _hashlib.new(name, cert).digest() if name else None


class _Scram:
    """The client's side of a SCRAM-SHA-256 exchange (RFC 5802); over TLS
    bound to the session (SCRAM-SHA-256-PLUS) when the server offers it, else
    saying it could have been ("y"), so a stripped offer is caught."""

    def __init__(self, password, binding=None, offered=False):
        self.password = password.encode("utf-8")
        self.bare = "n=,r=" + _b64.b64encode(_os.urandom(18)).decode()
        self.gs2, self.binding = b"n,,", b""
        if binding is not None:
            if offered:
                self.gs2, self.binding = b"p=tls-server-end-point,,", binding
            else:
                self.gs2 = b"y,,"

    def first(self):
        return self.gs2.decode() + self.bare

    def respond(self, server_first):
        attrs = dict(p.split("=", 1) for p in server_first.split(","))
        nonce, salt, iterations = attrs["r"], _b64.b64decode(attrs["s"]), int(attrs["i"])
        # More iterations than a second's work: a server holding the
        # client in the key derivation (the engine's SCRAM_MAX_ITERATIONS).
        if (
            not nonce.startswith(self.bare[5:])
            or len(nonce) == len(self.bare) - 5
            or not 0 < iterations <= 1_000_000
        ):
            raise InterfaceError("malformed SCRAM message")
        salted = _hashlib.pbkdf2_hmac("sha256", self.password, salt, iterations)
        client_key = _hmac.new(salted, b"Client Key", "sha256").digest()
        stored = _hashlib.sha256(client_key).digest()
        self.server_key = _hmac.new(salted, b"Server Key", "sha256").digest()
        without_proof = "c=" + _b64.b64encode(self.gs2 + self.binding).decode() + ",r=" + nonce
        self.auth = f"{self.bare},{server_first},{without_proof}".encode()
        signature = _hmac.new(stored, self.auth, "sha256").digest()
        proof = bytes(a ^ b for a, b in zip(client_key, signature))
        return without_proof + ",p=" + _b64.b64encode(proof).decode()

    def verify(self, server_final):
        want = _hmac.new(self.server_key, self.auth, "sha256").digest()
        if not _hmac.compare_digest(_b64.b64decode(server_final[2:]), want):
            raise InterfaceError("the server could not prove it knows the password")


def _open_socket(host, port, timeout, tls, name):
    """A connected socket: to ``host``'s Unix socket when it is a path,
    else over TCP, with TLS (its certificate checked for ``name``) if
    ``tls`` asks for it."""
    secure, ca, verify, cert, key = tls
    if isinstance(host, str) and host.startswith("/"):
        # The server's Unix socket (``nucleus server --socket``), on this
        # machine: no TLS there.
        if secure:
            raise InterfaceError("TLS is not offered on a Unix socket")
        sock = _socket.socket(_socket.AF_UNIX, _socket.SOCK_STREAM)
        try:
            sock.settimeout(timeout)
            sock.connect(host)
        except OSError:
            sock.close()
            raise
        return sock
    sock = _socket.create_connection((host, port), timeout=timeout)
    try:
        sock.setsockopt(_socket.IPPROTO_TCP, _socket.TCP_NODELAY, 1)
        if secure:
            # The handshake starts at once; the server sees it (DOCS §10).
            ctx = _ssl.create_default_context(cafile=ca)
            if not verify:
                ctx.check_hostname = False
                ctx.verify_mode = _ssl.CERT_NONE
            if cert is not None:
                ctx.load_cert_chain(cert, key)
            sock = ctx.wrap_socket(sock, server_hostname=name)
    except OSError:
        sock.close()
        raise
    return sock


class CancelToken:
    """Cancels one statement of a connection (``Connection.cancel_token``),
    from any thread."""

    def __init__(self, dial, session, secret, request):
        self._dial = dial
        self._body = (_struct.pack("<HI", PROTOCOL_VERSION, session) + secret
                      + _struct.pack("<Q", request))

    def cancel(self):
        """Asks the server to stop the statement, over a connection of its
        own.  True: it was still to be answered, and ends with ``57014``
        (``OperationalError``) unless it finishes first; False: it had
        ended, and nothing is stopped — never the statement after it."""
        try:
            sock = self._dial()
        except OSError as e:
            raise OperationalError(f"cannot connect to cancel the statement: {e}", "08001") from e
        try:
            sock.sendall(_frame(b"q", self._body))
            got = bytearray()
            while len(got) < 5 or len(got) < 5 + _struct.unpack_from("<I", got, 1)[0]:
                chunk = sock.recv(4096)
                if not chunk:
                    raise OperationalError("the cancellation was not answered", "08006")
                got += chunk
        except OSError as e:
            raise OperationalError(f"the cancellation was not answered: {e}", "08006") from e
        finally:
            sock.close()
        r = _Reader(bytes(got[5:]))
        if got[:1] == b"E":
            raise _server_error(r)
        r.str()
        return r.unpack("<Q")[0] != 0


class Connection:
    """A connection to a nucleus server, or to a database in this process
    (see ``connect``)."""

    # True: a json value comes as its text, for a caller that decodes it
    # itself — Django's JSONField, with its own decoder (django-nucleus).
    json_as_text = False

    def __init__(self, host="127.0.0.1", port=DEFAULT_PORT, user="nucleus",
                 password="nucleus", database="nucleus", timeout=10.0,
                 client_name="nucleus-python", tls=False, tls_ca=None,
                 tls_verify=True, tls_cert=None, tls_key=None, token=None,
                 _stream=None, hosts=None, target="primary", load_balance=False,
                 failover_timeout=30.0):
        # A Database this connection closes with it (``open``).
        self._owned = None
        self.role = None  # ROLE_*, from protocol version 12
        self.last_commit = 0  # the newest commit token a Ready brought
        self._broken = False
        # It failed inside a transaction block: the next statement is
        # refused (08007), not run alone on another server.
        self._lost = False
        self._again = None  # the settings, with several servers
        self._dial = None  # a second connection to its server (cancel_token)
        self._secret = None  # the session's, for it (protocol version 17)
        self._requests = 0  # Q, O, w and k messages sent, as the server counts
        self.server_host, self.server_port = host, port
        if hosts or target != "primary":
            self._cluster(dict(host=host, port=port, user=user, password=password,
                               database=database, timeout=timeout, client_name=client_name,
                               tls=tls, tls_ca=tls_ca, tls_verify=tls_verify, tls_cert=tls_cert,
                               tls_key=tls_key, token=token, hosts=hosts, target=target,
                               load_balance=load_balance, failover_timeout=failover_timeout))
            return
        if _stream is not None:
            self._sock = _stream
        else:
            try:
                tls_settings = (tls or tls_ca is not None, tls_ca, tls_verify, tls_cert, tls_key)
                self._sock = _open_socket(host, port, timeout, tls_settings, host)
                # For a cancellation: the address reached, not its name.
                at, on = ((host, port) if isinstance(host, str) and host.startswith("/")
                          else self._sock.getpeername()[:2])
                self._dial = lambda: _open_socket(at, on, timeout or 10.0, tls_settings, host)
            except OSError as e:
                raise OperationalError(f"cannot connect to {host}:{port}: {e}", "08001") from e
        self._sock.settimeout(None)
        self._buf = bytearray()
        self._version = PROTOCOL_VERSION
        self._active = None  # a Stream the server is still sending
        self._copy_pending = None  # a message read starting a COPY that did not begin
        self.status = 0  # 0 idle, 1 in a transaction block, 2 failed block
        hello = bytearray(_struct.pack("<H", PROTOCOL_VERSION))
        for s in (user, database, "", client_name):
            _put_str(hello, s)
        self._send(b"H", hello)
        scram, proven = None, False
        while True:
            kind, body = self._read()
            r = _Reader(body)
            if kind == b"A":
                msg = r.str()
                if scram is None and token is not None:
                    # OAUTHBEARER's initial response (RFC 7628).
                    if "OAUTHBEARER" not in msg.split(" "):
                        raise InterfaceError("the server does not take bearer tokens")
                    out = bytearray()
                    _put_str(out, f"n,,\x01auth=Bearer {token}\x01\x01")
                    self._send(b"a", out)
                    continue
                if scram is None and "PLAIN" in msg.split(" ") and "SCRAM-SHA-256" not in msg.split(" "):
                    # A directory checks this role's password: the password
                    # itself (RFC 4616), never without TLS.
                    if not isinstance(self._sock, _ssl.SSLSocket):
                        raise InterfaceError("the server asks for the password itself, which needs TLS")
                    out = bytearray()
                    _put_str(out, f"\0{user}\0{password or ''}")
                    self._send(b"a", out)
                    continue
                if scram is None:
                    offered = msg.split(" ")
                    if "SCRAM-SHA-256" not in offered:
                        raise InterfaceError(f"unsupported authentication {msg!r}")
                    binding = None
                    if isinstance(self._sock, _ssl.SSLSocket):
                        cert = self._sock.getpeercert(binary_form=True)
                        binding = _server_end_point(cert) if cert else None
                    scram = _Scram(password or "", binding, "SCRAM-SHA-256-PLUS" in offered)
                    reply = scram.first()
                elif msg.startswith("v="):
                    scram.verify(msg)
                    proven = True
                    reply = None
                else:
                    reply = scram.respond(msg)
                if reply is not None:
                    out = bytearray()
                    _put_str(out, reply)
                    self._send(b"a", out)
            elif kind == b"W":
                # A server that asked for the password proves it knows it, or
                # it is another's (RFC 5802 §5).
                if scram is not None and not proven:
                    self._sock.close()
                    raise InterfaceError("the server could not prove it knows the password")
                (self._version,) = r.unpack("<H")
                self.server_version = r.str()
                (self.session_id,) = r.unpack("<I")
                if self._version >= 12:
                    (self.role,) = r.unpack("<B")
                if self._version >= 17:
                    self._secret = bytes(r.take(16))
            elif kind == b"R":
                self._ready(body)
                return
            elif kind == b"E":
                error = _server_error(r)
                self._sock.close()
                raise error
            else:
                raise InterfaceError(f"unexpected message {kind!r}")

    def _ready(self, body):
        """A Ready: the transaction status — and, from version 12, the
        session's commit token."""
        self.status = body[0]
        if len(body) >= 9:
            (t,) = _struct.unpack_from("<Q", body, 1)
            self.last_commit = max(self.last_commit, t)

    def _cluster(self, settings):
        """Settles on the first of the servers that is what the target asks
        for (PLAN.md §M17.5 R5), taking its connection's state as its own."""
        target = settings["target"] or "primary"
        if target not in ("primary", "any", "replica", "prefer-replica"):
            raise ProgrammingError(f"target {target!r}: primary, any, replica or prefer-replica",
                                   "22023")
        servers = [(settings["host"], settings["port"])]
        for one in (settings["hosts"] or "").split(","):
            if one.strip():
                servers.append(_server(one.strip()))
        if settings["load_balance"]:
            import random
            random.shuffle(servers)
        last = OperationalError("no server to connect to", "08006")
        fallback = None
        single = {k: v for k, v in settings.items()
                  if k not in ("hosts", "target", "load_balance", "failover_timeout")}
        for host, port in servers:
            try:
                c = Connection(**{**single, "host": host, "port": port})
            except Error as e:
                last = e
                continue
            role = ROLE_PRIMARY if c.role is None else c.role
            if (target == "any" or (target == "primary" and role == ROLE_PRIMARY)
                    or (target in ("replica", "prefer-replica") and role == ROLE_REPLICA)):
                if fallback is not None:
                    fallback.close()
                break
            if target == "prefer-replica" and role == ROLE_PRIMARY and fallback is None:
                fallback = c
                continue
            what = {ROLE_REPLICA: "a replica", ROLE_PRIMARY: "a primary"}.get(
                role, "a primary taking no writes")
            last = OperationalError(f"{host}:{port} is {what}", "08006")
            c.close()
        else:
            if fallback is None:
                raise last
            c = fallback
        token = self.last_commit
        self.__dict__.update(c.__dict__)
        c._sock = None  # its socket is this one's now
        self._again = settings
        self.last_commit = max(token, self.last_commit)

    def reconnect(self):
        """Connects anew to the server the target asks for, looking for up
        to ``failover_timeout`` seconds (a replica being elected).  What
        the session set does not come along; the commit token does."""
        import time
        if self._again is None:
            raise InterfaceError("reconnect: the connection was made with one host")
        until = time.monotonic() + self._again["failover_timeout"]
        wait = 0.05
        old = self._sock
        while True:
            try:
                self._cluster(self._again)
                break
            except Error:
                if time.monotonic() + wait >= until:
                    raise
                time.sleep(wait)
                wait = min(wait * 2, 1.0)
        if old is not None:
            try:
                old.close()
            except OSError:
                pass
        self._broken = self._lost = False

    def _failed(self, e, idle):
        """The connection failed (``e``): the next statement connects anew
        — refused, when a transaction block went with it."""
        self._broken = True
        self._lost = not idle
        if isinstance(e, OperationalError):
            return e
        return OperationalError(f"connection lost: {e}", "08006")

    def cancel_token(self):
        """What cancels the *next* statement sent on this connection, from
        another thread while it runs::

            token = db.cancel_token()
            threading.Timer(5, token.cancel).start()
            db.execute("SELECT ...")      # OperationalError 57014

        Taken before the statement, it names that one alone: used late it
        stops nothing, used early the statement ends as it starts.  The
        connection goes on after (a transaction block has failed, as after
        any error).  ``NotSupportedError`` where there is no way to: a
        server older than protocol version 17."""
        if self._dial is None or self._secret is None:
            raise NotSupportedError("this connection's statements cannot be cancelled", "0A000")
        return CancelToken(self._dial, self.session_id, self._secret, self._requests + 1)

    def wait_commit(self, token, timeout_ms):
        """Waits until this server's snapshot has commit ``token``, at most
        ``timeout_ms``: whether it does."""
        return bool(self.query("SELECT nc_wait_commit($1, $2)", (token, timeout_ms))[-1].rows[0][0])

    def _send(self, kind, body):
        if kind in (b"Q", b"O", b"w", b"k"):
            self._requests += 1
        self._sock.sendall(_frame(kind, body))

    def _fill(self, n):
        while len(self._buf) < n:
            chunk = self._sock.recv(65536)
            if not chunk:
                raise OperationalError("the server closed the connection", "08006")
            self._buf += chunk

    def _read(self):
        self._fill(5)
        kind = bytes(self._buf[:1])
        (n,) = _struct.unpack("<I", self._buf[1:5])
        self._fill(5 + n)
        body = bytes(self._buf[5:5 + n])
        del self._buf[:5 + n]
        return kind, body

    def query(self, sql, params=(), text=False):
        """Runs ``sql`` (several statements allowed without parameters).
        Returns a list with each statement's ``Result``; a failing
        statement raises its error, whose ``results`` holds the statements
        before it.

        With several servers (``hosts``), outside a transaction block: a
        statement a former primary refused (25006) or whose connection
        failed before it was sent runs again on the server found anew; one
        whose connection died while it ran raises (its outcome unknown),
        and the next statement connects anew.  Inside a transaction block,
        a failed connection took the transaction with it: the next
        statement connects anew but is refused (08007, its work is gone) —
        but a ROLLBACK, which has nothing left to undo — and the one after
        runs."""
        fmt = 1 if text else 0
        if self._again is None:
            self._send_query(sql, params, fmt, 0)
            results, error = self._replies()
        else:
            if self._lost:
                # Its transaction went with the connection: not run alone
                # on the new server (but a ROLLBACK).
                self.reconnect()
                if not _is_rollback(sql):
                    raise OperationalError(
                        "the connection was lost inside a transaction block: its work is gone",
                        "08007")
            if self._broken:
                self.reconnect()
            idle = self.status == 0
            try:
                self._send_query(sql, params, fmt, 0)
            except OSError as e:
                if not idle:
                    raise self._failed(e, idle) from e
                # Not sent: nothing ran.
                self.reconnect()
                self._send_query(sql, params, fmt, 0)
            try:
                results, error = self._replies()
            except (OSError, OperationalError) as e:
                lost = self._failed(e, idle)
                if lost is e:
                    raise
                raise lost from e
            if (error is not None and idle and not results and error.code == "25006"
                    and (self._again["target"] or "primary") == "primary"):
                # The first statement refused by a former primary.
                self.reconnect()
                self._send_query(sql, params, fmt, 0)
                results, error = self._replies()
        if error is not None:
            error.results = results
            raise error
        return results

    def pipeline(self, statements):
        """Runs each of ``statements`` — ``(sql, params)`` pairs, or SQL
        alone — sent without waiting for the replies before (pipelined):
        a round trip for many.  Returns a list with, in each statement's
        place, its ``Result`` (a text of several statements: its last
        one's) or its error (an ``Error``, not raised).  Each runs as if
        sent alone: one that fails does not stop the rest (inside a
        transaction block the rest fail as the block has).  No ``COPY
        FROM STDIN``.  They go out ``PIPELINE_WINDOW`` bytes at a time, the
        replies read before more is sent, so neither side waits on the
        other's writes."""
        if self._active is not None:
            self._active._yield()
        out = []
        pending = iter(statements)
        nxt = next(pending, None)
        while nxt is not None:
            window, n = bytearray(), 0
            while nxt is not None:
                sql, params = (nxt, ()) if isinstance(nxt, str) else nxt
                m = _frame(b"Q", self._query_body(sql, params, 0, 0))
                if n > 0 and len(window) + len(m) > PIPELINE_WINDOW:
                    break
                window += m
                n += 1
                nxt = next(pending, None)
            self._requests += n
            self._sock.sendall(window)
            for _ in range(n):
                results, error = self._replies()
                if error is not None:
                    error.results = results
                    out.append(error)
                else:
                    out.append(results[-1] if results else Result([], [], "", 0))
        return out

    def execute_many(self, sql, rows):
        """Runs ``sql`` once for each of ``rows`` (its parameters),
        pipelined, all or none: outside a transaction block in one of their
        own (one commit for all), inside one in it.  Returns the rows
        affected or returned, all told; the first failure raises — and
        nothing it ran outside a block stays (a block it ran in has
        failed)."""
        rows = list(rows)
        if not rows:
            return 0
        own = self.status == 0
        statements = [(sql, r) for r in rows]
        if own:
            statements = [("BEGIN", ())] + statements + [("COMMIT", ())]
        count = 0
        for r in self.pipeline(statements):
            if isinstance(r, Error):
                raise r
            count += r.count
        return count

    def _replies(self):
        """The replies to one Query, up to Ready: the results, and the
        error that ended them (or None)."""
        results, error = [], None
        columns, rows = None, []
        while True:
            kind, payload = self._read()
            r = _Reader(payload, self.json_as_text)
            if kind == b"C":
                columns = _columns(r)
                rows = []
            elif kind == b"D":
                # A value Python cannot hold fails the query, its replies
                # read to the end all the same (else the next query would
                # read this one's).
                try:
                    rows.append(_row(r, columns))
                except DataError as e:
                    if error is None:
                        error = e
            elif kind == b"K":
                command = r.str()
                (count,) = r.unpack("<Q")
                results.append(Result(columns or [], rows if columns is not None else [], command, count))
                columns, rows = None, []
            elif kind == b"E":
                if error is None:
                    error = _server_error(r)
            elif kind == b"I":
                self._refuse_copy()
            elif kind == b"R":
                self._ready(payload)
                return results, error
            else:
                raise InterfaceError(f"unexpected message {kind!r}")

    def _send_query(self, sql, params, format, fetch):
        # A stream left unfinished is closed first: one result at a time.
        if self._active is not None:
            self._active._yield()
        self._send(b"Q", self._query_body(sql, params, format, fetch))

    def _query_body(self, sql, params, format, fetch):
        body = bytearray()
        _put_str(body, sql)
        body.append(format)
        if self._version >= 6:
            body += _struct.pack("<I", fetch)
        body += _struct.pack("<H", len(params))
        for p in params:
            _encode(body, p)
        return body

    def _refuse_copy(self):
        out = bytearray()
        _put_str(out, "this call sends no data: use Connection.copy or load for COPY FROM STDIN")
        self._send(b"f", out)

    def copy(self, sql, data):
        """Runs ``COPY … FROM STDIN`` (``sql``) with ``data`` — bytes, a str, a
        binary or text file, or an iterable of such chunks — in the text or
        CSV format the statement names; the rows stored.  The load is one
        statement: a bad row stores nothing (its error names the line)."""
        if self._copy_start(sql) is None:
            return self._copy_end(None)
        try:
            for chunk in _chunks(data):
                if chunk:
                    self._send(b"d", chunk)
        except Exception as e:
            self._copy_fail(f"the client could not read its data: {e}")
            raise
        return self._copy_end(None)

    def load(self, table, data, columns=None):
        """Loads ``data`` into ``table`` in one statement (``COPY … FROM
        STDIN`` as columnar batches): a pandas DataFrame, a pyarrow Table or
        RecordBatch, a dict of columns (numpy arrays — masked ones for NULLs
        — or lists), or a sequence of rows.  ``columns`` names the table's
        columns the data fills (default: the data's own names; every column,
        in order, for rows).  numpy columns of numbers, dates, timestamps
        and times are sent without a Python object per value.  Returns the
        rows stored; a bad row stores nothing."""
        names, cols, n = _columns_of(data, columns)
        target = f" ({', '.join(_ident(c) for c in names)})" if names else ""
        announced = self._copy_start(f"COPY {_ident(table, dotted=True)}{target} FROM STDIN")
        if announced is None:
            return self._copy_end(None)
        try:
            if len(announced) != len(cols):
                raise ProgrammingError(f"{len(cols)} columns of data for {len(announced)} columns")
            step = DEFAULT_BATCH
            for start in range(0, n, step):
                self._send(b"B", _encode_batch(announced, cols, start, min(n, start + step)))
        except Exception as e:
            self._copy_fail(f"the client could not send its data: {e}")
            raise
        return self._copy_end(None)

    def _copy_start(self, sql):
        """Sends a COPY; the columns its data holds, or None when it ended
        without taking data (an error, read by ``_copy_end``)."""
        if self._version < 7:
            raise NotSupportedError("COPY FROM STDIN needs protocol version 7")
        self._send_query(sql, (), 0, 0)
        kind, payload = self._read()
        if kind == b"I":
            return _columns(_Reader(payload))
        self._copy_pending = (kind, payload)
        return None

    def _copy_fail(self, why):
        """Gives up a COPY whose data the client could not send: the
        server's answer (its error) is read, the client's own reported."""
        try:
            self._copy_end(why)
        except DatabaseError:
            pass

    def _copy_end(self, failed):
        pending, self._copy_pending = self._copy_pending, None
        if pending is None:
            if failed is None:
                self._send(b"e", b"")
            else:
                out = bytearray()
                _put_str(out, failed)
                self._send(b"f", out)
        count, error = 0, None
        while True:
            kind, payload = pending if pending is not None else self._read()
            pending = None
            r = _Reader(payload)
            if kind == b"K":
                r.str()
                (count,) = r.unpack("<Q")
            elif kind == b"E":
                error = _server_error(r)
            elif kind == b"R":
                self._ready(payload)
                if error is not None:
                    raise error
                return count
            elif kind not in (b"C", b"D"):
                raise InterfaceError(f"unexpected message {kind!r}")

    def stream(self, sql, params=(), fetch=DEFAULT_FETCH):
        """Runs one statement and returns a ``Stream`` of its rows, read as
        they arrive: the server sends ``fetch`` rows, then waits until they
        are read, so a result of any size takes a batch of memory.  Closing
        it early (or running another statement) stops the statement.  An
        error before the first row raises here; after rows, from the
        iteration."""
        return Stream(self, sql, list(params), fetch or DEFAULT_FETCH)

    def batches(self, sql, params=(), rows=DEFAULT_BATCH):
        """Runs one statement and returns its result as ``Batches``: ``Batch``
        after ``Batch`` of ``rows`` rows, a buffer per column, which become
        numpy or Arrow arrays without a Python object per value (protocol
        version 7).  The server waits for each batch to be read; closing
        early stops the statement."""
        if self._version < 7:
            raise NotSupportedError("columnar results need protocol version 7")
        return Batches(self, sql, list(params), rows or DEFAULT_BATCH)

    def numpy(self, sql, params=()):
        """The result as a dict of numpy arrays by column name (masked where
        a column has NULLs).  Needs numpy."""
        return self._numpy(sql, params)[0]

    def _numpy(self, sql, params):
        import numpy as np

        parts, names = {}, None
        with self.batches(sql, params) as bs:
            names = [c.name for c in bs.columns]
            for b in bs:
                for i, name in enumerate(names):
                    parts.setdefault(name, []).append(b.column(i).to_numpy())
        out = {}
        for i, name in enumerate(names):
            arrays = parts.get(name, [])
            if not arrays:
                out[name] = ColumnBatch._empty_numpy(bs.columns[i])
            elif any(isinstance(a, np.ma.MaskedArray) for a in arrays):
                out[name] = np.ma.concatenate(arrays)
            else:
                out[name] = np.concatenate(arrays)
        return out, bs.columns

    def arrow(self, sql, params=()):
        """The result as a ``pyarrow.Table``.  Needs pyarrow."""
        import pyarrow as pa

        with self.batches(sql, params) as bs:
            batches = [b.to_arrow() for b in bs]
            if batches:
                return pa.Table.from_batches(batches)
            return pa.table({c.name: pa.array([], type=_arrow_type(c)) for c in bs.columns})

    def pandas(self, sql, params=()):
        """The result as a ``pandas.DataFrame`` (through Arrow when pyarrow
        is there, else numpy).  Needs pandas."""
        import pandas as pd

        try:
            import pyarrow  # noqa: F401
        except ImportError:
            arrays, columns = self._numpy(sql, params)
            df = pd.DataFrame(arrays)
            # timestamptz in UTC, as through Arrow.
            for c in columns:
                if c.tag == 8:
                    df[c.name] = df[c.name].dt.tz_localize("UTC")
            return df
        return self.arrow(sql, params).to_pandas()

    def polars(self, sql, params=()):
        """The result as a ``polars.DataFrame``.  Needs polars and pyarrow."""
        import polars as pl

        return pl.from_arrow(self.arrow(sql, params))

    def execute(self, sql, params=()):
        """Runs one statement (or several, returning the last result)."""
        results = self.query(sql, params)
        return results[-1] if results else Result([], [], "", 0)

    # -------------------------------------------------------------- memory

    def remember(self, store, subject, content, *, kind=None, confidence=None,
                 expires=None, source=None, replaces=None):
        """Keeps a memory in a memory store (``CREATE MEMORY STORE``) for
        ``subject`` — ``REMEMBER``: merged into a current memory of the
        subject with the same or nearly the same text, else added.
        ``expires``: a ``datetime``, or an interval from now (a
        ``timedelta``, an ``Interval`` or a text such as ``"7 days"``).
        ``replaces``: the id of the memory this one contradicts, which is
        closed (kept as history).  Returns ``(id, action)``, the action
        being ``"inserted"``, ``"merged"`` or ``"replaced"``."""
        params = [content, subject]
        sql = f"REMEMBER $1 FOR $2 IN {_ident(store)}"
        def param(value, cast=None):
            params.append(value)
            return f"CAST(${len(params)} AS {cast})" if cast else f"${len(params)}"
        if kind is not None:
            sql += f" AS {param(kind)}"
        if confidence is not None:
            sql += f" CONFIDENCE {param(float(confidence))}"
        if isinstance(expires, _dt.datetime):
            sql += f" EXPIRES {param(expires)}"
        elif expires is not None:
            sql += f" EXPIRES now() + {param(expires, 'interval')}"
        if source is not None:
            sql += f" SOURCE {param(source)}"
        if replaces is not None:
            sql += f" REPLACING {param(str(replaces), 'text')}"
        row = self.execute(sql, params).rows[0]
        return row[0], row[1]

    def recall(self, store, subject, query, k=10):
        """The subject's current memories most relevant to ``query`` —
        full-text and semantic search fused — best first, as dicts: id,
        kind, content, confidence, seen, valid_from, source, created,
        last_seen, score, as_of (the commit read: a citation is an id and
        its as_of, read again by ``AS OF COMMIT``)."""
        return self.execute(
            f"SELECT * FROM recall({_literal(store)}, $1, $2, $3)",
            (subject, query, int(k)),
        ).records()

    def forget(self, store, id):
        """Deletes the memory ``id``; whether there was one."""
        r = self.execute(f"DELETE FROM {_ident(store)} WHERE id = CAST(CAST($1 AS text) AS uuid)", (str(id),))
        return r.count > 0

    def forget_subject(self, subject):
        """Erases every row of ``subject`` from every table with subject
        columns (``FORGET SUBJECT``; a memory store's ``subject`` is one,
        ``ALTER TABLE … SET SUBJECT (column)`` marks others) — all of them
        or, if any is out of reach, none — then scrubs the files of what
        held them.  Returns ``(erasure, rows, scrubbed, found)``: the
        erasure record's number (``nc_catalog.erasures``), the rows
        deleted, whether the scrub ran through and the places the search
        after it still found one of their values in (0 is the proof;
        ``None``: not searched)."""
        row = self.execute("FORGET SUBJECT CAST($1 AS text)", (str(subject),)).rows[0]
        return row[0], row[1], row[2], row[3]

    def present_subject_key(self, subject, secret):
        """Presents ``secret`` — 32 bytes only the user has (a passkey's PRF
        output, a device's key) — for ``subject``: this session then reads
        and writes the subject's sealed rows whose key its user holds
        (nucleus DOCS.md §8.40).  Sent as a message of its own, never as a
        statement's text; the server keeps it in the session's memory only.
        A secret that does not open the subject's key: ``OperationalError``
        (28000)."""
        self._subject_key(0, subject, secret)

    def hold_subject_key(self, subject, secret):
        """Gives ``subject``'s key into its user's keeping, wrapped under
        ``secret`` (32 bytes; an administrator's call): from then on only a
        session that presents it opens the subject's sealed rows."""
        self._subject_key(1, subject, secret)

    def _subject_key(self, action, subject, secret):
        secret = bytes(secret)
        if len(secret) != 32:
            raise ValueError("a subject's secret is 32 bytes")
        if self._version < 8:
            raise NotSupportedError(
                f"the server speaks version {self._version} of the protocol; subject keys need 8", "0A000", None)
        if self._active is not None:
            self._active._yield()
        body = bytearray([action])
        _put_str(body, str(subject))
        body += _struct.pack("<I", 32) + secret
        self._send(b"k", body)
        error = None
        while True:
            kind, reply = self._read()
            if kind == b"E":
                error = _server_error(_Reader(reply))
            elif kind == b"R":
                self._ready(reply)
                if error is not None:
                    raise error
                return
            else:
                raise InterfaceError(f"unexpected message {kind!r}")

    def collection(self, name):
        """A collection's documents (nucleus DOCS.md section 10,
        *Documents*): MongoDB's requests — ``find``, ``count``, ``insert``,
        ``update``, ``replace``, ``delete`` — each one message, run by the
        server as one statement in this connection's transaction."""
        return Collection(self, name)

    def _document(self, op, name, filter=None, body=None, sort=None, skip=0, limit=0, many=False, upsert=False):
        if self._version < 9:
            raise NotSupportedError(
                f"the server speaks version {self._version} of the protocol; document requests need 9",
                "0A000", None)
        if self._active is not None:
            self._active._yield()
        out = bytearray([op, (1 if many else 0) | (2 if upsert else 0)])
        _put_str(out, str(name))
        for part in (filter, body, sort):
            _put_str(out, _document_text(part))
        out += _struct.pack("<QQ", int(skip), int(limit))
        self._send(b"O", out)
        results, error = self._replies()
        if error is not None:
            raise error
        return results[-1]

    def stream_of(self, name):
        """A stream's entries (``CREATE STREAM``, nucleus DOCS.md section
        8.43): appended, consumed by a group in this connection's
        transaction, waited for — ``StreamOf``."""
        return StreamOf(self, name)

    def queue_of(self, name):
        """A task queue's tasks (``CREATE QUEUE``, nucleus DOCS.md section
        8.45): added, taken under a lease, finished with their work,
        failed — ``QueueOf``."""
        return QueueOf(self, name)

    def subscribe(self, sql, params=()):
        """Subscribes to a query (``SUBSCRIBE``, nucleus DOCS.md section
        8.47): its result now, kept by ``Subscription.changes`` as commits
        change it.  ``params`` are bound now.  Not inside a transaction."""
        return Subscription(self, sql, params)

    def wait_stream(self, stream, after, timeout_ms):
        """Waits until stream ``stream`` has an entry after ``after``, or
        ``timeout_ms`` has passed — one message, the server waiting
        without holding a transaction.  Returns the stream's newest
        ``seq``."""
        if self._version < 10:
            raise NotSupportedError(
                f"the server speaks version {self._version} of the protocol; waiting on a stream needs 10",
                "0A000", None)
        if self._active is not None:
            self._active._yield()
        out = bytearray()
        _put_str(out, str(stream))
        out += _struct.pack("<qI", int(after), int(timeout_ms))
        self._send(b"w", out)
        results, error = self._replies()
        if error is not None:
            raise error
        return results[-1].rows[0][0]

    def sync(self, server, wait_ms=None):
        """One round of sync (nucleus DOCS.md section 8.48) with this
        connection as the device — usually a database in this process — and
        ``server`` as the server: the device's request (``SYNC REQUEST``),
        the server's answer (``SYNC $1``), the answer applied here (``SYNC
        APPLY $1``).  With ``wait_ms``, a server with nothing to send waits
        up to that long for a change to the device's shapes.  A failure on
        the way loses nothing: run the round again.

        A large shape's first copy comes in parts: then this is as many
        exchanges as it takes, each part kept as it comes."""
        req = "SYNC REQUEST" if wait_ms is None else f"SYNC REQUEST WAIT {int(wait_ms)}"
        more = True
        while more:
            request = self.query(req, text=True)[-1].rows[0][0]
            answer = server.query("SYNC $1", (request,), text=True)[-1].rows[0][0]
            more = self.query("SYNC APPLY $1", (answer,))[-1].command == "SYNC APPLY MORE"
            req = "SYNC REQUEST"

    def sync_settle(self, server, rounds=10):
        """Rounds of ``sync`` until this device has nothing left to send
        (at most ``rounds``); whether it got there."""
        for _ in range(rounds):
            self.sync(server)
            if self.sync_pending() == 0:
                return True
        return False

    def sync_pending(self):
        """This device's writes not yet answered by the server."""
        return self.query("SELECT count(*) FROM nc_catalog.sync_outbox")[-1].rows[0][0]

    def cursor(self):
        return Cursor(self)

    def transaction(self):
        """``with conn.transaction():`` — BEGIN, then COMMIT, or ROLLBACK
        if the block raises."""
        return _Transaction(self)

    @property
    def in_transaction(self):
        return self.status != 0

    def commit(self):
        if self.status != 0:
            self.execute("COMMIT")

    def rollback(self):
        if self.status != 0:
            self.execute("ROLLBACK")

    def close(self):
        if self._sock is not None:
            try:
                self._send(b"X", b"")
            except OSError:
                pass
            self._sock.close()
            self._sock = None
        if self._owned is not None:
            self._owned, db = None, self._owned
            db.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


def _document_text(part):
    """A filter, document, update, projection or sort as JSON text: a
    string as it is, ``None`` empty, a list of ``(field, direction)`` pairs
    (a sort, as pymongo writes it) as such pairs, anything else
    ``json.dumps``'d (a ``dict``'s keys in their order)."""
    if part is None:
        return ""
    if isinstance(part, str):
        return part
    if isinstance(part, list) and part and all(isinstance(p, tuple) for p in part):
        part = [list(p) for p in part]
    return _json.dumps(part, ensure_ascii=False, allow_nan=False)


class UpdateResult:
    """What an update or a replacement did: ``matched``, ``modified`` (the
    documents it changed), ``upserted_id`` (the ``_id`` of the document an
    upsert inserted, else ``None``)."""

    def __init__(self, matched, modified, upserted_id):
        self.matched, self.modified, self.upserted_id = matched, modified, upserted_id

    def __repr__(self):
        return f"UpdateResult(matched={self.matched}, modified={self.modified}, upserted_id={self.upserted_id!r})"


def _ident(name):
    return '"' + str(name).replace('"', '""') + '"'


class StreamOf:
    """A stream's entries (``Connection.stream_of(name)``): ``append`` a
    row (a dict by column), ``consume`` a group's next entries in the
    connection's transaction, ``position``, ``wait``, and ``process`` — a
    group's next batch handled exactly once."""

    def __init__(self, conn, name):
        self._conn, self.name = conn, name

    def append(self, values):
        """Appends an entry: ``values`` a dict of its columns; its ``seq``
        and ``time`` are the commit's.  In the connection's transaction."""
        names = list(values)
        marks = ", ".join(f"${i}" for i in range(1, len(names) + 1))
        self._conn.execute(
            f"INSERT INTO {_ident(self.name)} ({', '.join(_ident(n) for n in names)}) VALUES ({marks})",
            [values[n] for n in names])

    def consume(self, group, limit=100):
        """Group ``group``'s next entries, at most ``limit``, as dicts
        (``seq`` first); its position moves past them in the connection's
        transaction — committed with the work done on them, or not at
        all."""
        return self._conn.execute(
            f"CONSUME FROM {_ident(self.name)} GROUP {_ident(group)} LIMIT $1", [int(limit)]).records()

    def position(self, group):
        """Group ``group``'s position: the last ``seq`` it consumed."""
        return self._conn.execute("SELECT stream_position($1, $2)", [self.name, group]).rows[0][0]

    def wait(self, after, timeout_ms):
        """``Connection.wait_stream`` on this stream."""
        return self._conn.wait_stream(self.name, after, timeout_ms)

    def process(self, group, work, limit=100, timeout_ms=0):
        """One batch for ``group``, exactly once: in a transaction, its
        next entries (waiting up to ``timeout_ms`` for one when there is
        none) given to ``work(entries)``, which does its work on this
        connection; then the commit, the group's position with it.  A
        conflict (another consumer of the group took them) runs it again;
        an exception of ``work`` rolls all back and is raised.  Returns how
        many entries were processed (0: none came in time).  Not inside a
        transaction of the caller's."""
        conn, waited = self._conn, False
        while True:
            conn.execute("BEGIN")
            try:
                entries = self.consume(group, limit)
                if not entries:
                    at = self.position(group)
                    conn.execute("ROLLBACK")
                    if waited or not timeout_ms:
                        return 0
                    self.wait(at, timeout_ms)
                    waited = True
                    continue
                work(entries)
                conn.execute("COMMIT")
                return len(entries)
            except OperationalError as e:
                if conn.status != 0:
                    conn.execute("ROLLBACK")
                if e.code != "40001":
                    raise
            except BaseException:
                if conn.status != 0:
                    conn.execute("ROLLBACK")
                raise


class Subscription:
    """A live query (``Connection.subscribe(sql, params)``): ``rows`` its
    result as of the last batch, kept on this side — the first in the
    query's order, rows that come after appended, rows gone taken out;
    ``changes(timeout_ms)`` the next batch, applied; ``close()``.  A batch
    is a list of ``(diff, row)``: ``diff`` copies of ``row`` came (+n) or
    went (-n); an update is a -1 and a +1."""

    _next = 0

    def __init__(self, conn, sql, params=()):
        Subscription._next += 1
        self._conn = conn
        self.name = f"nc_live_{_os.getpid()}_{Subscription._next}"
        r = conn.execute(f"SUBSCRIBE {self.name} AS {sql}", params)
        self.columns = r.columns[2:]
        self.rows = []
        self.at = 0
        self._apply(r.rows)

    def changes(self, timeout_ms=0):
        """The next batch (``CHANGES … WAIT``), applied to ``rows``:
        waiting up to ``timeout_ms`` for a commit that changes the result;
        ``[]`` when none came in time.  An error ends the subscription on
        the server (its table dropped, a privilege taken back)."""
        r = self._conn.execute(f"CHANGES {self.name} WAIT $1", [int(timeout_ms)])
        return self._apply(r.rows)

    def records(self):
        """``rows`` as dicts by column name."""
        names = [c.name for c in self.columns]
        return [dict(zip(names, r)) for r in self.rows]

    def close(self):
        """Ends it (``UNSUBSCRIBE``)."""
        self._conn.execute(f"UNSUBSCRIBE {self.name}")

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        if exc[0] is None or self._conn.status == 0:
            self.close()

    def _apply(self, rows):
        out = []
        for r in rows:
            at, diff, row = r[0], r[1], tuple(r[2:])
            self.at = at
            if diff > 0:
                self.rows.extend([row] * diff)
            else:
                for _ in range(-diff):
                    self.rows.remove(row)
            out.append((diff, row))
        return out


# How many times a task's work runs again after conflicts before the task
# is left to its lease.
_CONFLICT_RETRIES = 10


class QueueOf:
    """A task queue's tasks (``Connection.queue_of(name)``): ``add`` a task
    (a dict by column), ``take`` the next ones under a lease, ``finish``
    one in the connection's transaction (its work's), ``fail`` one, and
    ``process`` — tasks taken and each done exactly once.  A task is a
    dict: ``id``, ``attempt``, then the queue's columns."""

    def __init__(self, conn, name):
        self._conn, self.name = conn, name

    def add(self, values=None):
        """Adds a task: ``values`` a dict of its columns — the queue's own
        ``priority`` (lower first) and ``available_at`` (a delay) among
        them if given.  In the connection's transaction.  Returns its
        id."""
        values = values or {}
        names = list(values)
        if not names:
            sql = f"INSERT INTO {_ident(self.name)} DEFAULT VALUES RETURNING id"
        else:
            marks = ", ".join(f"${i}" for i in range(1, len(names) + 1))
            sql = (f"INSERT INTO {_ident(self.name)} ({', '.join(_ident(n) for n in names)}) "
                   f"VALUES ({marks}) RETURNING id")
        return self._conn.execute(sql, [values[n] for n in names]).rows[0][0]

    def take(self, limit=1, lease_ms=None):
        """The next available tasks, at most ``limit``, leased for
        ``lease_ms`` (``None``: the queue's lease) — ``TAKE``, a
        transaction of its own unless the connection is in one."""
        lease = f" LEASE interval '{int(lease_ms)} milliseconds'" if lease_ms is not None else ""
        return self._conn.execute(
            f"TAKE FROM {_ident(self.name)} LIMIT {max(int(limit), 1)}{lease}").records()

    def finish(self, task):
        """Finishes ``task`` (deleted, in the connection's transaction —
        the one its work is in); ``55000`` if its attempt no longer holds
        it."""
        self._conn.execute(f"FINISH TASK $1 OF {_ident(self.name)} ATTEMPT $2",
                           [task["id"], task["attempt"]])

    def fail(self, task, error=None, retry_after_ms=None):
        """Fails ``task``: available again after ``retry_after_ms`` or the
        queue's backoff, or — its last attempt — a dead letter.  Returns
        ``"retry"`` or ``"dead"``."""
        sql = f"FAIL TASK $1 OF {_ident(self.name)} ATTEMPT $2"
        params = [task["id"], task["attempt"]]
        if error is not None:
            sql += " ERROR $3"
            params.append(str(error))
        if retry_after_ms is not None:
            sql += f" RETRY AFTER interval '{int(retry_after_ms)} milliseconds'"
        return self._conn.execute(sql, params).rows[0][0]

    def process(self, work, limit=1, lease_ms=None):
        """Takes up to ``limit`` tasks and does each exactly once: in a
        transaction, ``work(task)`` on this connection, then ``finish``,
        then the commit — the work and the task's end together.  A task
        whose work raises is rolled back and failed with the exception's
        text (retried after the backoff, or a dead letter); a conflict
        (``40001``) runs its work again, until its finish says the lease
        ran out and another took it (``55000``): then it is left to that
        one.  Returns how many were finished.  Not inside a transaction of
        the caller's."""
        conn, finished = self._conn, 0
        for task in self.take(limit, lease_ms):
            for _ in range(_CONFLICT_RETRIES):
                conn.execute("BEGIN")
                try:
                    work(task)
                    self.finish(task)
                    conn.execute("COMMIT")
                    finished += 1
                    break
                except Exception as e:
                    if conn.status != 0:
                        conn.execute("ROLLBACK")
                    code = getattr(e, "code", None)
                    if code == "40001":
                        continue
                    if code != "55000":
                        try:
                            self.fail(task, str(e))
                        except DatabaseError as f:
                            if f.code not in ("40001", "55000"):
                                raise
                    break
        return finished


class Collection:
    """A collection's documents (``Connection.collection(name)``).  Filters,
    documents, updates and projections are dicts (or JSON texts); a sort is
    a dict, a list of ``(field, 1 or -1)`` pairs, or JSON text — its fields
    in their order.  Documents come back as dicts."""

    def __init__(self, conn, name):
        self.conn, self.name = conn, name

    def find(self, filter=None, projection=None, sort=None, skip=0, limit=0):
        """The documents ``filter`` matches (``None``: all), a list."""
        r = self.conn._document(1, self.name, filter, projection, sort, skip, limit)
        return [row[0] for row in r.rows]

    def find_one(self, filter=None, projection=None, sort=None):
        """The first document ``filter`` matches, or ``None``."""
        found = self.find(filter, projection, sort, 0, 1)
        return found[0] if found else None

    def count_documents(self, filter=None):
        """How many documents ``filter`` matches."""
        return self.conn._document(2, self.name, filter).rows[0][0]

    count = count_documents

    def insert_one(self, document):
        """Inserts ``document``; its ``_id`` (made where it has none)."""
        return self.conn._document(3, self.name, None, document).rows[0][0]

    def insert_many(self, documents):
        """Inserts ``documents``, in their order; their ``_id``s."""
        documents = list(documents)
        if all(isinstance(d, str) for d in documents):
            body = "[" + ", ".join(documents) + "]"
        else:
            body = [_json.loads(d) if isinstance(d, str) else d for d in documents]
        return [row[0] for row in self.conn._document(3, self.name, None, body).rows]

    def _updated(self, op, filter, body, many, upsert):
        row = self.conn._document(op, self.name, filter, body, many=many, upsert=upsert).rows[0]
        return UpdateResult(row[0], row[1], row[2])

    def update_one(self, filter, update, upsert=False):
        """Updates the first document ``filter`` matches by ``update``'s
        operators (``{"$set": …}``); with ``upsert``, inserts one where
        none matches.  An ``UpdateResult``."""
        return self._updated(4, filter, update, False, upsert)

    def update_many(self, filter, update, upsert=False):
        """Updates every document ``filter`` matches."""
        return self._updated(4, filter, update, True, upsert)

    def replace_one(self, filter, document, upsert=False):
        """Replaces the first document ``filter`` matches (its ``_id``
        kept)."""
        return self._updated(5, filter, document, False, upsert)

    def delete_one(self, filter):
        """Deletes the first document ``filter`` matches; how many (0, 1)."""
        return self.conn._document(6, self.name, filter).count

    def delete_many(self, filter):
        """Deletes every document ``filter`` matches; how many."""
        return self.conn._document(6, self.name, filter, many=True).count


class _Transaction:
    def __init__(self, conn):
        self.conn = conn

    def __enter__(self):
        self.conn.execute("BEGIN")
        return self.conn

    def __exit__(self, kind, value, tb):
        self.conn.execute("ROLLBACK" if kind is not None or self.conn.status == 2 else "COMMIT")
        return False


def _columns(r):
    """``C``: the result's columns."""
    (n,) = r.unpack("<H")
    columns = []
    for _ in range(n):
        name = r.str()
        tag = r.u8()
        type_name = _TYPE_NAMES.get(tag, "unknown")
        if tag == 10:
            type_name = _TYPE_NAMES.get(r.u8(), "unknown") + "[]"
        elif tag in (_EXT, _ENUM):
            type_name = r.str()
        columns.append(Column(name, type_name, tag))
    return columns


def _row(r, columns):
    """A row's values.  One Python cannot hold — a date or timestamp
    before year 1 or past 9999, which the database has — is a
    ``DataError`` (``22008``), as psycopg has it."""
    try:
        return tuple(r.value() for _ in columns)
    except (OverflowError, ValueError) as e:
        raise DataError(f"a value Python cannot hold: {e}", "22008") from e


class Stream:
    """One statement's rows as they arrive (``Connection.stream``): iterate
    it; ``columns``, and once every row is read ``command`` and ``count``.
    ``close()`` (or leaving a ``with`` block) stops the statement early.
    Another statement on the connection stops it too: reading it after
    that raises ``InterfaceError`` (a DB-API cursor's rows are read in
    first instead, to be fetched after)."""

    _format, _data = 0, b"D"

    def __init__(self, conn, sql, params=(), fetch=DEFAULT_FETCH, keep=False):
        self._conn = conn
        self._fetch = fetch if conn._version >= 6 else 0
        self._error = None
        self._ready = False
        # keep: a DB-API cursor's — read in when another statement runs.
        self._keep = keep
        self._held = _deque()
        self._late = None     # its error, met while read in
        self._stopped = False
        self.columns = []
        self.command = None
        self.count = None
        conn._send_query(sql, params, self._format, self._fetch)
        while True:
            kind, payload = conn._read()
            r = _Reader(payload)
            if kind == b"C":
                self.columns = _columns(r)
                conn._active = self
                return
            if kind == b"K":
                self.command = r.str()
                (self.count,) = r.unpack("<Q")
            elif kind == b"E":
                self._error = _server_error(r)
            elif kind == b"I":
                conn._refuse_copy()
            elif kind == b"R":
                conn._ready(payload)
                self._ready = True
                if self._error is not None:
                    raise self._error
                return
            else:
                raise InterfaceError(f"unexpected message {kind!r}")

    def __iter__(self):
        return self

    def __next__(self):
        r = _Reader(self._next_body(), self._conn.json_as_text)
        return _row(r, self.columns)

    def _next_body(self):
        """The body of the next row (or batch): one read in first."""
        if self._held:
            return self._held.popleft()
        if self._late is not None:
            error, self._late = self._late, None
            raise error
        if self._stopped:
            raise InterfaceError(
                "this stream was stopped: another statement ran on its connection "
                "(read a stream to its end, or use a cursor, before running another)")
        return self._read_body()

    def _yield(self):
        """Another statement is to run on the connection.  A cursor's rows
        are read in, to be fetched after (DB-API cursors stay independent,
        as psycopg's and sqlite3's are); a stream is stopped, its next read
        an error — never an end that looks like the last row."""
        if not self._keep:
            if not self._ready:
                self.close()
                self._stopped = True
            return
        while not self._ready:
            try:
                self._held.append(self._read_body())
            except StopIteration:
                break
            except Error as e:
                self._late = e
                break

    def _read_body(self):
        """The body of the next row (or batch) from the server."""
        conn = self._conn
        while not self._ready:
            kind, payload = conn._read()
            r = _Reader(payload)
            if kind == self._data:
                return payload
            if kind == b"S":
                # The batch is read: the next.
                conn._send(b"F", _struct.pack("<I", self._fetch))
            elif kind == b"K":
                self.command = r.str()
                (self.count,) = r.unpack("<Q")
            elif kind == b"E":
                self._error = _server_error(r)
            elif kind == b"R":
                self._end(payload)
                if self._error is not None:
                    error, self._error = self._error, None
                    raise error
            elif kind == b"C":
                self._ready = True
                raise InterfaceError("a stream runs one statement; this query holds several")
            else:
                self._ready = True
                raise InterfaceError(f"unexpected message {kind!r}")
        raise StopIteration

    def _end(self, payload):
        self._conn._ready(payload)
        self._ready = True
        if self._conn._active is self:
            self._conn._active = None

    def close(self):
        """Stops reading: the server is told to send no more, and what it
        already sent is skipped."""
        self._held.clear()
        self._late = None
        conn = self._conn
        while not self._ready:
            kind, payload = conn._read()
            r = _Reader(payload)
            if kind == b"S":
                conn._send(b"c", b"")
            elif kind == b"K":
                self.command = r.str()
                (self.count,) = r.unpack("<Q")
            elif kind == b"R":
                self._end(payload)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()
        return False



# ---------------------------------------------------------------- columnar

# Days and µs from 1970-01-01 (numpy's and Arrow's epoch) to 2000-01-01.
_DAYS_1970 = 10_957
_US_1970 = 946_684_800_000_000
# Fixed widths by type tag (DOCS.md §10, columnar results), and the numpy
# type each is read as.
_FIXED = {
    1: (1, "?"), 12: (2, "<i2"), 13: (4, "<i4"), 14: (4, "<f4"), 6: (4, "<i4"),
    2: (8, "<i8"), 3: (8, "<f8"), 7: (8, "<i8"), 8: (8, "<i8"), 16: (8, "<i8"),
    9: (16, None), 5: (17, None),
}
# The row format's tag a fixed slot is the payload of.
_ROW_TAG = {12: 12, 13: 13, 14: 14, 6: 6, 1: 1, 2: 2, 3: 3, 7: 7, 8: 8, 16: 16, 9: 9, 5: 5}


def _align(at):
    return (at + 7) & ~7


def _width(c):
    if c.tag == _EXT and c.type == "uuid":
        return 16
    return _FIXED.get(c.tag, (0, None))[0]


def _arrow_type(c):
    import pyarrow as pa

    return {
        1: pa.bool_(), 12: pa.int16(), 13: pa.int32(), 2: pa.int64(), 14: pa.float32(),
        3: pa.float64(), 6: pa.date32(), 7: pa.timestamp("us"), 8: pa.timestamp("us", tz="UTC"),
        16: pa.time64("us"), 15: pa.binary(), 9: pa.month_day_nano_interval(),
    }.get(c.tag, pa.binary(16) if _width(c) == 16 else pa.string())


def _arrow_items(slot):
    """An array's elements as ``to_arrow`` gives them, each with its kind:
    json as its text, a uuid as its."""
    r = _Reader(slot, json_text=True)
    r.u8()
    (n,) = r.unpack("<I")
    out = []
    for _ in range(n):
        kind = None
        if r.b[r.at] == _EXT:
            (m,) = _struct.unpack_from("<I", r.b, r.at + 1)
            kind = bytes(r.b[r.at + 5:r.at + 5 + m]).decode("utf-8")
        v = r.value()
        out.append((kind, str(v) if kind == "uuid" else v))
    return out


class ColumnBatch:
    """One column of a ``Batch``: ``to_numpy()``, ``to_arrow()``,
    ``to_list()``; ``is_null(i)``."""

    def __init__(self, column, rows, body, valid, offsets, data):
        self.column = column
        self.rows = rows
        self._body = body
        self._valid = valid      # (offset, length) or None: no NULLs
        self._offsets = offsets  # (offset, length) for a variable width
        self._data = data        # (offset, length)

    @property
    def nulls(self):
        """Whether the column has NULLs in this batch."""
        return self._valid is not None

    def is_null(self, i):
        if self._valid is None:
            return False
        return not self._body[self._valid[0] + i // 8] >> (i % 8) & 1

    def _slot(self, i):
        w = _width(self.column)
        if w:
            start = self._data[0] + i * w
            return self._body[start:start + w]
        a, b = _struct.unpack_from("<II", self._body, self._offsets[0] + 4 * i)
        return self._body[self._data[0] + a:self._data[0] + b]

    def value(self, i):
        """The value at row ``i``, as a row of ``Connection.stream`` has it."""
        if self.is_null(i):
            return None
        c, slot = self.column, self._slot(i)
        if c.tag in _ROW_TAG:
            return _Reader(bytes([_ROW_TAG[c.tag]]) + slot).value()
        if c.tag == _EXT:
            out = bytearray([_EXT])
            _put_str(out, c.type)
            out += _struct.pack("<I", len(slot)) + slot
            return _Reader(bytes(out)).value()
        if c.tag == 15:
            return bytes(slot)
        if c.tag in (18, 19):
            return _Reader(bytes([c.tag]) + slot).value()
        if c.tag == 10:
            return _Reader(slot).value()
        return slot.decode("utf-8")

    def to_list(self):
        """The values as Python objects (one per value)."""
        if self._is_text():
            return self._texts()
        return [self.value(i) for i in range(self.rows)]

    def _is_text(self):
        """Whether the values are UTF-8 text (``value`` decodes them)."""
        t = self.column.tag
        return (self._offsets is not None and t not in _ROW_TAG
                and t not in (_EXT, 15, 18, 19, 10))

    def _texts(self):
        """A text column's values: the bytes decoded once, then cut."""
        import array

        n = self.rows
        offs = array.array("I")
        a, ln = self._offsets
        offs.frombytes(bytes(memoryview(self._body)[a:a + ln]))
        if _struct.pack("=I", 1) != _struct.pack("<I", 1):
            offs.byteswap()
        start = self._data[0]
        raw = bytes(memoryview(self._body)[start:start + offs[n]])
        s = raw.decode("utf-8")
        if len(s) == len(raw):
            # ASCII: the byte offsets are the characters'.
            out = [s[offs[i]:offs[i + 1]] for i in range(n)]
        else:
            out = [raw[offs[i]:offs[i + 1]].decode("utf-8") for i in range(n)]
        if self.nulls:
            for i in range(n):
                if self.is_null(i):
                    out[i] = None
        return out

    def _valid_numpy(self):
        import numpy as np

        a, n = self._valid
        bits = np.frombuffer(self._body, np.uint8, n, a)
        return np.unpackbits(bits, bitorder="little")[: self.rows].astype(bool)

    @staticmethod
    def _empty_numpy(c):
        import numpy as np

        w = _FIXED.get(c.tag)
        if w and w[1]:
            return np.empty(0, w[1])
        return np.empty(0, object)

    def _is_vector(self):
        return self.column.tag == _EXT and self.column.type == "vector"

    def _vector_rows(self):
        """A vector column as an (n, d) float32 array and its NULLs (a bool
        array, or None): read in place when every value is there and of one
        dimension, else copied with zeros in NULL rows; ``None`` when the
        non-NULL values' dimensions differ."""
        import numpy as np

        n = self.rows
        offs = np.frombuffer(self._body, "<u4", n + 1, self._offsets[0])
        lens = np.diff(offs) // 4
        nulls = ~self._valid_numpy() if self.nulls else None
        dims = np.unique(lens if nulls is None else lens[~nulls])
        if len(dims) > 1:
            return None
        d = int(dims[0]) if len(dims) else 0
        flat = np.frombuffer(self._body, "<f4", int(offs[n]) // 4, self._data[0])
        if nulls is None:
            return flat.reshape(n, d), None
        out = np.zeros((n, d), np.float32)
        out[~nulls] = flat.reshape(-1, d) if d else flat.reshape(-1, 0)
        return out, nulls

    def to_numpy(self):
        """The column as a numpy array: fixed widths read in place (no copy)
        — booleans, integers, floats, ``time`` as ``timedelta64[us]``,
        ``interval`` as a record of months, days and µs; dates and
        timestamps as ``datetime64`` (shifted to 1970's epoch: one vector
        add); vectors of one dimension as an (n, d) ``float32`` array, read
        in place without NULLs; anything else an object array.  With NULLs, a masked array (an
        object array holds ``None`` instead)."""
        import numpy as np

        c, n = self.column, self.rows
        fixed = _FIXED.get(c.tag)
        if self._is_vector() and n:
            got = self._vector_rows()
            if got is not None:
                arr, nulls = got
                if nulls is None:
                    return arr
                return np.ma.masked_array(arr, mask=np.repeat(nulls[:, None], arr.shape[1], axis=1))
        if c.tag == 9:
            arr = np.frombuffer(self._body, np.dtype([("months", "<i4"), ("days", "<i4"), ("micros", "<i8")]),
                                n, self._data[0])
        elif fixed and fixed[1]:
            arr = np.frombuffer(self._body, fixed[1], n, self._data[0])
            if c.tag == 6:
                arr = (arr + _DAYS_1970).astype("datetime64[D]")
            elif c.tag in (7, 8):
                arr = (arr + _US_1970).astype("datetime64[us]")
            elif c.tag == 16:
                arr = arr.view("timedelta64[us]")
        elif self._is_text() and n:
            return np.array(self._texts(), dtype=object)
        else:
            return np.array(self.to_list() if self.nulls or n else [], dtype=object) if n else np.empty(0, object)
        if self.nulls:
            return np.ma.masked_array(arr, mask=~self._valid_numpy())
        return arr

    def to_arrow(self):
        """The column as a ``pyarrow.Array``: integers, floats, ``time``,
        text and ``bytea`` read in place from the batch (Arrow's own
        layout); vectors of one dimension as ``fixed_size_list<float32>``; booleans, dates and timestamps through numpy; ``numeric``
        as decimals, ``interval`` as ``month_day_nano`` and the rest from
        Python values."""
        import numpy as np
        import pyarrow as pa

        c, n = self.column, self.rows
        buf = pa.py_buffer(self._body)
        valid = buf.slice(*self._valid) if self.nulls else None
        t = _arrow_type(c)
        if self._is_vector() and n:
            got = self._vector_rows()
            if got is not None:
                arr, nulls = got
                d = arr.shape[1]
                values = pa.array(arr.reshape(-1), type=pa.float32())
                return pa.FixedSizeListArray.from_arrays(values, d, mask=None if nulls is None else pa.array(nulls))
        if c.tag in (12, 13, 2, 14, 3, 16) or (c.tag == _EXT and _width(c) == 16):
            return pa.Array.from_buffers(t, n, [valid, buf.slice(*self._data)])
        if c.tag in (4, 17, _ENUM, 0, 15) or (c.tag == _EXT and _width(c) == 0):
            if c.tag == _EXT:
                t = pa.string() if c.type == "json" else pa.binary()
            return pa.Array.from_buffers(t, n, [valid, buf.slice(*self._offsets), buf.slice(*self._data)])
        mask = ~self._valid_numpy() if self.nulls else None
        if c.tag in (1, 6, 7, 8):
            arr = np.frombuffer(self._body, _FIXED[c.tag][1], n, self._data[0])
            if c.tag == 6:
                arr = arr + _DAYS_1970
            elif c.tag in (7, 8):
                arr = arr + _US_1970
            return pa.array(arr, type=t, mask=mask)
        if c.tag == 9:
            values = [None if v is None else (v.months, v.days, v.microseconds * 1000) for v in self.to_list()]
            return pa.array(values, type=t)
        if c.tag == 10:
            values = [None if self.is_null(i) else _arrow_items(self._slot(i)) for i in range(n)]
            kinds = {k for v in values if v is not None for k, _ in v}
            # (A registered type's elements as text, as its column is: json
            # of any shape in one array, a uuid.)
            if kinds & {"json", "uuid"}:
                return pa.array([None if v is None else [x for _, x in v] for v in values], type=pa.list_(pa.string()))
        values = self.to_list()
        if c.tag == 5:
            return pa.array(values)
        if c.tag in (18, 19):
            return pa.array([None if v is None else str(v) for v in values], type=pa.string())
        return pa.array(values)


class Batch:
    """Rows of a result, a buffer per column (``Connection.batches``):
    ``len(batch)`` rows; ``column(i or name)``, ``to_numpy()`` (a dict),
    ``to_arrow()`` (a ``pyarrow.RecordBatch``), ``rows()`` (tuples)."""

    def __init__(self, columns, body):
        self.columns = columns
        (self._rows,) = _struct.unpack_from("<I", body, 0)
        n, at = self._rows, 4
        self._cols = []
        for c in columns:
            nulls = body[at]
            at += 1
            valid = None
            if nulls:
                at = _align(at)
                valid = (at, (n + 7) // 8)
                at += valid[1]
            at = _align(at)
            w = _width(c)
            offsets = None
            if w:
                data = (at, n * w)
                at += n * w
            else:
                offsets = (at, (n + 1) * 4)
                (end,) = _struct.unpack_from("<I", body, at + 4 * n)
                at = _align(at + offsets[1])
                data = (at, end)
                at += end
            at = _align(at)
            if at > len(body):
                raise InterfaceError("malformed batch")
            self._cols.append(ColumnBatch(c, n, body, valid, offsets, data))

    def __len__(self):
        return self._rows

    def column(self, key):
        if isinstance(key, str):
            key = [c.name for c in self.columns].index(key)
        return self._cols[key]

    def rows(self):
        """The rows as tuples (a Python object per value)."""
        cols = [c.to_list() for c in self._cols]
        return list(zip(*cols)) if cols else []

    def to_numpy(self):
        return {c.column.name: c.to_numpy() for c in self._cols}

    def to_arrow(self):
        import pyarrow as pa

        return pa.RecordBatch.from_arrays([c.to_arrow() for c in self._cols],
                                          names=[c.name for c in self.columns])


class Batches(Stream):
    """One statement's result as it arrives, ``Batch`` by ``Batch``
    (``Connection.batches``)."""

    _format, _data = 2, b"B"

    def __next__(self):
        return Batch(self.columns, self._next_body())



# --------------------------------------------------------------- bulk load

def _chunks(data):
    """``Connection.copy``'s data as byte chunks."""
    if isinstance(data, (bytes, bytearray, memoryview)):
        yield bytes(data)
    elif isinstance(data, str):
        yield data.encode()
    elif hasattr(data, "read"):
        while True:
            chunk = data.read(1 << 16)
            if not chunk:
                return
            yield chunk.encode() if isinstance(chunk, str) else bytes(chunk)
    else:
        for chunk in data:
            yield chunk.encode() if isinstance(chunk, str) else bytes(chunk)


def _ident(name, dotted=False):
    """A name as SQL takes it: quoted unless a plain lower-case identifier."""
    if dotted and "." in name and '"' not in name:
        return ".".join(_ident(p) for p in name.split("."))
    if name and (name[0].isalpha() or name[0] == "_") and name.isascii() \
            and all(ch.islower() or ch.isdigit() or ch == "_" for ch in name):
        return name
    return '"' + name.replace('"', '""') + '"'


def _literal(text):
    """A text as an SQL literal."""
    return "'" + text.replace("'", "''") + "'"


def _np():
    try:
        import numpy
        return numpy
    except ImportError:
        return None


def _columns_of(data, columns):
    """(names, [(values, null mask or None)], rows) of ``load``'s data."""
    np = _np()
    names, cols = None, []
    if hasattr(data, "column_names") and hasattr(data, "num_rows"):  # pyarrow
        names = list(data.column_names)
        for i in range(len(names)):
            col = data.column(i)
            if hasattr(col, "combine_chunks"):
                col = col.combine_chunks()
            mask = col.is_null().to_numpy(zero_copy_only=False) if col.null_count else None
            values = col.to_numpy(zero_copy_only=False)
            cols.append((values, mask))
        n = data.num_rows
    elif hasattr(data, "dtypes") and hasattr(data, "columns") and hasattr(data, "iloc"):  # pandas
        names = [str(c) for c in data.columns]
        for c in data.columns:
            sr = data[c]
            mask = sr.isna().to_numpy()
            mask = mask if mask.any() else None
            dtype = sr.dtype
            if getattr(dtype, "tz", None) is not None:
                values = sr.dt.tz_convert("UTC").dt.tz_localize(None).to_numpy()
            elif hasattr(dtype, "numpy_dtype"):  # nullable integers, booleans, floats
                fill = False if dtype.numpy_dtype.kind == "b" else 0
                values = sr.to_numpy(dtype=dtype.numpy_dtype, na_value=fill)
            else:
                values = sr.to_numpy()
            cols.append((values, mask))
        n = len(data)
    elif isinstance(data, dict):
        names = list(data)
        for v in data.values():
            if np is not None and isinstance(v, np.ma.MaskedArray):
                mask = np.ma.getmaskarray(v)
                cols.append((v.data, mask if mask.any() else None))
            elif np is not None and isinstance(v, np.ndarray) and v.dtype != object:
                cols.append((v, None))
            else:
                v = list(v)
                mask = [x is None for x in v]
                cols.append((v, mask if any(mask) else None))
        lengths = {len(v) for v, _ in cols}
        if len(lengths) > 1:
            raise ProgrammingError("the columns are of different lengths")
        n = lengths.pop() if lengths else 0
    else:  # rows
        rows = [tuple(r) for r in data]
        width = {len(r) for r in rows}
        if len(width) > 1:
            raise ProgrammingError("the rows are of different lengths")
        for v in zip(*rows):
            v = list(v)
            mask = [x is None for x in v]
            cols.append((v, mask if any(mask) else None))
        n = len(rows)
    if columns is not None:
        if names is not None and len(columns) != len(names):
            raise ProgrammingError(f"{len(columns)} column names for {len(names)} columns of data")
        names = list(columns)
    return names, cols, n


# struct formats of fixed-width types by tag (per value, without numpy).
_PACK = {1: "<?", 12: "<h", 13: "<i", 2: "<q", 14: "<f", 3: "<d"}
_NP_TYPE = {1: "u1", 12: "<i2", 13: "<i4", 2: "<i8", 14: "<f4", 3: "<f8"}


def _fixed_values(c, values, mask):
    """A fixed-width column's slots as bytes (numpy, without a Python object
    per value, when the values are a numpy array of a fitting kind)."""
    np = _np()
    tag = c.tag
    if np is not None and isinstance(values, np.ndarray) and values.dtype != object:
        kind = values.dtype.kind
        arr = None
        if tag in _NP_TYPE and kind in "biuf":
            t = np.dtype(_NP_TYPE[tag])
            if tag != 1 and t.kind == "i" and kind in "fiu" and len(values):
                live = values if mask is None else values[~mask]
                if kind == "f" and len(live) and not np.all(np.floor(live) == live):
                    raise DataError(f"column \"{c.name}\" ({c.type}) takes whole numbers")
                info = np.iinfo(t)
                if len(live) and (live.min() < info.min or live.max() > info.max):
                    raise DataError(f"a value of column \"{c.name}\" is out of range for {c.type}")
            if mask is not None and kind == "f":
                values = np.where(mask, 0, values)  # (NULLs' NaN)
            arr = values.astype(t)
        elif tag == 6 and kind == "M":
            arr = (values.astype("datetime64[D]").astype("<i8") - _DAYS_1970).astype("<i4")
        elif tag in (7, 8) and kind == "M":
            arr = values.astype("datetime64[us]").astype("<i8") - _US_1970
        elif tag == 16 and kind == "m":
            arr = values.astype("timedelta64[us]").astype("<i8")
        if arr is not None:
            if mask is not None:
                arr = arr.copy()
                arr[mask] = 0
            return arr.tobytes()
    w = _FIXED.get(tag, (16, None))[0]
    out = bytearray()
    for i, v in enumerate(values):
        if (mask is not None and mask[i]) or v is None:
            out += bytes(w)
        else:
            out += _fixed_slot(c, v)
    return bytes(out)


def _fixed_slot(c, v):
    """One value's slot in a fixed-width column."""
    tag = c.tag
    np = _np()
    if np is not None and isinstance(v, np.generic):
        v = v.item()
    try:
        if tag in _PACK:
            if tag in (12, 13, 2) and isinstance(v, float):
                if v != int(v):
                    raise ValueError
                v = int(v)
            return _struct.pack(_PACK[tag], v)
        if tag == 6:
            if isinstance(v, _dt.datetime):
                v = v.date()
            return _struct.pack("<i", (v - _EPOCH_DATE).days)
        if tag in (7, 8):
            if isinstance(v, _dt.datetime) and v.tzinfo is not None:
                v = v.astimezone(_dt.timezone.utc).replace(tzinfo=None)
            elif isinstance(v, _dt.date) and not isinstance(v, _dt.datetime):
                v = _dt.datetime(v.year, v.month, v.day)
            d = v - _EPOCH
            return _struct.pack("<q", (d.days * 86_400 + d.seconds) * 1_000_000 + d.microseconds)
        if tag == 16:
            if isinstance(v, _dt.timedelta):
                us = (v.days * 86_400 + v.seconds) * 1_000_000 + v.microseconds
            else:
                us = ((v.hour * 60 + v.minute) * 60 + v.second) * 1_000_000 + v.microsecond
            return _struct.pack("<q", us)
        if tag == 9:
            if isinstance(v, _dt.timedelta):
                v = Interval(0, v.days, v.seconds * 1_000_000 + v.microseconds)
            return _struct.pack("<iiq", v.months, v.days, v.microseconds)
        if tag == 5:
            d = v if isinstance(v, _decimal.Decimal) else _decimal.Decimal(str(v))
            sign, digits, exp = d.as_tuple()
            m = int("".join(map(str, digits)) or "0")
            m = -m if sign else m
            scale = -exp if exp < 0 else 0
            if exp > 0:
                m *= 10 ** exp
            return m.to_bytes(16, "little", signed=True) + bytes([scale])
        if tag == _EXT and c.type == "uuid":
            return (v if isinstance(v, _uuid.UUID) else _uuid.UUID(str(v))).bytes
    except (TypeError, ValueError, AttributeError, _struct.error, OverflowError) as e:
        raise DataError(f"{v!r} cannot be sent as column \"{c.name}\" ({c.type})") from e
    raise DataError(f"{v!r} cannot be sent as column \"{c.name}\" ({c.type})")


def _var_slot(c, v):
    """One value's bytes in a variable-width column."""
    tag = c.tag
    if tag == 15:
        return bytes(v)
    if tag == _EXT:
        if c.type == "json":
            return _json_bytes(v.value if isinstance(v, Json) else v)
        if _is_vector(v):
            return _vector_bytes(v)
        if isinstance(v, SparseVector):
            return _sparse_bytes(v)
        return v.data if isinstance(v, Ext) else bytes(v)
    if tag in (18, 19):
        out = bytearray()
        _encode(out, v)
        return bytes(out[1:])
    if tag == 10:
        out = bytearray()
        _encode(out, list(v))
        return bytes(out)
    if isinstance(v, bytes):
        return v
    return str(v).encode()


def _vector_block(c, values):
    """A ``vector`` column's batch without a Python object a value: its
    offsets and its float32s, when every value is a float32 numpy array of
    one dimension (or the batch the rows of a 2-D one); else None.  (A
    value at a time, nine tenths of a million SIFT vectors took 2.2 s
    here.)"""
    np = _np()
    if np is None or c.tag != _EXT or c.type != "vector" or len(values) == 0:
        return None
    if isinstance(values, np.ndarray) and values.ndim == 2 and values.dtype == np.float32:
        block = values
    else:
        first = values[0]
        if not isinstance(first, np.ndarray) or not _is_vector(first):
            return None
        shape = first.shape
        if any(not isinstance(v, np.ndarray) or v.shape != shape or v.dtype != np.float32 for v in values):
            return None
        block = np.stack(values)
    n, d = block.shape
    if n * d * 4 >= 1 << 32:
        return None
    offs = (np.arange(n + 1, dtype="<u4") * np.uint32(4 * d)).tobytes()
    return offs, block.astype("<f4", copy=False).tobytes()


def _encode_batch(columns, cols, start, end):
    """A ``B`` batch of rows ``start``..``end`` of ``cols`` (DOCS.md §10)."""
    n = end - start
    out = bytearray(_struct.pack("<I", n))

    def pad():
        out.extend(bytes(-len(out) % 8))

    for c, (values, mask) in zip(columns, cols):
        values = values[start:end]
        mask = None if mask is None else mask[start:end]
        np = _np()
        if mask is not None and np is not None and isinstance(mask, np.ndarray):
            nulls = bool(mask.any())
        else:
            if mask is None and not (np is not None and isinstance(values, np.ndarray) and values.dtype != object):
                mask = [v is None for v in values]
            nulls = mask is not None and any(mask)
        out.append(1 if nulls else 0)
        if nulls:
            pad()
            if np is not None and isinstance(mask, np.ndarray):
                out += np.packbits(~mask, bitorder="little").tobytes()
            else:
                bits = bytearray((n + 7) // 8)
                for i, m in enumerate(mask):
                    if not m:
                        bits[i // 8] |= 1 << (i % 8)
                out += bits
        pad()
        if _width(c):
            out += _fixed_values(c, values, mask if nulls else None)
        elif (block := None if nulls else _vector_block(c, values)) is not None:
            out += block[0]
            pad()
            out += block[1]
        else:
            parts, offs, at = [], [0], 0
            for i, v in enumerate(values):
                if not (nulls and mask[i]) and v is not None:
                    b = _var_slot(c, v)
                    parts.append(b)
                    at += len(b)
                offs.append(at)
            out += _struct.pack(f"<{n + 1}I", *offs)
            pad()
            out += b"".join(parts)
        pad()
    return bytes(out)


class Cursor:
    """A DB-API cursor.  ``execute`` runs one statement; its rows are read
    as they are fetched, ``itersize`` at a time from the server, so
    ``rowcount`` of a query is -1 until its last row is read.  Another
    statement on the connection (another cursor's, the connection's own)
    first reads in what this one has not fetched yet: its rows are all
    still there."""

    arraysize = 1
    itersize = DEFAULT_FETCH

    def __init__(self, conn):
        self.connection = conn
        self.description = None
        self.rowcount = -1
        self._stream = None

    def execute(self, sql, params=()):
        self.close()
        s = Stream(self.connection, sql, list(params), self.itersize, keep=True)
        self._stream = s
        self.rowcount = s.count if s.count is not None else -1
        self.description = (
            [(c.name, c.type, None, None, None, None, None) for c in s.columns]
            if s.columns else None
        )
        return self

    def _next(self):
        if self._stream is None:
            return None
        row = next(self._stream, None)
        if row is None and self._stream.count is not None:
            self.rowcount = self._stream.count
        return row

    def executemany(self, sql, seq):
        """``sql`` for each parameter set of ``seq``, pipelined, all or
        none (``Connection.execute_many``)."""
        self.close()
        self.description = None
        self.rowcount = self.connection.execute_many(sql, [list(p) for p in seq])

    def fetchone(self):
        return self._next()

    def fetchmany(self, size=None):
        out = []
        for _ in range(size or self.arraysize):
            row = self._next()
            if row is None:
                break
            out.append(row)
        return out

    def fetchall(self):
        out = []
        while (row := self._next()) is not None:
            out.append(row)
        return out

    def __iter__(self):
        while (row := self._next()) is not None:
            yield row

    def close(self):
        if self._stream is not None:
            self._stream.close()
            self._stream = None


class Database:
    """A database in this process — the embedded edition (no server):
    in directory ``path`` (made if missing) or, for ``":memory:"``, in
    memory, gone when closed.  ``options``: ``"cache=64MB; sync=full"``
    (``cache``; ``sync`` ``ordered`` or ``full``; ``wal`` ``minimal`` or
    ``full``).  Each ``connect()`` is a session on it, with the API a
    server's connection has.  A directory this process has open already
    is shared; another process's is refused.  There is no login: the
    directory's file permissions guard it.

    ``encryption_key`` (32 bytes) keeps everything written to the directory
    encrypted: a new database is made under it, an existing one opens with
    its own alone.  An error's ``code`` says what is wrong with it: 28000
    (one is needed), 28P01 (another is), 55000 (the database is not
    encrypted).  Keep the key: without it the data is lost."""

    def __init__(self, path=":memory:", options="", encryption_key=None):
        from . import _embedded
        self.path = path
        # Held as a session begins and as it closes: a cancellation comes
        # from any thread.
        self._lock = _threading.Lock()
        try:
            if encryption_key is None:
                self._db = _embedded.open_database(_os.fspath(path), options or "")
            else:
                self._db = _embedded.open_with_key(_os.fspath(path), options or "", encryption_key)
        except OSError as e:
            raise OperationalError(f"cannot open {path}: {e}", getattr(e, "code", None)) from e

    def connect(self, user="nucleus", database="nucleus", client_name="nucleus-python"):
        """A new session, as the user ``user`` (the database has no login:
        the user is who the session runs as)."""
        from . import _embedded
        if self._db is None:
            raise InterfaceError("the database is closed")

        def dial():
            with self._lock:
                return _embedded.Pipe(self._db)

        try:
            pipe = dial()
        except OSError as e:
            raise OperationalError(str(e)) from e
        c = Connection(user=user, database=database, client_name=client_name, _stream=pipe)
        # Kept while a connection lives: closing the Database is explicit.
        c._database = self
        c._dial = dial
        return c

    def close(self):
        """Closes it: its sessions end (each after its statement), and a
        directory is checkpointed and free for others again."""
        from . import _embedded
        with self._lock:
            db, self._db = self._db, None
        if db is not None:
            try:
                _embedded.close_database(db)
            except OSError as e:
                raise OperationalError(str(e)) from e

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass


def set_backup_key(key):
    """The key (32 bytes) ``BACKUP`` seals what it writes under, for the
    databases in this process; ``None``: none any more.  An encrypted
    database is not backed up without one (55000).  ``nucleus restore``
    takes it as ``--backup-key``, a file of its 64 hexadecimal digits."""
    from . import _embedded
    try:
        _embedded.set_backup_key(key)
    except OSError as e:
        raise OperationalError(str(e)) from e


def open(path=":memory:", options="", user="nucleus", database="nucleus", encryption_key=None):
    """A connection to a database in this process (``Database``): its
    directory ``path``, or ``":memory:"``; closing the connection closes
    the database.  ``connect("file:" + path)`` is the same."""
    db = Database(path, options, encryption_key)
    c = db.connect(user=user, database=database)
    c._owned = db
    return c


_UNSET = object()


def _target(s):
    """A connection string's parts: ("file", path, options) or ("net",
    settings), or None for a host name."""
    from urllib.parse import parse_qsl, unquote
    if s == ":memory:":
        return ("file", s, "")
    if s.startswith("file:"):
        rest = s[5:]
        path, _, query = rest.partition("?")
        if path.startswith("//"):
            path = path[2:]
        options = "; ".join(f"{k}={v}" for k, v in parse_qsl(query))
        return ("file", unquote(path), options)
    if s.startswith("nucleus://"):
        # Split by hand: urlsplit refuses a netloc of several servers
        # with an IPv6 one among them (a:1,[::1]:2) on newer Pythons.
        rest = s[len("nucleus://"):]
        cut = min([i for i in (rest.find(c) for c in "/?#") if i >= 0], default=len(rest))
        netloc, tail = rest[:cut], rest[cut:].partition("#")[0]
        path, _, query = tail.partition("?")
        out = {}
        # Several servers (libpq's form): user:password@a:1,b:2.
        userinfo, at, servers = netloc.rpartition("@")
        servers = [x for x in servers.split(",") if x]
        if servers:
            out["host"], out["port"] = _server(servers[0])
            if len(servers) > 1:
                out["hosts"] = ",".join(servers[1:])
        if at:
            user, colon, password = userinfo.partition(":")
            out["user"] = unquote(user)
            if colon:
                out["password"] = unquote(password)
        if path.strip("/"):
            out["database"] = unquote(path.strip("/"))
        for k, v in parse_qsl(query):
            if k in ("tls", "tls_verify"):
                out[k] = v.lower() in ("1", "true", "yes", "on")
            elif k in ("tls_ca", "tls_cert", "tls_key", "token"):
                out[k] = v
            elif k in ("timeout", "failover_timeout"):
                out[k] = float(v)
            elif k == "target":
                out[k] = v
            elif k == "load_balance":
                out[k] = v.lower() in ("1", "true", "yes", "on", "random")
            else:
                raise InterfaceError(f"unknown connection option {k!r}")
        return ("net", out)
    return None


def connect(host="127.0.0.1", port=None, user=None, password=_UNSET,
            database=None, timeout=None, tls=None, tls_ca=None, tls_verify=None,
            tls_cert=None, tls_key=None, token=None, options="", hosts=None, target=None,
            load_balance=None, failover_timeout=None, encryption_key=None):
    """Opens a connection (the defaults reach a local server as it starts).

    ``host`` may instead be a connection string, so a program moves
    between a server and a database in its own process by changing only
    that: ``"nucleus://user:password@host:port/database?tls=true"`` (a
    server; ``tls``, ``tls_ca``, ``tls_verify``, ``tls_cert``, ``tls_key``,
    ``token`` and ``timeout`` as parameters), ``"file:app.db"`` (a
    database in directory ``app.db`` in this process, made if missing:
    the embedded edition; its options as parameters, ``file:app.db?cache=
    64MB``, or ``options``; ``encryption_key`` as ``Database`` takes it,
    never in the string) or ``":memory:"`` (one in memory).  Keyword
    arguments override what the string says.  A path — ``"/tmp/nucleus.sock"``
    — reaches the server's Unix socket on this machine (``nucleus server
    --socket``): a round trip a third of loopback TCP's.

    ``tls=True`` encrypts it, the server's certificate checked against the
    system's CA certificates — or against ``tls_ca`` (a PEM file; giving it
    implies ``tls``); ``tls_verify=False`` skips the check (encrypted, but
    anyone can pose as the server).  ``tls_cert`` and ``tls_key`` (PEM
    files) show the server a client certificate: one naming the user logs
    it in without a password, if the server accepts its CA.  ``token`` (an
    OpenID Connect identity token) logs in instead of the password: it
    names the user.

    A cluster: several servers — ``"nucleus://u:p@a:1,b:2,c:3/db"`` or
    ``hosts="b:2,c:3"`` — and a ``target``: ``"primary"`` (the default),
    ``"any"``, ``"replica"``, ``"prefer-replica"``; ``load_balance=True``
    shuffles them first; ``failover_timeout`` (seconds) is how long to
    look for a server again after a failover (``Connection.query``)."""
    given = {k: v for k, v in (("port", port), ("user", user), ("password", password),
                               ("database", database), ("timeout", timeout), ("tls", tls),
                               ("tls_ca", tls_ca), ("tls_verify", tls_verify),
                               ("tls_cert", tls_cert), ("tls_key", tls_key), ("token", token),
                               ("hosts", hosts), ("target", target),
                               ("load_balance", load_balance),
                               ("failover_timeout", failover_timeout))
             if v is not None and v is not _UNSET}
    target = _target(host) if isinstance(host, str) else None
    if target is not None and target[0] == "file":
        return open(target[1], options or target[2], user=given.get("user", "nucleus"),
                    database=given.get("database", "nucleus"), encryption_key=encryption_key)
    if encryption_key is not None:
        raise InterfaceError("encryption_key is for a database in this process")
    s = {"host": host, "port": DEFAULT_PORT, "user": "nucleus", "password": "nucleus",
         "database": "nucleus", "timeout": 10.0, "tls": False, "tls_ca": None,
         "tls_verify": True, "tls_cert": None, "tls_key": None, "token": None,
         "hosts": None, "target": "primary", "load_balance": False, "failover_timeout": 30.0}
    if target is not None:
        s["host"] = "127.0.0.1"
        s.update(target[1])
    s.update(given)
    if password is None:
        s["password"] = None
    return Connection(s["host"], s["port"], s["user"], s["password"], s["database"],
                      s["timeout"], tls=s["tls"], tls_ca=s["tls_ca"],
                      tls_verify=s["tls_verify"], tls_cert=s["tls_cert"],
                      tls_key=s["tls_key"], token=s["token"], hosts=s["hosts"],
                      target=s["target"], load_balance=s["load_balance"],
                      failover_timeout=s["failover_timeout"])


# The pool (nucleus/pool.py): after everything it uses is defined.
from .pool import Pool, PoolClosed, PoolTimeout  # noqa: E402
