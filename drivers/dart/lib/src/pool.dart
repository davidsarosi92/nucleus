// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// A pool of connections, as Python's `nucleus.Pool` (the README, "A pool"):
//
//   final pool = await Pool.open('nucleus://app:secret@db.internal/app', maxSize: 10);
//   await pool.query('INSERT INTO t VALUES (\$1)', [1]);     // a connection for a statement
//   await pool.transaction((c) async {                       // … for a transaction
//     await c.query('UPDATE t SET n = n + 1');
//   });
//   await pool.connection((c) async { … });                 // … for the function
//
// A connection given back is left as its login left it before it is lent
// again: a cursor left unread stopped, its transaction rolled back, then
// `DISCARD ALL` (a server before 0.4.6: `RESET ALL`, `RESET ROLE`,
// `UNSUBSCRIBE ALL`).  One that broke, cannot be left clean or has lived
// `maxLifetime` is closed instead; one idle past `maxIdle` beyond
// `minSize` is closed when next seen.  A wait past `timeout` throws
// [PoolTimeout] (53300).

import 'dart:async';
import 'dart:collection';
import 'dart:typed_data';

import 'client.dart';
import 'platform.dart';
import 'target.dart';
import 'values.dart';

/// No connection came free within the pool's `timeout` (53300).
class PoolTimeout extends NucleusError {
  PoolTimeout(String message) : super(message, '53300');
}

/// The pool is closed.
class PoolClosed extends NucleusError {
  PoolClosed() : super('the pool is closed');
}

/// Time on a clock that only goes forward (the wall clock's steps would end
/// connections early, or a wait).
final Stopwatch _clock = Stopwatch()..start();
Duration _now() => _clock.elapsed;

/// The longest wait counted (a longer one, or none, is this long: a
/// [DateTime] or a [Duration] past it overflows).
const Duration _longest = Duration(days: 3650);

class _Slot {
  final Client client;
  final Duration born = _now();
  Duration idleSince = _now();
  _Slot(this.client);
}

Future<void> _quietClose(Client c) async {
  try {
    await c.close();
  } catch (_) {
    // Broken already.
  }
}

/// Up to [maxSize] connections made by a function, [minSize] of them kept
/// open; [timeout] the longest wait for one, [maxLifetime] a connection's
/// life (closed when given back after it; null: no limit), [maxIdle] an
/// idle one's beyond [minSize].  [reset] false gives a connection back with
/// only its transaction rolled back, its session as the borrower left it.
class Pool {
  final Future<Client> Function() _make;
  final int minSize;
  final int maxSize;
  final Duration timeout;
  final Duration? maxLifetime;
  final Duration? maxIdle;
  final bool reset;

  /// The most recently used last.
  final List<_Slot> _idle = [];
  final Map<Client, _Slot> _lent = HashMap.identity();
  int _making = 0;
  final List<Completer<void>> _waiters = [];
  bool _closed = false;

  /// Until a server says it has none.
  bool _discardAll = true;

  /// A database the pool opened, closed with it.
  Database? _owned;

  Pool(
    Future<Client> Function() connect, {
    this.minSize = 0,
    this.maxSize = 10,
    this.timeout = const Duration(seconds: 30),
    this.maxLifetime = const Duration(hours: 1),
    this.maxIdle = const Duration(minutes: 10),
    this.reset = true,
  }) : _make = connect {
    if (maxSize < 1 || minSize < 0 || minSize > maxSize) {
      throw ArgumentError('a pool needs 0 <= minSize <= maxSize and maxSize >= 1');
    }
    if (minSize > 0) unawaited(_topUp());
  }

