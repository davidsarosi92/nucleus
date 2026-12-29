// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

part of 'boxes.dart';

/// What is to be written: the entries put (their json) and deleted
/// (null), after everything is, if [clear].
class _Writes {
  bool clear = false;
  final Map<Object, _Put?> entries = {};
  final Completer<void> done = Completer();

  /// Puts [before]'s under these: what these say of a key stands.
  void after(_Writes before) {
    if (clear) return;
    clear = before.clear;
    for (final e in before.entries.entries) {
      entries.putIfAbsent(e.key, () => e.value);
    }
  }
}

/// A box held in memory ([BoxStore.memoryBox]): read at once, no [Future]
/// to wait for, and written behind.
///
/// A write changes memory at once and returns a [Future] that completes
/// when it is durable.  Writes made while one is on its way are joined:
/// a key put ten times meanwhile is written once.  What is written is the
/// value as it was when it was put, so each put encodes it; for a box
/// opened `frozen` it is encoded when it is written.
///
/// **A write that fails** leaves memory as it is and is kept
/// ([unsaved]): it goes again with the next write, or with [flush].  Its
/// error is the [Future]'s, and `onError`'s where one was given — then a
/// [Future] nobody waits for raises nothing.
///
/// The box takes itself for the only writer, unless it was opened to
/// `follow` what others write.
class MemoryBox<V> {
  /// The box under it, read from the database: its `watch` reports these
  /// writes too, as they commit.
  final Box<V> box;
  final Keeper? _keeper;
  final bool _copy;
  final bool _frozen;
  final bool _follow;
  final void Function(Object error, StackTrace stack)? _onError;

  final Map<Object, V> _values = {};
  Client? _session;
  Future<void>? _running;
  _Writes? _waiting;
  _Writes? _writing;
  _Writes? _unsaved;
  bool _closed = false;
  Future<void>? _closing;

  StreamSubscription<BoxEvent>? _following;
  bool _loaded = false;
  bool _reading = false;
  final Set<Object> _changed = {};
  final Set<Object> _touched = {};
  bool _touchedAll = false;

  MemoryBox._(this.box, this._keeper, this._copy, this._frozen, this._follow, this._onError);

  String get name => box.name;

  Future<void> _open() async {
    final db = await _client();
    if (_follow) {
      // (Set up before the entries are read, so none is missed.)
      _following = (await box.watching()).listen(
        (e) => _seen(e.key),
        onError: (Object e, StackTrace s) => _failed(e, s),
      );
    }
    final keeper = _keeper;
    for (final e in await box._load(db, keeper)) {
      _values[e.key] = e.value;
    }
    _loaded = true;
    if (keeper != null) _makeRoom();
    if (_changed.isNotEmpty) unawaited(_readChanged());
  }

  // ------------------------------------------------------------- it is read

  /// The value at [key], or [defaultValue].
  V? get(Object key, {V? defaultValue}) {
    if (!containsKey(key)) return defaultValue;
    _keeper?.read(key);
    final v = _values[key];
    return _copy ? _copyOf(v) as V? : v;
  }

  V? operator [](Object key) => get(key);

  /// Whether there is a value at [key].
  bool containsKey(Object key) {
    _open_();
    if (_keeper?.isExpired(key) ?? false) _makeRoom();
    return _values.containsKey(key);
  }

  /// The keys, as they were at the call: those read when the box was
  /// opened in key order, then in the order they were first put.
  List<Object> get keys => List.of(_all.keys);

  /// The values, in the keys' order.
  List<V> get values => List.of(toMap().values);

  /// The entries, a map of the caller's own (the values shared, unless
  /// the box copies them).
  Map<Object, V> toMap() => {for (final e in _all.entries) e.key: _copy ? _copyOf(e.value) as V : e.value};

  /// How many entries.
  int get length => _all.length;
  bool get isEmpty => length == 0;
  bool get isNotEmpty => length != 0;

  Map<Object, V> get _all {
    _open_();
    if (_keeper?.limits.maxAge != null) _makeRoom();
    return _values;
  }

  /// What it holds, and what left it for its limits.  (`frozen`, a new
  /// value's bytes are counted once it is written.)
  BoxStats get stats => BoxStats(length, _keeper?.bytes ?? 0, _keeper?.evictions ?? 0, _keeper?.expired ?? 0);

  void _open_() {
    if (_closed) throw NucleusError('box $name is closed', '08003');
  }

  // ---------------------------------------------------------- it is written

  /// Puts [value] at [key]; completes once it is durable.
  Future<void> put(Object key, V value) => putAll({key: value});

