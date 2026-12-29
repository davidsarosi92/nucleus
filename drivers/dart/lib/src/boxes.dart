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

//
// A box used as a cache takes limits (gh #83, box_limits.dart): its
// documents then hold when they were written too, `at`.  A box may also be
// held in memory and read at once (gh #82, memory_box.dart).

import 'dart:async';
import 'dart:convert';

import 'box_limits.dart';
import 'client.dart';
import 'values.dart';

export 'box_limits.dart' show BoxLimits, BoxStats, Evict;

part 'memory_box.dart';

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
  final Map<String, Future<MemoryBox>> _memory = {};
  final Set<Client> _watchers = {};

  /// Boxes on [db]; [session] opens another connection to the same
  /// database (for `watch`).
  BoxStore(this._db, this._session);

  /// The connection the boxes use (for SQL of your own beside them).
  Client get client => _db;

  /// The box [name] (a collection, made if missing).  With [limits] it
  /// holds only so much: entries leave as others are put
  /// ([BoxLimits.evict] says which first).  The limits are this box
  /// object's, not the collection's: another program without them puts
  /// what it likes, counted here once the box is opened again.  Open
  /// already, the box is as it was opened.
  Future<Box<V>> box<V>(String name, {BoxLimits? limits}) async {
    final open = _boxes[name];
    if (open is Box<V>) return open;
    if (open != null) throw NucleusError('box $name is open with another value type', '42804');
    final box = await _make<V>(name, limits);
    _boxes[name] = box;
    if (box._keeper != null) await box._begin();
    return box;
  }

  Future<Box<V>> _make<V>(String name, BoxLimits? limits) async {
    await _db.query('CREATE COLLECTION IF NOT EXISTS ${ident(name)}');
    return Box<V>._(this, name, limits == null ? null : Keeper(limits));
  }

  /// The box [name] held in memory: every entry read now, then `get` and
  /// the like answer at once and writes go behind ([MemoryBox]).
  ///
  /// - [limits]: as [box]'s, entries leaving memory and database alike.
  /// - [onError]: called with what keeps a write from the database.
  /// - [follow]: what other sessions write to the box is taken over (a
  ///   live query, on a session of its own); else it is the only writer.
  /// - [frozen]: the caller's promise that a value put, or read, is never
  ///   changed afterwards.  It is then encoded when it is written, not at
  ///   each put, and a put that changes nothing writes nothing.  What only
  ///   the encoding tells comes later: a value json does not hold (`22023`)
  ///   or one larger than [BoxLimits.maxBytes] (`53400`) fails the put's
  ///   [Future], and its entry leaves the box.
  /// - [copy]: values are copied on their way in and out, so changing one
  ///   in the hand does not change the box's; else they are shared, as in
  ///   a [Map].
  ///
  /// Open already, the box is as it was opened.
  Future<MemoryBox<V>> memoryBox<V>(
    String name, {
    BoxLimits? limits,
    void Function(Object error, StackTrace stack)? onError,
    bool follow = false,
    bool copy = false,
    bool frozen = false,
  }) async {
    final open = _memory[name] ??= () async {
      final keeper = limits == null ? null : Keeper(limits);
      final box = MemoryBox<V>._(await _make<V>(name, null), keeper, copy, frozen, follow, onError);
      try {
        await box._open();
      } catch (_) {
        await box._end();
        rethrow;
      }
      return box;
    }();
    final MemoryBox box;
    try {
      box = await open;
    } catch (_) {
      if (identical(_memory[name], open)) _memory.remove(name);
      rethrow;
    }
    if (box is MemoryBox<V>) return box;
    throw NucleusError('box $name is open with another value type', '42804');
  }

  /// Whether box [name] exists.
  Future<bool> boxExists(String name) async =>
      (await _db.query('SELECT count(*) FROM nc_catalog.tables WHERE name = \$1', [name])).rows[0][0] != 0;

  /// Deletes box [name] and its entries.
  Future<void> deleteBox(String name) async {
    _boxes.remove(name);
    final memory = await _memory[name];
    if (memory != null) {
      await memory.close().catchError((_) {}); // (What it could not write goes with the box.)
      if (!memory._closed) await memory._end();
    }
    await _db.query('DROP COLLECTION IF EXISTS ${ident(name)}');
  }

  /// Closes the store's connections (and a database in this process that
  /// the store opened), once what its boxes in memory hold is written; it
  /// throws, everything closed, where that failed.
  Future<void> close() async {
    (Object, StackTrace)? failed;
    for (final open in List.of(_memory.values)) {
      final box = await open;
      try {
        await box.close();
      } catch (e, s) {
        failed ??= (e, s);
        await box._end();
      }
    }
    for (final box in _boxes.values) {
      try {
        await box.flush();
      } catch (_) {} // (Only when each entry was last read.)
    }
    for (final w in List.of(_watchers)) {
      await w.close();
    }
    await _db.close();
    if (failed != null) Error.throwWithStackTrace(failed.$1, failed.$2);
  }
}