  /// A pool of connections to [target], as [connectTo] takes it: a
  /// server's `nucleus://…` (or `ws://…`), or `file:…` / `:memory:` — a
  /// database opened once for the pool (closed with it), each connection
  /// a session of it; [encryptionKey] as [Database.openEncrypted] takes it.
  static Future<Pool> open(
    String target, {
    ConnectOptions options = const ConnectOptions(),
    int minSize = 0,
    int maxSize = 10,
    Duration timeout = const Duration(seconds: 30),
    Duration? maxLifetime = const Duration(hours: 1),
    Duration? maxIdle = const Duration(minutes: 10),
    bool reset = true,
    Uint8List? encryptionKey,
  }) async {
    final t = parseTarget(target, options);
    Database? db;
    Future<Client> Function() make;
    if (t is FileTarget) {
      final opened = encryptionKey == null
          ? await Database.open(t.path, t.options)
          : await Database.openEncrypted(t.path, encryptionKey, options: t.options);
      db = opened;
      make = () => opened.connect(user: options.user, database: options.database, clientName: options.clientName);
    } else {
      if (encryptionKey != null) throw NucleusError('encryptionKey is for a database in this process', '22023');
      make = () => connect(t as ConnectOptions);
    }
    return Pool(
      make,
      minSize: minSize,
      maxSize: maxSize,
      timeout: timeout,
      maxLifetime: maxLifetime,
      maxIdle: maxIdle,
      reset: reset,
    ).._owned = db;
  }

  // --- lending ---------------------------------------------------------------

  /// A connection, the caller's until [release]: one idle, a new one while
  /// the pool is under [maxSize], or the first given back within [wait]
  /// (the pool's [timeout] by default).
  Future<Client> acquire([Duration? wait]) async {
    final limit = wait ?? timeout;
    final deadline = _now() + (limit > _longest ? _longest : limit);
    for (;;) {
      if (_closed) throw PoolClosed();
      final now = _now();
      var stale = false;
      while (_idle.isNotEmpty) {
        final slot = _idle.removeLast();
        if (slot.client.isClosed || _expired(slot, now)) {
          unawaited(_quietClose(slot.client));
          stale = true;
          continue;
        }
        _lent[slot.client] = slot;
        if (stale) unawaited(_topUp());
        return slot.client;
      }
      if (stale) unawaited(_topUp());
      if (_size < maxSize) {
        _making++;
        Client c;
        try {
          c = await _make();
        } catch (_) {
          _making--;
          _wake();
          rethrow;
        }
        _making--;
        if (_closed) {
          unawaited(_quietClose(c));
          throw PoolClosed();
        }
        _lent[c] = _Slot(c);
        return c;
      }
      final left = deadline - now;
      if (left <= Duration.zero) {
        throw PoolTimeout(
          'no connection came free within ${limit.inMilliseconds} ms '
          '($maxSize lent; raise maxSize, or give them back sooner)',
        );
      }
      await _wait(left);
    }
  }

  /// Gives back a connection [acquire] lent: left clean and kept for the
  /// next borrower — or closed, if it broke, cannot be left clean, or has
  /// lived its [maxLifetime].  Lent until then: counted in the size while
  /// it is cleaned.
  Future<void> release(Client c) async {
    final slot = _lent[c];
    if (slot == null) throw NucleusError('this connection is not one the pool lent');
    var keep = !_closed && await _clean(c);
    final life = maxLifetime;
    if (keep && life != null && _now() - slot.born >= life) keep = false;
    _lent.remove(c);
    if (keep && !_closed) {
      slot.idleSince = _now();
      _idle.add(slot);
      _wake();
      return;
    }
    _wake();
    await _quietClose(c);
    unawaited(_topUp());
  }

  // --- for a statement, a transaction, a function ------------------------------

  /// [Client.query] on a connection lent for that statement.
  Future<Result> query(String sql, [List<Object?> params = const []]) => connection((c) => c.query(sql, params));

  /// [Client.queryAll] on a connection lent for those statements.
  Future<List<Result>> queryAll(String sql, [List<Object?> params = const []]) =>
      connection((c) => c.queryAll(sql, params));