  /// Puts every entry of [entries], in one commit.
  Future<void> putAll(Map<Object, V> entries) {
    _open_();
    final keeper = _keeper;
    // (Where nothing leaves to make room, a put past a limit is refused at
    // once: its size is wanted now.)
    final later = _frozen && keeper?.limits.evict != Evict.none;
    final puts = <Object, _Put>{};
    final held = <Object, V>{};
    for (final MapEntry(:key, :value) in entries.entries) {
      _checked(key);
      if (_isHeld(key, value)) {
        held[key] = value;
      } else if (later) {
        final v = held[key] = _copy ? _copied(key, value) : value;
        puts[key] = _Put.later(key, v, keeper?.sizeOf(key) ?? 0, counted: keeper != null);
      } else {
        puts[key] = _Put(key, value, counted: keeper != null);
        held[key] = _copy ? _copyOf(value) as V : value;
      }
    }
    if (!later) keeper?.admit({for (final e in puts.entries) e.key: e.value.bytes});
    final w = puts.isEmpty ? null : _writes();
    for (final MapEntry(:key, :value) in held.entries) {
      final put = puts[key];
      if (put == null) {
        keeper?.read(key);
        if (!_copy) _values[key] = value;
        continue;
      }
      _values[key] = value;
      keeper?.put(key, put.bytes, put.at);
      w!.entries[key] = put;
      _touch(key);
    }
    if (w == null) return _durable();
    _makeRoom();
    return w.done.future;
  }

  /// Whether putting [value] at [key] changes nothing.  Only of a `frozen`
  /// box can that be told, and only where the time of the write does not
  /// count, nor others write.
  bool _isHeld(Object key, V value) {
    if (!_frozen || _follow || !_values.containsKey(key)) return false;
    final limits = _keeper?.limits;
    if (limits != null && (limits.maxAge != null || limits.evict == Evict.oldest)) return false;
    // (To be written still, not encoded yet: the new one goes instead.)
    if (_waiting?.entries.containsKey(key) ?? false) return false;
    return _isSame(_values[key], value);
  }

  V _copied(Object key, V value) {
    try {
      return _copyOf(value) as V;
    } catch (e) {
      throw _notJson(key, e); // (One that holds itself, or keys no text.)
    }
  }

  /// Deletes the value at [key].
  Future<void> delete(Object key) => deleteAll([key]);

  /// Deletes the values at [keys].
  Future<void> deleteAll(Iterable<Object> keys) {
    _open_();
    final all = [for (final k in keys) _checked(k)];
    final w = _writes();
    for (final k in all) {
      _drop(w, k);
    }
    return w.done.future;
  }

  /// Deletes every entry.
  Future<void> clear() {
    _open_();
    final w = _writes();
    _values.clear();
    _keeper?.clear();
    w.clear = true;
    w.entries.clear();
    if (_reading) _touchedAll = true;
    return w.done.future;
  }

  /// How many entries are changed in memory and not yet durable.
  int get unsaved => {
    for (final w in [_unsaved, _writing, _waiting]) ...?w?.entries.keys,
  }.length;

  /// Completes once every write made so far is durable, those that failed
  /// before tried again: for when an app goes to the background.  Throws
  /// what keeps them from it.
  Future<void> flush() async {
    if (!_closed || _closing != null) {
      final keeper = _keeper;
      await _durable();
      if (keeper != null && keeper.moved && keeper.limits.evict == Evict.lru) {
        await box._saveOrder(await _client(), keeper);
      }
    }
  }

  /// Completes once every write made so far is durable.
  Future<void> _durable() {
    if (_unsaved != null || _waiting != null) return _writes().done.future;
    return _writing?.done.future ?? Future.value();
  }

  /// [flush], then the box is closed.  A write that fails leaves it open.
  Future<void> close() => _closing ??= () async {
    try {
      if (_closed) return;
      await flush();
      await _end();
    } finally {
      if (!_closed) _closing = null;
    }
  }();

  Future<void> _end() async {
    _closed = true;
    box._store._memory.remove(name);
    await _following?.cancel();
    await _session?.close();
  }

  void _drop(_Writes w, Object key) {
    _values.remove(key);
    _keeper?.remove(key);
    w.entries[key] = null;
    _touch(key);
  }

  /// Lets go of what is too old or over the limits.
  void _makeRoom() {
    final keeper = _keeper;
    if (keeper == null) return;
    final gone = [...keeper.expire(), ...keeper.evict()];
    if (gone.isEmpty) return;
    final own = _waiting == null;
    final w = _writes();
    for (final key in gone) {
      _drop(w, key);
    }
    // (Nobody asked for this one: its failure is `onError`'s, or comes
    // with the next write's.)
    if (own) w.done.future.ignore();
  }