/// An entry to be written: its document, as json — made at once, or
/// ([_Put.later]) when it is asked for, of the value as it is then.
class _Put {
  final Object key;
  final int at = Keeper.now();
  Object? _value;
  String? _doc;

  /// What [BoxLimits.maxBytes] counts, where [counted]: a guess until the
  /// document is made.
  int bytes;
  final bool counted;

  _Put(this.key, Object? value, {required this.counted}) : _value = value, bytes = 0 {
    _checked(key);
    encode();
  }

  _Put.later(this.key, this._value, this.bytes, {required this.counted});

  bool get isEncoded => _doc != null;
  String get doc => _doc!;

  void encode() {
    if (_doc != null) return;
    final String k = jsonEncode(key), v;
    try {
      v = Json(_value).text;
    } catch (e) {
      throw _notJson(key, e);
    }
    if (counted) bytes = _utf8Length(v) + _utf8Length(k);
    _doc = '{"_id":$k,"v":$v,"at":$at}';
    _value = null;
  }
}

NucleusError _notJson(Object key, Object e) => NucleusError('the value at $key is not what json holds: $e', '22023');

/// How many bytes [s] is in UTF-8, without making them (a lone half of a
/// surrogate pair is written as U+FFFD).
int _utf8Length(String s) {
  var n = s.length;
  for (var i = 0; i < s.length; i++) {
    final c = s.codeUnitAt(i);
    if (c < 0x80) continue;
    if (c < 0x800) {
      n += 1;
    } else if (c & 0xFC00 == 0xD800 && i + 1 < s.length && s.codeUnitAt(i + 1) & 0xFC00 == 0xDC00) {
      n += 2;
      i++;
    } else {
      n += 2;
    }
  }
  return n;
}

/// An entry read.
class _Stored<V> {
  final Object key;
  final V value;
  final int bytes;
  final int at;
  _Stored(this.key, this.value, this.bytes, this.at);
}

Object _checked(Object key) {
  if (key is! String && key is! int) throw NucleusError("a box's key is a String or an int", '22023');
  return key;
}

/// A box: a map from keys (String or int) to values (anything jsonEncode
/// takes), stored in the database.
class Box<V> {
  final BoxStore _store;

  /// Its name, which is its collection's.
  final String name;

  final Keeper? _keeper;

  Box._(this._store, this.name, this._keeper);

  Client get _db => _store._db;
  String get _t => ident(name);

  static Json _key(Object key) => Json(_checked(key));

  static const _upsert = r'(doc) VALUES ($1) ON CONFLICT (_id) DO UPDATE SET doc = excluded.doc';

  // ------------------------------------------------ as a cache, with limits

  static const _order = 'nucleus_box_order';

  /// The entries, [keeper] told of each, in the order they were last read.
  Future<List<_Stored<V>>> _load(Client db, Keeper? keeper) async {
    final size = keeper == null ? '0' : "octet_length((doc -> 'v')::text) + octet_length(_id::text)";
    final r = await db.query("SELECT _id, doc -> 'v', $size, doc -> 'at' FROM $_t ORDER BY _id");
    final all = [for (final row in r.rows) _stored<V>(row)];
    if (keeper != null) {
      for (final e in List.of(all)..sort((a, b) => a.at.compareTo(b.at))) {
        keeper.put(e.key, e.bytes, e.at);
      }
      await _arrange(db, keeper);
    }
    return all;
  }

  // (One written without limits says no time: it counts from now.)
  static _Stored<V> _stored<V>(ResultRow row) =>
      _Stored(row[0]!, row[1] as V, row[2] as int, row[3] is int ? row[3] as int : Keeper.now());