  /// [fn] with a connection for as long as it runs (session mode: what it
  /// sets holds until it returns), given back after.
  Future<T> connection<T>(Future<T> Function(Client c) fn, {Duration? wait}) async {
    final c = await acquire(wait);
    try {
      return await fn(c);
    } finally {
      await release(c);
    }
  }

  /// [fn] with a connection in a transaction block: committed when it
  /// returns, rolled back if it throws, then given back (transaction mode).
  Future<T> transaction<T>(Future<T> Function(Client c) fn, {Duration? wait}) => connection((c) async {
    await c.query('BEGIN');
    T value;
    try {
      value = await fn(c);
    } catch (_) {
      if (c.status != TransactionStatus.idle && !c.isClosed) {
        try {
          await c.query('ROLLBACK');
        } catch (_) {}
      }
      rethrow;
    }
    if (c.status != TransactionStatus.idle) await c.query('COMMIT');
    return value;
  }, wait: wait);

  // --- the pool itself -----------------------------------------------------------

  /// `size` (open or being made), `idle`, `lent`, `waiting`.
  Map<String, int> stats() => {'size': _size, 'idle': _idle.length, 'lent': _lent.length, 'waiting': _waiters.length};

  /// Closes the idle connections now and each lent one when it is given
  /// back; [acquire] throws [PoolClosed] from then on.
  Future<void> close() async {
    _closed = true;
    final idle = List.of(_idle);
    _idle.clear();
    for (final w in List.of(_waiters)) {
      if (!w.isCompleted) w.complete();
    }
    _waiters.clear();
    await Future.wait(idle.map((s) => _quietClose(s.client)));
    final db = _owned;
    _owned = null;
    // Its lent sessions end with it.
    await db?.close();
  }

  int get _size => _idle.length + _lent.length + _making;

  bool _expired(_Slot slot, Duration now) {
    final life = maxLifetime, idle = maxIdle;
    if (life != null && now - slot.born >= life) return true;
    return idle != null && now - slot.idleSince >= idle && _size > minSize;
  }

  /// Waits until a connection is given back, or [left] passes.
  Future<void> _wait(Duration left) async {
    final w = Completer<void>();
    _waiters.add(w);
    final timer = Timer(left, () {
      if (!w.isCompleted) w.complete();
    });
    await w.future;
    timer.cancel();
    _waiters.remove(w);
  }

  void _wake() {
    for (final w in _waiters) {
      if (!w.isCompleted) {
        w.complete();
        return;
      }
    }
  }

  /// Whether [c] was left as its login left it.  A cursor left unread is
  /// stopped by the first statement (read again, it throws).
  Future<bool> _clean(Client c) async {
    if (c.isClosed) return false;
    try {
      if (c.status != TransactionStatus.idle) await c.query('ROLLBACK');
      if (reset) {
        await _reset(c);
      } else {
        // Nothing else to run: the cursor stopped by a statement of nothing.
        await c.query('SELECT 1');
      }
      return c.status == TransactionStatus.idle;
    } catch (_) {
      return false;
    }
  }

  Future<void> _reset(Client c) async {
    if (_discardAll) {
      try {
        await c.query('DISCARD ALL');
        return;
      } on NucleusError catch (e) {
        // A server before 0.4.6: no DISCARD ALL.
        if (e.code != '42601' && e.code != '0A000') rethrow;
        _discardAll = false;
      }
    }
    await c.query('RESET ALL');
    await c.query('RESET ROLE');
    await c.query('UNSUBSCRIBE ALL');
  }

  /// Back to [minSize].
  Future<void> _topUp() async {
    while (!_closed && _size < minSize) {
      _making++;
      Client c;
      try {
        c = await _make();
      } catch (_) {
        _making--;
        return;
      }
      _making--;
      if (_closed) {
        await _quietClose(c);
        return;
      }
      _idle.insert(0, _Slot(c));
      _wake();
    }
  }
}
