// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The store under the graphql package's own cache and client:
// `dart run test/store_test.dart`, on the database NUCLEUS_URL names
// (a database in this process: `file:dir`).

import 'dart:async';
import 'dart:io';

import 'package:graphql/client.dart';
import 'package:nucleus_db/nucleus_db.dart';
import 'package:nucleus_graphql/nucleus_graphql.dart';

void check(bool ok, String what) {
  if (!ok) throw StateError('failed: $what');
}

final query = gql(r'query Shop { shop { __typename id name items { __typename id price } } }');

Map<String, dynamic> shop(int items) => {
      '__typename': 'Query',
      'shop': {
        '__typename': 'Shop',
        'id': '1',
        'name': 'corner',
        'items': [
          for (var i = 0; i < items; i++) {'__typename': 'Item', 'id': '$i', 'price': i * 10}
        ],
      },
    };

Future<void> main() async {
  final url = Platform.environment['NUCLEUS_URL'] ?? 'file:${Directory.systemTemp.createTempSync('nucleus_graphql').path}/db';
  BoxStore? boxes = BoxStore(await connectTo(url), () => connectTo(url));
  await boxes.deleteBox(NucleusStore.defaultName);
  var store = await NucleusStore.open(boxes);

  // Under the client: asked of the network once, then the cache's.
  var asked = 0;
  GraphQLClient client(NucleusStore s) => GraphQLClient(
        cache: GraphQLCache(store: s),
        link: Link.function((request, [forward]) {
          asked++;
          return Stream.value(Response(data: shop(5), response: const {}));
        }),
      );
  final options = QueryOptions(document: query, fetchPolicy: FetchPolicy.cacheFirst);
  final first = await client(store).query(options);
  check(!first.hasException && asked == 1, 'from the network: ${first.exception}');
  check(store.get('Shop:1')?['name'] == 'corner' && store.toMap().containsKey('Query'), 'normalized');
  await store.flush();

  // Another start of the app: read from the database.
  await boxes.close();
  boxes = BoxStore(await connectTo(url), () => connectTo(url));
  store = await NucleusStore.open(boxes);
  final again = await client(store).query(options);
  check(asked == 1 && again.data!['shop']['items'][4]['price'] == 40, 'from the cache: ${again.exception}');

  store.put('nothing', null);
  check(store.get('nothing') == null && store.toMap().containsKey('nothing'), 'a null entry');
  store.delete('Shop:1');
  check(store.get('Shop:1') == null, 'deleted');
  store.reset();
  check(store.toMap().isEmpty, 'emptied');
  await store.close();

  // Limited: the root stays, the rest leaves.
  store = await NucleusStore.open(boxes, maxEntries: 4);
  await client(store).query(options);
  check(store.toMap().length <= 4 && store.toMap().containsKey('Query'), 'limited: ${store.toMap().keys}');
  await store.flush();
  await boxes.deleteBox(NucleusStore.defaultName);
  await boxes.close();
  print('nucleus_graphql: ok');
  exit(0);
}
