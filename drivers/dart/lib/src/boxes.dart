// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Boxes (nucleus PLAN.md §M14.36 DF6): Hive's shape — a box is a map of
// keys to values, `put` / `get` / `delete` / `keys` / `values` / `watch` —
// over nucleus.  A box is a collection (§M15, DOCS.md §8.41): each entry
// one document, `{"_id": key, "v": value}`, so the box is also SQL's (and
// MongoDB's requests', and sync's) like any table.  Keys are Strings or
// ints; values anything jsonEncode takes.  Unlike Hive's, a write is
// durable when its future completes, and reads ask the database (its
// cache holds what is used).  `watch` is a live query (§M16.6) on a
// connection of its own.

import 'dart:async';

import 'client.dart';
import 'values.dart';

/// A change [Box.watch] reports: [key] now holds [value], or was deleted.
class BoxEvent {
  final Object key;
  final Object? value;
  final bool deleted;
  const BoxEvent(this.key, this.value, this.deleted);

  @override
  String toString() => deleted ? 'BoxEvent($key deleted)' : 'BoxEvent($key = $value)';
}

/// Where boxes live: a database (in this process, or a server's) and a
/// way to open more sessions on it (each `watch` takes one).
class BoxStore {
  final Client _db;
  final Future<Client> Function() _session;
  final Map<String, Box> _boxes = {};
  final Set<Client> _watchers = {};

  /// Boxes on [db]; [session] opens another connection to the same
  /// database (for `watch`).
  BoxStore(this._db, this._session);

  /// The connection the boxes use (for SQL of your own beside them).
  Client get client => _db;

  /// The box [name] (a collection, made if missing).
  Future<Box<V>> box<V>(String name) async {
    final open = _boxes[name];
    if (open is Box<V>) return open;
    if (open != null) throw NucleusError('box $name is open with another value type', '42804');
    await _db.query('CREATE COLLECTION IF NOT EXISTS ${ident(name)}');
    final box = Box<V>._(this, name);
    _boxes[name] = box;
    return box;
  }

  /// Whether box [name] exists.
  Future<bool> boxExists(String name) async =>
      (await _db.query('SELECT count(*) FROM nc_catalog.tables WHERE name = \$1', [name])).rows[0][0] != 0;

  /// Deletes box [name] and its entries.
  Future<void> deleteBox(String name) async {
    _boxes.remove(name);
    await _db.query('DROP COLLECTION IF EXISTS ${ident(name)}');
  }

  /// Closes the store's connections (and a database in this process that
  /// the store opened).
  Future<void> close() async {
    for (final w in List.of(_watchers)) {
      await w.close();
    }
    await _db.close();
  }
}

/// A box: a map from keys (String or int) to values (anything jsonEncode
/// takes), stored in the database.
class Box<V> {
  final BoxStore _store;

  /// Its name, which is its collection's.
  final String name;

  Box._(this._store, this.name);

  Client get _db => _store._db;
  String get _t => ident(name);

  static Json _key(Object key) {
    if (key is! String && key is! int) throw NucleusError("a box's key is a String or an int", '22023');
    return Json(key);
  }

  /// Puts [value] at [key] (replacing what was there).
  Future<void> put(Object key, V value) => _db.query(
        'INSERT INTO $_t (doc) VALUES (\$1) ON CONFLICT (_id) DO UPDATE SET doc = excluded.doc',
        [Json({'_id': key, 'v': value})],
      );

  /// Puts every entry of [entries], all or none.
  Future<void> putAll(Map<Object, V> entries) async {
    await _db.executeMany(
      'INSERT INTO $_t (doc) VALUES (\$1) ON CONFLICT (_id) DO UPDATE SET doc = excluded.doc',
      [
        for (final e in entries.entries) [Json({'_id': e.key, 'v': e.value})]
      ],
    );
  }

  /// The value at [key], or [defaultValue].
  Future<V?> get(Object key, {V? defaultValue}) async {
    final r = await _db.query('SELECT doc -> \'v\' FROM $_t WHERE _id = \$1', [_key(key)]);
    return r.rows.isEmpty ? defaultValue : r.rows[0][0] as V?;
  }

  /// Whether there is a value at [key].
  Future<bool> containsKey(Object key) async =>
      (await _db.query('SELECT 1 FROM $_t WHERE _id = \$1', [_key(key)])).rows.isNotEmpty;

