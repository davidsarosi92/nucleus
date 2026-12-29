# nucleus_graphql

The [`graphql`](https://pub.dev/packages/graphql) package's cache in a
[nucleus](https://github.com/davidsarosi92/nucleus) database, for Dart and
Flutter: in the app's process or on a server.

```dart
import 'package:graphql/client.dart';
import 'package:nucleus_db/nucleus_db.dart';
import 'package:nucleus_graphql/nucleus_graphql.dart';

final db = await Database.open('app');
final boxes = BoxStore(await db.connect(), db.connect);
final store = await NucleusStore.open(
  boxes,
  maxBytes: 20 << 20,              // optional
  maxAge: const Duration(days: 7), // optional
  onError: (e, _) => log('cache: $e'),
);
final client = GraphQLClient(link: link, cache: GraphQLCache(store: store));
```

- Reads come from memory; writes go to the database behind, joined.
- `store.flush()` waits until everything written is durable: call it when
  the app goes to the background.
- With a limit, the entries longest unread leave first. The root entries
  (`Query`, `Mutation`, `Subscription`) stay: every other entry is reached
  from them. A root renamed by a `TypePolicy` needs a box of your own:
  `NucleusStore(await boxes.memoryBox(…, limits: BoxLimits(…, keep: …)))`.
- Without `onError`, a failed write is silent; it is tried again with the
  next one, and `flush()` throws it.

> **New in 0.5.4.** `frozen`, in the package's 0.1.2.

- An entry is encoded when it is written, not at each put, and one put as it
  was is not written: the cache never changes an entry it has put. If a
  `TypePolicy` of yours has a `merge` that changes `existing` in place (it
  should return a new value), open the store with `frozen: false`.

Any other interface that reads at once can be put over a `MemoryBox` the
same way: this package is one short file.

## Licence

MIT. The database engine `nucleus_db` brings is AGPL-3.0-only with a
permission to embed it: a closed app may carry it unmodified
([COPYRIGHT](https://github.com/davidsarosi92/nucleus/blob/main/COPYRIGHT)).