  Future<Map<Object, _Stored<V>>> _read(Client db, List<Object> keys) async {
    final sql =
        "SELECT _id, doc -> 'v', octet_length((doc -> 'v')::text) + octet_length(_id::text), doc -> 'at' "
        'FROM $_t WHERE _id = \$1';
    final out = <Object, _Stored<V>>{};
    for (final r in await db.pipeline([
      for (final k in keys) Statement(sql, [_key(k)]),
    ])) {
      if (r is NucleusError) throw r;
      for (final row in (r as Result).rows) {
        final e = _stored<V>(row);
        out[e.key] = e;
      }
    }
    return out;
  }

  /// [w] in one commit (or in the transaction [db] is in).
  Future<void> _write(Client db, _Writes w) async {
    final own = db.status == TransactionStatus.idle;
    final results = await db.pipeline([
      if (own) const Statement('BEGIN'),
      if (w.clear) Statement('DELETE FROM $_t'),
      for (final e in w.entries.entries)
        if (e.value case final put?)
          Statement('INSERT INTO $_t $_upsert', [Json.text(put.doc)])
        else if (!w.clear)
          Statement('DELETE FROM $_t WHERE _id = \$1', [_key(e.key)]),
      if (own) const Statement('COMMIT'),
    ]);
    for (final r in results) {
      if (r is NucleusError) {
        if (own && db.status != TransactionStatus.idle) await db.query('ROLLBACK');
        throw r;
      }
    }
  }

  Future<void> _saveOrder(Client db, Keeper keeper) async {
    keeper.moved = false;
    await db.query('CREATE COLLECTION IF NOT EXISTS $_order');
    await db.query('INSERT INTO $_order $_upsert', [
      Json({'_id': name, 'keys': List.of(keeper.order)}),
    ]);
  }

  /// Counts what the box holds, and lets go of what is over.
  Future<void> _begin() async {
    await _count();
    await _change(const {}, const []);
  }

  Future<void> _count() async {
    final size = "octet_length((doc -> 'v')::text) + octet_length(_id::text)";
    final keeper = _keeper!..clear();
    final r = await _db.query("SELECT _id, $size, doc -> 'at' FROM $_t");
    int at(ResultRow row) => row[2] is int ? row[2] as int : Keeper.now();
    for (final row in List.of(r.rows)..sort((a, b) => at(a).compareTo(at(b)))) {
      keeper.put(row[0]!, row[1] as int, at(row));
    }
    await _arrange(_db, keeper);
  }

  Future<void> _arrange(Client db, Keeper keeper) async {
    if (keeper.limits.evict != Evict.lru || !await _store.boxExists(_order)) return;
    final saved = await db.query("SELECT doc -> 'keys' FROM $_order WHERE _id = \$1", [Json(name)]);
    if (saved.rows.isNotEmpty) keeper.arrange(saved.rows[0][0] as List);
  }

  /// Puts and deletes with the limits kept, in one commit.
  Future<void> _change(Map<Object, V> put, Iterable<Object> delete) async {
    final keeper = _keeper!;
    final puts = {for (final e in put.entries) e.key: _Put(e.key, e.value, counted: true)};
    keeper.admit({for (final e in puts.entries) e.key: e.value.bytes});
    final w = _Writes();
    for (final e in puts.entries) {
      keeper.put(e.key, e.value.bytes, e.value.at);
      w.entries[e.key] = e.value;
    }
    for (final k in delete) {
      keeper.remove(_checked(k));
      w.entries[k] = null;
    }
    for (final k in [...keeper.expire(), ...keeper.evict()]) {
      w.entries[k] = null;
    }
    if (w.entries.isEmpty) return;
    try {
      await _write(_db, w);
    } catch (_) {
      // (What it holds is as before: counted again.)
      await _recount();
      rethrow;
    }
  }

  Future<void> _recount() async {
    try {
      if (_db.status != TransactionStatus.failed) await _count();
    } catch (_) {} // (The write's error is the one to say.)
  }

  /// The condition that an entry is not too old yet, its bound parameter
  /// [n] ([_cut]).
  String _fresh(String before, [int n = 1]) =>
      _keeper?.limits.maxAge == null ? '' : "$before (doc ->> 'at' IS NULL OR (doc ->> 'at')::bigint > \$$n::bigint)";

