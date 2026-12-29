// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// What a box used as a cache may hold (nucleus gh #83): how many entries,
// how many bytes, how old, and which go first.  The database keeps when an
// entry was written (`at` in its document); when each was last read is
// kept in memory — a read is no write — and saved by `flush` and `close`.

import 'values.dart';

/// Which entries leave a box over its limits first.
enum Evict {
  /// The least recently read or written.
  lru,

  /// The least recently written.
  oldest,

  /// None: a write past a limit is refused (`53400`) and changes nothing.
  none,
}

/// What a box may hold.  Over [maxEntries] or [maxBytes], entries leave
/// until it is at [target] of the limit, so not every write evicts.
class BoxLimits {
  /// At most this many entries.
  final int? maxEntries;

  /// At most this many bytes of values, as json (and their keys).  The
  /// files take more: old versions and the log are there too (the
  /// database's option `checkpoint` bounds the log).
  final int? maxBytes;

  /// An entry older than this (since it was written) is not read any
  /// more, and is deleted.
  final Duration? maxAge;

  /// Which go first.
  final Evict evict;

  /// The keys that never leave for room (they do for [maxAge]).  A box
  /// whose kept entries alone are past a limit stays past it.
  final bool Function(Object key)? keep;

  /// How far below a limit an eviction goes: 0.9 is 90 %.
  final double target;

  const BoxLimits({this.maxEntries, this.maxBytes, this.maxAge, this.evict = Evict.lru, this.keep, this.target = 0.9})
    : assert(maxEntries == null || maxEntries > 0),
      assert(maxBytes == null || maxBytes > 0),
      assert(target > 0 && target <= 1);
}

/// What a box holds, and what has left it since it was opened.
class BoxStats {
  final int entries;

  /// The bytes [BoxLimits.maxBytes] counts (0 for a box without limits).
  final int bytes;

  /// Those that left for room.
  final int evictions;

  /// Those that left for their age.
  final int expired;
  const BoxStats(this.entries, this.bytes, this.evictions, this.expired);

  @override
  String toString() => 'BoxStats($entries entries, $bytes bytes, $evictions evicted, $expired expired)';
}

class _Entry {
  int bytes;
  int at;
  _Entry(this.bytes, this.at);
}

/// The entries of a box with limits, the next to leave first.
class Keeper {
  final BoxLimits limits;
  final Map<Object, _Entry> _entries = {}; // (in the order they were added)
  int _bytes = 0;

  /// None was written before this: nothing to look for sooner.
  int? _first;
  int evictions = 0;
  int expired = 0;

  /// Whether the order changed since it was saved.
  bool moved = false;

  Keeper(this.limits);

  int get length => _entries.length;
  int get bytes => _bytes;
  Iterable<Object> get order => _entries.keys;

  static int now() => DateTime.now().millisecondsSinceEpoch;

  /// The time before which what was written is too old.
  int? get oldest => limits.maxAge == null ? null : now() - limits.maxAge!.inMilliseconds;

  /// Refuses entries (key: bytes) that could never fit, or for which there
  /// is no room and none is to be made.
  void admit(Map<Object, int> put) {
    final maxBytes = limits.maxBytes, maxEntries = limits.maxEntries;
    for (final e in put.entries) {
      if (maxBytes != null && e.value > maxBytes) {
        throw NucleusError("the entry ${e.key} (${e.value} bytes) is larger than the box's limit ($maxBytes)", '53400');
      }
    }
    if (limits.evict != Evict.none) return;
    var bytes = _bytes, entries = _entries.length;
    for (final e in put.entries) {
      final was = _entries[e.key];
      bytes += e.value - (was?.bytes ?? 0);
      if (was == null) entries++;
    }
    final grows = bytes > _bytes || entries > _entries.length;
    if (grows && (maxBytes != null && bytes > maxBytes || maxEntries != null && entries > maxEntries)) {
      throw NucleusError('the box is full ($entries entries, $bytes bytes)', '53400');
    }
  }

  void put(Object key, int bytes, int at) {
    remove(key);
    _entries[key] = _Entry(bytes, at);
    _bytes += bytes;
    if (_first == null || at < _first!) _first = at;
    moved = true;
  }

  /// The bytes of the entry at [key], as far as known (0 without one).
  int sizeOf(Object key) => _entries[key]?.bytes ?? 0;

  /// The entry at [key] takes [bytes]: known only now.
  void resize(Object key, int bytes) {
    final e = _entries[key];
    if (e == null) return;
    _bytes += bytes - e.bytes;
    e.bytes = bytes;
  }

  void remove(Object key) => _bytes -= _entries.remove(key)?.bytes ?? 0;

  void clear() {
    _entries.clear();
    _bytes = 0;
  }

  /// It was read.
  void read(Object key) {
    if (limits.evict != Evict.lru) return;
    final e = _entries.remove(key);
    if (e == null) return;
    _entries[key] = e;
    moved = true;
  }

  bool isExpired(Object key) {
    final cut = oldest, e = _entries[key];
    return cut != null && e != null && e.at <= cut;
  }

  /// Takes out those too old: their keys.
  List<Object> expire() {
    final cut = oldest;
    if (cut == null || _first == null || _first! > cut) return const [];
    final out = [
      for (final e in _entries.entries)
        if (e.value.at <= cut) e.key,
    ];
    out.forEach(remove);
    _first = null;
    for (final e in _entries.values) {
      if (_first == null || e.at < _first!) _first = e.at;
    }
    expired += out.length;
    return out;
  }

  /// Takes out what is over the limits: their keys.
  List<Object> evict() {
    final maxBytes = limits.maxBytes, maxEntries = limits.maxEntries;
    bool over(double part) =>
        maxBytes != null && _bytes > maxBytes * part || maxEntries != null && _entries.length > maxEntries * part;
    if (limits.evict == Evict.none || !over(1)) return const [];
    final out = <Object>[];
    // (Never the last: it was put just now.)
    for (final key in List.of(_entries.keys.take(_entries.length - 1))) {
      if (!over(limits.target)) break;
      if (limits.keep?.call(key) ?? false) continue;
      remove(key);
      out.add(key);
    }
    evictions += out.length;
    return out;
  }

  /// Puts them in the order saved before (keys not in it first: they were
  /// written since by others, or never read).
  void arrange(List<Object?> order) {
    if (limits.evict != Evict.lru) return;
    for (final key in order) {
      final e = key == null ? null : _entries.remove(key);
      if (e != null) _entries[key!] = e;
    }
    moved = false;
  }
}
