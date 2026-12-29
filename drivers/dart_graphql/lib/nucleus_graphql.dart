// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

/// The `graphql` package's cache in a nucleus database.
///
/// ```dart
/// final db = await Database.open('app');
/// final boxes = BoxStore(await db.connect(), db.connect);
/// final store = await NucleusStore.open(boxes);
/// final client = GraphQLClient(link: link, cache: GraphQLCache(store: store));
/// ```
library;

import 'package:graphql/client.dart' show Store;
import 'package:meta/meta.dart';
import 'package:nucleus_db/nucleus_db.dart';

/// A [Store] over a [MemoryBox]: it reads from memory and writes behind.
/// Call [flush] when the app goes to the background, [close] when done.
@immutable
class NucleusStore extends Store {
  /// The box's name unless another is given.
  static const defaultName = 'graphql_cache';

  /// The normalized cache's root entries, which every other entry is
  /// reached from: kept whatever the limits.
  static bool isRoot(Object key) => const {'Query', 'Mutation', 'Subscription'}.contains(key);

  /// The box the entries are in.  What is written to it directly the
  /// cache's watchers are not told of.
  final MemoryBox<Map<String, dynamic>?> box;

  /// A store over [box], opened by [BoxStore.memoryBox].
  NucleusStore(this.box);

  /// Opens the box [name] of [boxes] as a store.  With [maxBytes],
  /// [maxEntries] or [maxAge] the entries longest unread leave first, the
  /// root ones ([isRoot]) never for room; an entry gone is asked of the
  /// server again.  [onError] is told what keeps a write from the
  /// database: the cache's writes are not waited for.  [copy]: entries are
  /// copied on their way in and out.  [frozen]: an entry is encoded when it
  /// is written, not at each put, and one put as it was is not written
  /// ([BoxStore.memoryBox]): the cache never changes an entry it has put.  A
  /// `TypePolicy` whose `merge` changes `existing` in place, where it should
  /// return a new value, needs `false`.
  static Future<NucleusStore> open(
    BoxStore boxes, {
    String name = defaultName,
    int? maxBytes,
    int? maxEntries,
    Duration? maxAge,
    bool copy = false,
    bool frozen = true,
    void Function(Object error, StackTrace stack)? onError,
  }) async {
    final limited = maxBytes != null || maxEntries != null || maxAge != null;
    return NucleusStore(
      await boxes.memoryBox(
        name,
        limits: limited ? BoxLimits(maxBytes: maxBytes, maxEntries: maxEntries, maxAge: maxAge, keep: isRoot) : null,
        copy: copy,
        frozen: frozen,
        onError: onError ?? (_, _) {},
      ),
    );
  }

  @override
  Map<String, dynamic>? get(String dataId) => box.get(dataId);

  @override
  void put(String dataId, Map<String, dynamic>? value) => box.put(dataId, value);

  @override
  void putAll(Map<String, Map<String, dynamic>?> data) => box.putAll(data);

  @override
  void delete(String dataId) => box.delete(dataId);

  @override
  void reset() => box.clear();

  @override
  Map<String, Map<String, dynamic>?> toMap() =>
      Map.unmodifiable({for (final e in box.toMap().entries) e.key as String: e.value});

  /// Completes once what was written is durable; throws what keeps it from
  /// that.
  Future<void> flush() => box.flush();

  /// [flush], then the box is closed.
  Future<void> close() => box.close();
}