  /// Deletes the value at [key].
  Future<void> delete(Object key) => _db.query('DELETE FROM $_t WHERE _id = \$1', [_key(key)]);

  /// Deletes the values at [keys].
  Future<void> deleteAll(Iterable<Object> keys) async {
    await _db.executeMany('DELETE FROM $_t WHERE _id = \$1', [
      for (final k in keys) [_key(k)]
    ]);
  }

  /// The keys, in json values' order (texts before numbers).
  Future<List<Object>> keys() async =>
      [for (final r in (await _db.query('SELECT _id FROM $_t ORDER BY _id')).rows) r[0]!];

  /// The values, in the keys' order.
  Future<List<V>> values() async =>
      [for (final r in (await _db.query('SELECT doc -> \'v\' FROM $_t ORDER BY _id')).rows) r[0] as V];

  /// The entries as a map.
  Future<Map<Object, V>> toMap() async => {
        for (final r in (await _db.query('SELECT _id, doc -> \'v\' FROM $_t ORDER BY _id')).rows) r[0]!: r[1] as V
      };

  /// How many entries.
  Future<int> get length async => (await _db.query('SELECT count(*)::int FROM $_t')).rows[0][0] as int;

  /// Deletes every entry; how many there were.
  Future<int> clear() async => (await _db.query('DELETE FROM $_t')).count;

  /// The box's changes as they commit — any connection's, any process's
  /// writing the same database — or [key]'s alone, from when the stream is
  /// listened to (Hive's `watch`).  Listening opens a connection of its own
  /// (a live query, §M16.6); cancelling closes it.  A write made before the
  /// live query is set up is not reported: [watching] waits for that.
  /// In a page (where a wait would hold the engine up) it is polled every
  /// 50 ms, and a key changed twice between two looks comes once, with
  /// its last value.
  Stream<BoxEvent> watch({Object? key}) {
    late final _Watch w;
    final out = StreamController<BoxEvent>(onListen: () => w.start(), onCancel: () => w.cancelled = true);
    w = _Watch(this, key, out);
    return out.stream;
  }

  /// [watch], once its live query is set up: every write that commits
  /// after this future completes is reported.
  Future<Stream<BoxEvent>> watching({Object? key}) async {
    late final _Watch w;
    final out = StreamController<BoxEvent>(onCancel: () => w.cancelled = true);
    w = _Watch(this, key, out);
    w.start();
    await w.ready.future;
    return out.stream;
  }
}

class _Watch {
  final Box _box;
  final Object? _key;
  final StreamController<BoxEvent> _out;
  final Completer<void> ready = Completer();
  bool cancelled = false;

  _Watch(this._box, this._key, this._out);

  void start() => unawaited(_run());

  Future<void> _run() async {
    Client? c;
    try {
      c = await _box._store._session();
      _box._store._watchers.add(c);
      final key = _key;
      final where = key == null ? '' : r' WHERE _id = $1';
      final live = await c.subscribe(
          'SELECT _id, doc -> \'v\' AS v FROM ${_box._t}$where', [if (key != null) Box._key(key)]);
      ready.complete();
      while (!cancelled) {
        // In a page a wait holds the engine up: there, polled.
        final batch = c.canWait ? await live.changes(timeoutMs: 1000) : await live.changes();
        if (!c.canWait && batch.isEmpty) await Future<void>.delayed(const Duration(milliseconds: 50));
        // An update is a row out and a row in under one key: the key's
        // event, commit by commit, is its value then, or its deletion.
        final last = <Object, BoxEvent>{};
        int? at;
        void emit() {
          for (final e in last.values) {
            if (!cancelled) _out.add(e);
          }
          last.clear();
        }

        for (final ch in batch) {
          if (ch.at != at) emit();
          at = ch.at;
          final k = ch.row[0]!;
          if (ch.diff > 0) {
            last[k] = BoxEvent(k, ch.row[1], false);
          } else {
            last.putIfAbsent(k, () => BoxEvent(k, null, true));
          }
        }
        emit();
      }
      await live.close();
    } catch (e, s) {
      if (!ready.isCompleted) ready.completeError(e, s);
      if (!cancelled && !_out.isClosed) _out.addError(e, s);
    } finally {
      if (c != null) {
        _box._store._watchers.remove(c);
        await c.close().catchError((_) {});
      }
      if (!_out.isClosed) await _out.close();
    }
  }
}