  List<Object?> get _cut => [?_keeper?.oldest];

  /// What it holds, and what left it for its limits.  (A box without
  /// limits counts its entries alone.)
  Future<BoxStats> stats() async {
    final k = _keeper;
    return BoxStats(await length, k?.bytes ?? 0, k?.evictions ?? 0, k?.expired ?? 0);
  }

  /// Saves the order its entries were last read in, for a box with
  /// [Evict.lru]: what leaves first once it is opened again.  (Its entries
  /// need no flush: each write is durable as it completes.)
  Future<void> flush() async {
    final k = _keeper;
    if (k != null && k.moved && k.limits.evict == Evict.lru) await _saveOrder(_db, k);
  }

  // -------------------------------------------------------------------------

  /// Puts [value] at [key] (replacing what was there).
  Future<void> put(Object key, V value) => _keeper != null
      ? _change({key: value}, const [])
      : _db.query('INSERT INTO $_t (doc) VALUES (\$1) ON CONFLICT (_id) DO UPDATE SET doc = excluded.doc', [
          Json({'_id': key, 'v': value}),
        ]);

  /// Puts every entry of [entries], all or none.
  Future<void> putAll(Map<Object, V> entries) async {
    if (_keeper != null) return _change(entries, const []);
    await _db.executeMany('INSERT INTO $_t (doc) VALUES (\$1) ON CONFLICT (_id) DO UPDATE SET doc = excluded.doc', [
      for (final e in entries.entries)
        [
          Json({'_id': e.key, 'v': e.value}),
        ],
    ]);
  }

  /// The value at [key], or [defaultValue].
  Future<V?> get(Object key, {V? defaultValue}) async {
    final r = await _db.query('SELECT doc -> \'v\' FROM $_t WHERE _id = \$1${_fresh(' AND', 2)}', [_key(key), ..._cut]);
    if (r.rows.isNotEmpty) _keeper?.read(key);
    return r.rows.isEmpty ? defaultValue : r.rows[0][0] as V?;
  }

  /// Whether there is a value at [key].
  Future<bool> containsKey(Object key) async =>
      (await _db.query('SELECT 1 FROM $_t WHERE _id = \$1${_fresh(' AND', 2)}', [_key(key), ..._cut])).rows.isNotEmpty;

  /// Deletes the value at [key].
  Future<void> delete(Object key) =>
      _keeper != null ? _change(const {}, [key]) : _db.query('DELETE FROM $_t WHERE _id = \$1', [_key(key)]);

  /// Deletes the values at [keys].
  Future<void> deleteAll(Iterable<Object> keys) async {
    if (_keeper != null) return _change(const {}, keys);
    await _db.executeMany('DELETE FROM $_t WHERE _id = \$1', [
      for (final k in keys) [_key(k)],
    ]);
  }

  /// The keys, in json values' order (texts before numbers).
  Future<List<Object>> keys() async => [
    for (final r in (await _db.query('SELECT _id FROM $_t${_fresh(' WHERE')} ORDER BY _id', _cut)).rows) r[0]!,
  ];

  /// The values, in the keys' order.
  Future<List<V>> values() async => [
    for (final r in (await _db.query('SELECT doc -> \'v\' FROM $_t${_fresh(' WHERE')} ORDER BY _id', _cut)).rows)
      r[0] as V,
  ];

  /// The entries as a map.
  Future<Map<Object, V>> toMap() async => {
    for (final r in (await _db.query('SELECT _id, doc -> \'v\' FROM $_t${_fresh(' WHERE')} ORDER BY _id', _cut)).rows)
      r[0]!: r[1] as V,
  };

  /// How many entries.
  Future<int> get length async =>
      (await _db.query('SELECT count(*)::int FROM $_t${_fresh(' WHERE')}', _cut)).rows[0][0] as int;

  /// Deletes every entry; how many there were.
  Future<int> clear() async {
    final n = (await _db.query('DELETE FROM $_t')).count;
    _keeper?.clear();
    return n;
  }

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
      final live = await c.subscribe('SELECT _id, doc -> \'v\' AS v FROM ${_box._t}$where', [
        if (key != null) Box._key(key),
      ]);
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
