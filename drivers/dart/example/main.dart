// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// A database in this process: SQL, a transaction, a box.
//
//     dart run example/main.dart
//
// A server's is the same: `await connectTo('nucleus://user:pw@host/db')`
// in place of `Database.open` and `connect`.

import 'package:nucleus_db/nucleus_db.dart';

Future<void> main() async {
  final db = await Database.open(':memory:'); // a folder's path: one that lasts
  final c = await db.connect();

  await c.query('CREATE TABLE accounts (id INT PRIMARY KEY, name TEXT, balance NUMERIC)');
  await c.query(r'INSERT INTO accounts VALUES (1, $1, $2), (2, $3, $4)', [
    'Ada',
    Decimal.parse('100.00'),
    'Grace',
    Decimal.parse('20.50'),
  ]);

  // Both updates, or neither.
  await c.transaction((tx) async {
    await tx.query('UPDATE accounts SET balance = balance - 30 WHERE id = 1');
    await tx.query('UPDATE accounts SET balance = balance + 30 WHERE id = 2');
  });
  final r = await c.query('SELECT name, balance FROM accounts ORDER BY id');
  for (final row in r.records()) {
    print('${row['name']}: ${row['balance']}');
  }

  // Keys and values, over the same database.
  final settings = await BoxStore(c, db.connect).box<Object?>('settings');
  await settings.put('theme', 'dark');
  print(await settings.get('theme'));

  await db.close();
}