  /// The writes the next commit makes, and that commit on its way.
  _Writes _writes() {
    final w = _waiting ??= _Writes();
    final before = _unsaved;
    if (before != null) {
      _unsaved = null;
      w.after(before);
    }
    _running ??= _write();
    return w;
  }

  Future<void> _write() async {
    // (What this turn of the event loop puts goes together.)
    await null;
    while (_waiting != null) {
      final w = _writing = _waiting!;
      _waiting = null;
      final refused = _encode(w);
      try {
        await box._write(await _client(), w);
        _writing = null;
        if (refused == null) {
          w.done.complete();
        } else {
          if (_onError != null) w.done.future.ignore();
          w.done.completeError(refused, StackTrace.current);
        }
      } catch (e, s) {
        _writing = null;
        final next = _waiting;
        if (next != null) {
          next.after(w);
        } else {
          _unsaved = _Writes()..after(w);
        }
        if (_onError != null) w.done.future.ignore();
        w.done.completeError(e, s);
        _failed(e, s);
      }
    }
    _running = null;
  }

  /// Encodes the values of [w] put to be encoded later, whose sizes are
  /// known then: what is over the limits leaves in the same commit.  A
  /// value that cannot be written leaves the box, that the rest be; the
  /// first one's error is returned.
  Object? _encode(_Writes w) {
    // (Called as [w] is taken: it has the last value of each of its keys.)
    if (!_frozen) return null;
    final keeper = _keeper;
    Object? refused;
    for (final put in List.of(w.entries.values)) {
      if (put == null || put.isEncoded) continue;
      try {
        put.encode();
        keeper?.admit({put.key: put.bytes});
        keeper?.resize(put.key, put.bytes);
      } catch (e, s) {
        refused ??= e;
        _drop(w, put.key);
        _failed(e, s);
      }
    }
    for (final key in keeper?.evict() ?? const <Object>[]) {
      _drop(w, key);
    }
    return refused;
  }

  void _failed(Object e, StackTrace s) => _onError?.call(e, s);

  /// The box's own session: a write is never part of a transaction the
  /// store's connection is in.  Another one once it is gone.
  Future<Client> _client() async {
    final now = _session;
    if (now != null && !now.isClosed) return now;
    return _session = await box._store._session();
  }

  // -------------------------------------------------- what others write

  void _touch(Object key) {
    if (_reading) _touched.add(key);
  }

  void _seen(Object key) {
    _changed.add(key);
    if (_loaded && !_reading) unawaited(_readChanged());
  }

  /// Reads the changed entries again and takes them over, but for those
  /// changed here meanwhile or still to be written: ours come after.
  Future<void> _readChanged() async {
    _reading = true;
    try {
      while (_changed.isNotEmpty && !_closed) {
        final keys = List.of(_changed);
        _changed.clear();
        _touched.clear();
        _touchedAll = false;
        final now = await box._read(await _client(), keys);
        if (_touchedAll || _closed) continue;
        bool ours(Object k) =>
            _touched.contains(k) ||
            [_unsaved, _writing, _waiting].any((w) => w != null && (w.clear || w.entries.containsKey(k)));
        for (final k in keys) {
          if (ours(k)) continue;
          final e = now[k];
          if (e == null) {
            _values.remove(k);
            _keeper?.remove(k);
          } else {
            _values[k] = e.value;
            _keeper?.put(k, e.bytes, e.at);
          }
        }
        _makeRoom();
      }
    } catch (e, s) {
      if (!_closed) _failed(e, s);
    } finally {
      _reading = false;
    }
  }
}

/// Whether [a] and [b] are the same json, for sure: of other objects than
/// json's only the same one is.
bool _isSame(Object? a, Object? b, [int depth = 0]) {
  // (Of numbers `identical` compares the value, and 1 is not 1.0.)
  if (identical(a, b)) return true;
  if (depth > 500) return false;
  if (a is String) return a == b;
  if (a is Map) {
    if (b is! Map || a.length != b.length) return false;
    for (final MapEntry(:key, :value) in a.entries) {
      final other = b[key];
      if (other == null && !b.containsKey(key) || !_isSame(value, other, depth + 1)) return false;
    }
    return true;
  }
  if (a is List) {
    if (b is! List || a.length != b.length) return false;
    for (var i = 0; i < a.length; i++) {
      if (!_isSame(a[i], b[i], depth + 1)) return false;
    }
    return true;
  }
  return false;
}

/// [v], json's, its maps and lists made anew.
Object? _copyOf(Object? v) => switch (v) {
  Map() => <String, dynamic>{for (final e in v.entries) e.key as String: _copyOf(e.value)},
  List() => <dynamic>[for (final x in v) _copyOf(x)],
  _ => v,
};
