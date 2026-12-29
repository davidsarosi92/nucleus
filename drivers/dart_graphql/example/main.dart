// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// A GraphQL client whose cache is in a database in this process:
//
//     dart run example/main.dart
//
// The link answers here; an app's is `HttpLink('https://…/graphql')`.

import 'package:graphql/client.dart';
import 'package:nucleus_db/nucleus_db.dart';
import 'package:nucleus_graphql/nucleus_graphql.dart';

Future<void> main() async {
  final db = await Database.open(':memory:'); // a folder's path: one that lasts
  final store = await NucleusStore.open(
    BoxStore(await db.connect(), db.connect),
    maxBytes: 20 << 20,
    onError: (e, _) => print('cache: $e'),
  );

  var asked = 0;
  final client = GraphQLClient(
    cache: GraphQLCache(store: store),
    link: Link.function((request, [forward]) {
      asked++;
      const data = {
        '__typename': 'Query',
        'shop': {'__typename': 'Shop', 'id': '1', 'name': 'The corner shop'},
      };
      return Stream.value(const Response(data: data, response: {}));
    }),
  );
  final shop = QueryOptions(
    document: gql('query { shop { __typename id name } }'),
    fetchPolicy: FetchPolicy.cacheFirst,
  );
  for (var i = 0; i < 2; i++) {
    final r = await client.query(shop);
    print('${r.data?['shop']['name']} (asked $asked time)'); // once: then the cache's
  }

  await store.flush(); // durable: when the app goes to the background
  await store.close();
  await db.close();
}
