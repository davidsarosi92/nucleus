// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The Dart driver's tests: the drivers' conformance cases (drivers/README.md)
// against a running server — `dart run test/nucleus_test.dart`, no
// dependencies.  NUCLEUS_HOST, NUCLEUS_PORT (127.0.0.1:20035 when unset);
// NUCLEUS_TLS_CA, _CERT, _KEY; NUCLEUS_SOCKET; NUCLEUS_WS; NUCLEUS_TOKEN;
// NUCLEUS_LDAP_USER, _PASSWORD; NUCLEUS_VECTORS (else encrypted-columns.txt
// beside the package, in its own repository, or in nucleus's drivers/).

import 'dart:convert';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:nucleus_db/nucleus_db.dart';

final env = Platform.environment;
final options = ConnectOptions(
  host: env['NUCLEUS_HOST'] ?? '127.0.0.1',
  port: int.parse(env['NUCLEUS_PORT'] ?? '$defaultPort'),
);
final _random = Random();

String table() => 'dart_${_random.nextInt(1 << 32).toRadixString(16)}';

// ------------------------------------------------------------ the harness

class Failure implements Exception {
  final String message;
  Failure(this.message);
  @override
  String toString() => message;
}

void check(bool ok, [String what = 'a check']) {
  if (!ok) throw Failure('$what failed');
}

String _show(Object? v) => v is Uint8List ? 'bytes${v.toList()}' : '$v';

bool same(Object? a, Object? b) {
  if (a is List && b is List) {
    if (a.length != b.length) return false;
    for (var i = 0; i < a.length; i++) {
      if (!same(a[i], b[i])) return false;
    }
    return true;
  }
  if (a is Set && b is Set) return a.length == b.length && a.containsAll(b);
  if (a is Map && b is Map) {
    return a.length == b.length && a.keys.every((k) => b.containsKey(k) && same(a[k], b[k]));
  }
  return a == b;
}

void eq(Object? got, Object? want, [String what = '']) {
  if (!same(got, want)) throw Failure('${what.isEmpty ? '' : '$what: '}got ${_show(got)}, want ${_show(want)}');
}

/// Expects [body] to fail with a NucleusError of SQLSTATE [code] (any
/// error when null).
Future<NucleusError?> fails(String? code, Future<Object?> Function() body) async {
  try {
    await body();
  } on NucleusError catch (e) {
    if (code != null && e.code != code) throw Failure('error ${e.code} ($e), want $code');
    return e;
  } catch (e) {
    if (code != null) throw Failure('$e, want $code');
    return null;
  }
  throw Failure('no error, ${code ?? 'one'} expected');
}

final _tests = <(String, Future<void> Function(), String?)>[];

void test(String name, Future<void> Function() body, {String? skip}) => _tests.add((name, body, skip));

/// A test on a fresh connection, closed after.
void dbTest(String name, Future<void> Function(Client db) body, {String? skip}) => test(name, () async {
      final db = await connect(options);
      try {
        await body(db);
      } finally {
        await db.close();
      }
    }, skip: skip);

Future<void> main() async {
  conformance();
  others();
  var failed = 0, skipped = 0;
  for (final (name, body, skip) in _tests) {
    if (skip != null) {
      skipped++;
      print('skip  $name: $skip');
      continue;
    }
    final watch = Stopwatch()..start();
    try {
      await body().timeout(const Duration(seconds: 120));
      print('ok    $name (${watch.elapsedMilliseconds} ms)');
    } catch (e, s) {
      failed++;
      print('FAIL  $name: $e');
      if (e is! Failure) print(s);
    }
  }
  print('${_tests.length - failed - skipped} passed, $failed failed, $skipped skipped');
  exit(failed == 0 ? 0 : 1);
}

// ------------------------------------------------------- the conformance

void conformance() {
  dbTest('types both ways', (db) async {
    final t = table();
    await db.query('''CREATE TABLE $t (id INT PRIMARY KEY, b BOOLEAN, f FLOAT, s TEXT, n NUMERIC(10, 2),
      d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, iv INTERVAL, tags TEXT[], big BIGINT)''');
    final when = DateTime.utc(2024, 3, 10, 12, 0, 0, 250);
    final row = <Object?>[
      1, true, 0.5, 'héllo', Decimal.parse('123.45'), DateTime.utc(2024, 2, 29), //
      when, when, const Interval(1, 2, 3000000), ['a', null, 'c'], 1 << 62,
    ];
    final r = await db.query(r'INSERT INTO ' '$t' r' VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)', row);
    eq(r.command, 'INSERT');
    eq(r.count, 1);
    final got = await db.query('SELECT * FROM $t');
    eq([for (final c in got.columns) c.type], [
      'integer', 'boolean', 'double precision', 'text', 'numeric', 'date', 'timestamp', 'timestamptz', //
      'interval', 'text[]', 'bigint',
    ]);
    eq(got.rows[0].values, row);
    eq(got.rows[0]['s'], 'héllo');
    eq('${got.rows[0][4]}', '123.45');
    eq(got.records()[0]['big'], 1 << 62);
    // Exact decimals, NULL, and text parameters parsed where needed.
    final sums = await db.query(r'SELECT 1.50 + 1, NULL, $1 + 1', ['41']);
    eq('${sums.rows[0][0]}', '2.50');
    eq(sums.rows[0][1], null);
    eq(sums.rows[0][2], 42);
  });

  dbTest('core types', (db) async {
    final t = table();
    final mood = '${t}_mood';
    await db.query("CREATE TYPE $mood AS ENUM ('sad', 'happy')");
    await db.query('''CREATE TABLE $t (s SMALLINT, i INTEGER, r REAL, b BYTEA, tm TIME, ch CHAR(3),
      ip INET, net CIDR, m $mood)''');
    final row = <Object?>[
      -2, 70000, 0.1, Uint8List.fromList([0, 255]), const Time(45296500000), 'ab ', //
      Inet.parse('10.1.2.3/8'), Cidr.parse('2001:db8::/32'), 'happy',
    ];
    // smallint, integer and real as such: their columns take a bigint and a
    // double too.
    await db.query(r'INSERT INTO ' '$t' r' VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)', row);
    final got = await db.query('SELECT * FROM $t');
    eq([for (final c in got.columns) c.type],
        ['smallint', 'integer', 'real', 'bytea', 'time', 'character', 'inet', 'cidr', mood]);
    eq(got.rows[0].values, row);
    eq('${got.rows[0][4]}', '12:34:56.5');
    eq('${got.rows[0][6]}', '10.1.2.3/8');
    eq('${got.rows[0][7]}', '2001:db8::/32');
    final n = await db.query('SELECT count(*) FROM $t WHERE b = \$1 AND ip <<= \$2',
        [Uint8List.fromList([0, 255]), Cidr.parse('10.0.0.0/8')]);
    eq(n.rows[0][0], 1);
  });

  dbTest('uuid', (db) async {
    final t = table();
    final u = Uuid.parse('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11');
    await db.query('CREATE TABLE $t (id UUID PRIMARY KEY, n INT)');
    await db.query('INSERT INTO $t VALUES (\$1, 1)', [u]);
    final r = await db.query('SELECT id, gen_random_uuid() FROM $t');
    eq(r.columns[0].type, 'uuid');
    eq(r.rows[0][0], u);
    eq('${r.rows[0][0]}', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11');
    check(r.rows[0][1] is Uuid, 'a uuid');
    eq((await db.query('SELECT n FROM $t WHERE id = \$1', [u])).rows[0][0], 1);
  });

  dbTest('vectors', (db) async {
    final t = table();
    await db.query('CREATE TABLE $t (id INT PRIMARY KEY, v vector(3), s sparsevec(100000))');
    Float32List v(List<double> x) => Float32List.fromList(x);
    final rows = <List<Object?>>[
      [1, v([1, 2, 3]), SparseVector(100000, [0, 99999], [1, 2])],
      [2, v([4, 6, 3]), SparseVector(100000, [5], [-3.5])],
      [3, v([1, 2, 3.5]), null],
      [4, null, null],
    ];
    eq(await db.executeMany('INSERT INTO $t VALUES (\$1, \$2, \$3)', rows), 4);
    final r = await db.query(r'SELECT id, v FROM ' '$t' r' WHERE v IS NOT NULL ORDER BY v <-> $1 LIMIT 2', [
      v([1, 2, 3.4])
    ]);
    eq(r.columns[1].type, 'vector');
    eq([for (final row in r.rows) row[0]], [3, 1]);
    eq((r.rows[1][1] as Float32List).toList(), [1.0, 2.0, 3.0]);
    final s = await db.query('SELECT s FROM $t WHERE id = 1');
    eq(s.columns[0].type, 'sparsevec');
    eq(s.rows[0][0], SparseVector(100000, [0, 99999], [1, 2]));
    eq('${s.rows[0][0]}', '{1:1,100000:2}/100000');
    await fails('22000', () => db.query('INSERT INTO $t VALUES (7, \$1)', [v([1, 2])]));
  });

  dbTest('json', (db) async {
    final t = table();
    await db.query('CREATE TABLE $t (id INT PRIMARY KEY, doc JSON)');
    await db.query('INSERT INTO $t VALUES (1, \$1)', [const Json.text('{"b": [1, 2.50], "a": null}')]);
    await db.query('INSERT INTO $t VALUES (2, \$1)', [
      {'k': 'v', 'n': [1, 2]}
    ]);
    final r = await db.query('SELECT doc FROM $t ORDER BY id');
    eq(r.columns[0].type, 'json');
    eq(r.rows[0][0], {'a': null, 'b': [1, 2.5]});
    eq(r.rows[1][0], {'k': 'v', 'n': [1, 2]});
    await fails('22P02', () => db.query("SELECT '{bad'::json"));
  });

  dbTest('errors', (db) async {
    await fails('42P01', () => db.query('SELECT * FROM nosuch'));
    await fails('22012', () => db.query('SELECT 1 / 0'));
    final t = table();
    await db.query('CREATE TABLE $t (id INT PRIMARY KEY)');
    await db.query('INSERT INTO $t VALUES (1)');
    await fails('23505', () => db.query('INSERT INTO $t VALUES (1)'));
    final e = await fails('42703', () => db.query('SELECT ib FROM $t'));
    eq(e!.hint, 'Perhaps you meant column "id".');
    // The connection goes on after errors.
    eq((await db.query('SELECT 2')).rows[0][0], 2);
  });

  dbTest('transactions', (db) async {
    final t = table();
    await db.query('CREATE TABLE $t (id INT PRIMARY KEY)');
    await db.transaction((db) async {
      await db.query('INSERT INTO $t VALUES (1)');
      eq(db.status, TransactionStatus.inTransaction);
    });
    await fails(null, () => db.transaction((db) async {
          await db.query('INSERT INTO $t VALUES (2)');
          throw StateError('roll back');
        }));
    eq(db.status, TransactionStatus.idle);
    eq([for (final r in (await db.query('SELECT id FROM $t')).rows) r[0]], [1]);
  });

  dbTest('documents', (db) async {
    final t = table();
    await db.query('CREATE COLLECTION $t');
    await db.query('CREATE TABLE ${t}_audit (n INT)');
    final p = db.collection(t);
    eq(await p.insertOne({'_id': 1, 'name': 'ann', 'age': 34}), 1);
    eq(await p.insertMany([
      {'_id': 2, 'name': 'bob', 'age': 25},
      '{"_id": 3, "name": "cy", "age": 40}',
    ]), [2, 3]);
    eq(
        await p.find({
          'age': {r'$gte': 25}
        }, {
          'name': 1,
          '_id': 0
        }, {
          'age': -1
        }, 1, 1),
        [
          {'name': 'ann'}
        ]);
    eq(await p.countDocuments({
      'age': {r'$gt': 30}
    }), 2);
    eq(
        await p.updateMany({}, {
          r'$max': {'age': 30}
        }),
        const UpdateResult(3, 1, null));
    final u = await p.updateOne({'name': 'dan'}, {
      r'$set': {'age': 5}
    }, upsert: true);
    eq(u.matched + u.modified, 0);
    check(u.upsertedId != null, 'an upserted id');
    eq(await p.replaceOne({'_id': 3}, {'name': 'cyrus'}), const UpdateResult(1, 1, null));
    eq(await p.findOne({'_id': 3}), {'_id': 3, 'name': 'cyrus'});
    // An update needs operators; a replacement has none.
    await fails('22023', () => p.updateOne({}, {'name': 'x'}));
    await fails('22023', () => p.replaceOne({}, {
          r'$set': {'a': 1}
        }));
    eq(await p.deleteOne({
      'age': {r'$gte': 30}
    }), 1);
    eq(await p.deleteMany({}), 3);
    // In a transaction with a table: rolled back, then committed.
    for (final commit in [false, true]) {
      await db.query('BEGIN');
      await db.query('INSERT INTO ${t}_audit VALUES (1)');
      await p.insertOne({'_id': 9});
      await db.query(commit ? 'COMMIT' : 'ROLLBACK');
      eq(await p.countDocuments(), commit ? 1 : 0);
      eq((await db.query('SELECT count(*) FROM ${t}_audit')).rows[0][0], commit ? 1 : 0);
    }
    await fails('42P01', () => db.collection('dart_nosuch').countDocuments());
  });

  dbTest('streams', (db) async {
    final t = table();
    await db.query('CREATE STREAM $t (name TEXT NOT NULL, n INT)');
    await db.query('CREATE TABLE ${t}_done (seq BIGINT PRIMARY KEY, name TEXT)');
    final s = db.streamOf(t);
    eq(await s.wait(0, 20), 0);
    for (var i = 0; i < 5; i++) {
      await s.append({'name': 'job$i', 'n': i});
    }
    eq(await s.wait(0, 20), 5);
    final done = <Object?>[];
    Future<void> work(List<Row> entries) async {
      for (final e in entries) {
        await db.query('INSERT INTO ${t}_done VALUES (\$1, \$2)', [e[0], e['name']]);
        done.add(e[0]);
      }
    }

    eq(await s.process('workers', work, limit: 3), 3);
    eq(await s.process('workers', work, limit: 3), 2);
    eq(await s.process('workers', work, limit: 3, timeoutMs: 20), 0);
    eq(done, [1, 2, 3, 4, 5]);
    eq(await s.position('workers'), 5);
    // The work failing: all rolled back, the error rethrown.
    await s.append({'name': 'bad'});
    await fails(null, () => s.process('workers', (_) async {
          await db.query("INSERT INTO ${t}_done VALUES (99, 'x')");
          throw StateError('failed');
        }));
    eq(db.status, TransactionStatus.idle);
    eq(await s.position('workers'), 5);
    eq((await db.query('SELECT count(*) FROM ${t}_done')).rows[0][0], 5);
    await fails('42P01', () => db.waitStream('dart_nosuch', 0, 10));
  });

  dbTest('queues', (db) async {
    final t = table();
    await db.query("CREATE QUEUE $t (kind TEXT NOT NULL) WITH (max_attempts = 2, backoff = '1 millisecond')");
    await db.query('CREATE TABLE ${t}_worked (id BIGINT PRIMARY KEY, kind TEXT)');
    final q = db.queueOf(t);
    final first = await q.add({'kind': 'one'});
    final urgent = await q.add({'kind': 'urgent', 'priority': -1});
    final taken = await q.take(leaseMs: 60000);
    eq(taken.length, 1);
    eq(taken[0][0], urgent);
    eq(taken[0]['attempt'], 1);
    eq(taken[0]['kind'], 'urgent');
    await q.finish(taken[0]);
    final next = await q.take(limit: 5);
    eq([for (final r in next) r[0]], [first]);
    eq(await q.fail(next[0], error: 'try later', retryAfterMs: 0), 'retry');
    final again = await q.take();
    eq(again[0]['attempt'], 2);
    await fails('55000', () => q.finish(next[0]));
    eq(await q.fail(again[0]), 'dead');
    for (var i = 0; i < 6; i++) {
      await q.add({'kind': i == 2 ? 'bad' : 't$i'});
    }
    var finished = 0;
    for (var i = 0; i < 2000; i++) {
      if ((await db.query('SELECT count(*) FROM $t')).rows[0][0] == 0) break;
      finished += await q.process((task) async {
        await db.query('INSERT INTO ${t}_worked VALUES (\$1, \$2)', [task[0], task['kind']]);
        if (task['kind'] == 'bad') throw NucleusError('bad work');
      }, limit: 4);
    }
    eq(finished, 5);
    eq((await db.query('SELECT count(*) FROM ${t}_worked')).rows[0][0], 5);
    final dead = (await db.query('SELECT kind, error FROM ${t}_dead ORDER BY seq')).rows;
    eq([for (final r in dead) r[0]], ['one', 'bad']);
    eq([for (final r in dead) r[1]], ['failed on attempt 2', 'bad work']);
    await fails('42P01', () => db.queueOf('dart_nosuch').take());
  });

  dbTest('live queries', (db) async {
    final t = table();
    await db.query('CREATE TABLE $t (id INT PRIMARY KEY, title TEXT, done BOOLEAN)');
    await db.query("INSERT INTO $t VALUES (1, 'a', false), (2, 'b', true)");
    final s = await db.subscribe('SELECT id, title FROM $t WHERE done = \$1 ORDER BY id', [false]);
    eq([for (final c in s.columns) c.name], ['id', 'title']);
    eq([for (final r in s.rows) r[1]], ['a']);
    final first = s.at;
    eq((await s.changes()).length, 0);
    await db.query("INSERT INTO $t VALUES (3, 'c', false)");
    await db.query("UPDATE $t SET title = 'A' WHERE id = 1");
    final got = await s.changes(timeoutMs: 1000);
    eq(got.length, 3);
    check(got.any((c) => c.diff == -1 && c.row[1] == 'a'), 'the old row taken out');
    eq({for (final r in s.rows) r[1]}, {'A', 'c'});
    check(s.at > first, 'a later commit');
    eq(s.records()[0].keys.toList(), ['id', 'title']);
    final name = s.name;
    await s.close();
    await fails('42704', () => db.query('CHANGES $name'));
  });

  dbTest('cursors', (db) async {
    // Ten billion rows: only what is read is produced.
    final big = await db.cursor('SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b', const [], 500);
    eq([for (final c in big.columns) c.name], ['a', 'b']);
    var n = 0;
    for (Row? row; (row = await big.next()) != null;) {
      if (++n == 1200) {
        eq(row![1], 1200);
        break;
      }
    }
    await big.close();
    eq((await db.query('SELECT 1')).rows[0][0], 1);
    final all = await (await db.cursor('SELECT * FROM generate_series(1, 2500)', const [], 1000)).all();
    eq(all.length, 2500);
    eq(all.last[0], 2500);
    // A cursor left open: the next call skips its rows.
    await db.cursor('SELECT * FROM generate_series(1, 5000)', const [], 100);
    eq((await db.query('SELECT 3')).rows[0][0], 3);
    // An error after rows: the statement's.
    final failing = await db.cursor('SELECT 10 / (3 - x) FROM generate_series(1, 5) x', const [], 1);
    await fails('22012', () => failing.all());
    var streamed = 0;
    await for (final _ in (await db.cursor('SELECT * FROM generate_series(1, 300)', const [], 64)).stream()) {
      streamed++;
    }
    eq(streamed, 300);
  });

  dbTest('copy and pipelines', (db) async {
    final t = table();
    await db.query('CREATE TABLE $t (id INT PRIMARY KEY, name TEXT)');
    eq(await db.copy('COPY $t FROM STDIN WITH (FORMAT csv)', '1,one\n2,"t,wo"\n'), 2);
    await fails('22P02', () => db.copy('COPY $t FROM STDIN WITH (FORMAT csv)', '3,three\nx,four\n'));
    eq([for (final r in (await db.query('SELECT name FROM $t ORDER BY id')).rows) r[0]], ['one', 't,wo']);
    // A stream of chunks, a row split between them.
    eq(
        await db.copy('COPY $t FROM STDIN', Stream.fromIterable(['10\tten\n1', '1\televen\n'].map((s) => s.codeUnits))),
        2);
    await db.query('DELETE FROM $t WHERE id >= 10');
    final results = await db.pipeline([
      Statement('INSERT INTO $t VALUES (\$1, \$2)', [3, 'three']),
      const Statement('SELECT 1 / 0'),
      Statement('SELECT count(*) FROM $t'),
    ]);
    eq((results[0] as Result).count, 1);
    eq((results[1] as NucleusError).code, '22012');
    eq((results[2] as Result).rows[0][0], 3);
    // All or none: a duplicate key stores none of them.
    await fails('23505', () => db.executeMany('INSERT INTO $t VALUES (\$1, \$2)', [
          [4, 'four'],
          [1, 'again']
        ]));
    eq((await db.query('SELECT count(*) FROM $t')).rows[0][0], 3);
    // Many statements: past the pipeline's window.
    final many = await db.pipeline([for (var i = 0; i < 3000; i++) Statement('SELECT \$1::text', ['x' * 40 + '$i'])]);
    eq(((many.last as Result).rows[0][0] as String).substring(40), '2999');
    // A COPY through query: refused, the connection fine.
    await fails('57014', () => db.query('COPY $t FROM STDIN'));
    eq((await db.query('SELECT 4')).rows[0][0], 4);
  });

  dbTest('encrypted columns', (db) async {
    final master = List.filled(32, 0x5a);
    final email = ColumnKey(master, 'users.email');
    final balance = ColumnKey(master, 'users.balance');
    await fails('22023', () async => ColumnKey(master, 'users.phone').decrypt(email.encrypt('x')));
    final t = table();
    await db.query('CREATE TABLE $t (id BIGINT PRIMARY KEY, email BYTEA, email_index BYTEA, balance BYTEA)');
    for (final (i, who, money) in [(1, 'ann@example.com', 100), (2, 'bob@example.com', -5), (3, 'ann@example.com', 7)]) {
      await db.query('INSERT INTO $t VALUES (\$1, \$2, \$3, \$4)',
          [i, email.encrypt(who), email.blindIndex(who), balance.encrypt(money)]);
    }
    final rows = (await db.query('SELECT id, email, balance FROM $t WHERE email_index = \$1 ORDER BY id',
            [email.blindIndex('ann@example.com')]))
        .rows;
    eq([
      for (final r in rows) [r[0], email.decrypt(r[1] as Uint8List), balance.decrypt(r[2] as Uint8List)]
    ], [
      [1, 'ann@example.com', 100],
      [3, 'ann@example.com', 7]
    ]);
  });
}

// ------------------------------------------------------------- the others

Uint8List _hex(String s) => Uint8List.fromList([for (var i = 0; i < s.length; i += 2) int.parse(s.substring(i, i + 2), radix: 16)]);
String _toHex(List<int> b) => b.map((x) => x.toRadixString(16).padLeft(2, '0')).join();

void others() {
  final loginSkip = env['NUCLEUS_NO_LOGIN'] != null ? 'no login here' : null;
  final tlsCa = env['NUCLEUS_TLS_CA'];

  test("the encrypted columns' vectors", () async {
    final script = File.fromUri(Platform.script).parent;
    final path = env['NUCLEUS_VECTORS'] ??
        [
          '${script.parent.path}/encrypted-columns.txt',
          '${script.parent.parent.path}/encrypted-columns.txt',
        ].firstWhere((p) => File(p).existsSync());
    final lines = File(path)
        .readAsLinesSync()
        .where((l) => l.isNotEmpty && !l.startsWith('#'))
        .map((l) => l.split(' '))
        .toList();
    final master = _hex(lines[0][1]);
    for (final [name, kind, raw, nonce, sealed, index] in lines.skip(1)) {
      final value = raw == '-' ? '' : raw;
      final Object v = switch (kind) {
        'bytes' => _hex(value),
        'text' => utf8.decode(_hex(value)),
        _ => int.parse(value),
      };
      final k = ColumnKey(master, name);
      eq(_toHex(k.encrypt(v, nonce: _hex(nonce))), sealed, name);
      eq(_toHex(k.blindIndex(v)), index, name);
      eq(k.decrypt(_hex(sealed)), v, name);
    }
  });

  test('values', () async {
    eq('${Decimal.parse('-0.050')}', '-0.050');
    eq('${Decimal.parse('1e3')}', '1000');
    eq('${Decimal.parse('12.5e-3')}', '0.0125');
    eq('${Time.parse('00:00:01.000250')}', '00:00:01.00025');
    eq('${Inet.parse('::ffff:1.2.3.4')}', '::ffff:1.2.3.4');
    eq('${Inet.parse('2001:db8:0:0:1:0:0:1')}', '2001:db8::1:0:0:1');
    eq('${Cidr.parse('10.0.0.0/8')}', '10.0.0.0/8');
    eq(SparseVector.of({3: 2.0, 0: 1.0, 5: 0}, 10).toString(), '{1:1,4:2}/10');
  });

  dbTest("a subject's key", (admin) async {
    final name = table();
    final who = 'dart-${_random.nextInt(1 << 30)}';
    final secret = List<int>.generate(32, (i) => i);
    final other = await connect(options);
    try {
      try {
        await admin.query('CREATE TABLE $name (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)');
        await admin.query('ALTER TABLE $name SET SUBJECT (owner)');
        await admin.query("INSERT INTO $name VALUES (1, \$1, 'held')", [who]);
        await admin.holdSubjectKey(who, secret);
      } on NucleusError catch (e) {
        if (e.code == '55000') return print('      (no store of subject keys here)');
        rethrow;
      }
      await fails('28000', () => other.query('SELECT body FROM $name'));
      await fails('28000', () => other.presentSubjectKey(who, List.filled(32, 1)));
      await other.presentSubjectKey(who, secret);
      eq((await other.query('SELECT body FROM $name')).rows[0].values, ['held']);
    } finally {
      await other.close();
    }
  });

  dbTest('memory', (db) async {
    final t = table();
    await db.query('CREATE MODEL ${t}_h USING hashing WITH (dimensions = 64)');
    await db.query('CREATE MEMORY STORE $t USING ${t}_h WITH (merge = 0.99)');
    await db.query('SET embedding.pending = wait');
    final a = await db.remember(t, 'u1', 'likes green tea', kind: 'preference', confidence: 0.6);
    eq(a.action, 'inserted');
    eq((await db.remember(t, 'u1', 'likes green tea')).action, 'merged');
    await db.remember(t, 'u1', 'lives in Budapest', source: 'chat');
    await db.remember(t, 'u1', 'a one-off code', expires: DateTime.now().subtract(const Duration(minutes: 1)));
    await db.remember(t, 'u1', 'meeting on Friday', expires: '1 day');
    final old = (await db.recall(t, 'u1', 'Budapest', k: 1))[0]['id'];
    eq((await db.remember(t, 'u1', 'lives in Szeged', replaces: '$old')).action, 'replaced');
    final found = await db.recall(t, 'u1', 'where does the user live');
    eq(([for (final m in found) m['content']]..sort()), ['likes green tea', 'lives in Szeged', 'meeting on Friday']);
    eq(await db.forget(t, a.id), true);
    eq(await db.forget(t, a.id), false);
    await db.remember(t, '$t-s', 'a secret of hers');
    await db.remember(t, '$t-s', 'another one');
    final e = await db.forgetSubject('$t-s');
    eq([e.rows, e.scrubbed, e.found], [2, true, 0]);
    await db.query('DROP TABLE $t');
    await db.query('DROP MODEL ${t}_h');
  });

  dbTest('a script as text', (db) async {
    final t = table();
    // Every statement's result, values as the server writes them; the first
    // error ends the script and comes back beside the results before it.
    final (results, error) = await db.queryText('CREATE TABLE $t (k INT PRIMARY KEY, n NUMERIC(6, 2), d DATE); '
        "INSERT INTO $t VALUES (1, 2.5, '2026-01-02'), (2, NULL, NULL); SELECT * FROM $t ORDER BY k");
    eq(error, null);
    eq([for (final r in results) r.command], ['CREATE TABLE', 'INSERT', 'SELECT']);
    eq(results[1].count, 2);
    eq([for (final r in results[2].rows) r.values], [
      ['1', '2.50', '2026-01-02'],
      ['2', null, null]
    ]);
    final (done, failed) = await db.queryText('SELECT 1; SELECT nosuch FROM $t; SELECT 2');
    eq(done.length, 1);
    eq(failed?.code, '42703');
    eq((await db.query('SELECT 3')).rows[0][0], 3);
    // The session: a primary, its commits' tokens.
    eq(db.role, rolePrimary);
    check(db.lastCommit > BigInt.zero, 'a commit token');
    check(db.sessionId > 0 && db.serverVersion.isNotEmpty, 'the Welcome read');
  });

  test('authentication', () async {
    await fails('28P01', () => connect(options.copyWith(password: 'wrong')));
  }, skip: loginSkip);

  test('directory', () async {
    final user = env['NUCLEUS_LDAP_USER']!;
    final password = env['NUCLEUS_LDAP_PASSWORD']!;
    final db = await connect(options.copyWith(user: user, password: password, tlsCa: tlsCa));
    eq((await db.query('SELECT current_user')).rows[0][0], user);
    await db.close();
    await fails(null, () => connect(options.copyWith(user: user, password: 'wrong', tlsCa: tlsCa)));
    // The password itself never without TLS.
    await fails(null, () => connect(options.copyWith(user: user, password: password)));
  }, skip: loginSkip ?? (env['NUCLEUS_LDAP_USER'] == null ? 'the server has no directory' : null));

  test('token', () async {
    final db = await connect(options.copyWith(user: '', token: env['NUCLEUS_TOKEN']));
    eq((await db.query("SELECT current_user, current_setting('nucleus.claims.tenant')")).rows[0].values,
        ['drivers_oidc', 'acme']);
    await db.close();
    await fails('28000', () => connect(options.copyWith(token: 'not.a.token')));
  }, skip: loginSkip ?? (env['NUCLEUS_TOKEN'] == null ? 'the server has no issuer' : null));

  test('tls', () async {
    final db = await connect(options.copyWith(tlsCa: tlsCa));
    eq((await db.query("SELECT 'over tls'")).rows[0][0], 'over tls');
    await db.close();
    final unverified = await connect(options.copyWith(tls: true, tlsVerify: false));
    eq((await unverified.query("SELECT 'ok'")).rows[0][0], 'ok');
    await unverified.close();
    // The test CA is not among the system's.
    await fails(null, () => connect(options.copyWith(tls: true)));
    // A client certificate naming the user stands in for its password.
    if (env['NUCLEUS_TLS_CERT'] != null) {
      final byCert = await connect(options.copyWith(
          tlsCa: tlsCa, tlsCert: env['NUCLEUS_TLS_CERT'], tlsKey: env['NUCLEUS_TLS_KEY'], password: 'wrong'));
      eq((await byCert.query('SELECT current_user')).rows[0][0], 'nucleus');
      await byCert.close();
    }
  }, skip: loginSkip ?? (tlsCa == null ? 'the server has no TLS' : null));

  test('a Unix socket', () async {
    final path = env['NUCLEUS_SOCKET']!;
    final db = await connect(options.copyWith(host: path));
    eq((await db.query("SELECT 'by the socket'")).rows[0][0], 'by the socket');
    await db.close();
    final e = await fails(null, () => connect(options.copyWith(host: path, tls: true)));
    check(e!.message.contains('TLS is not offered'), 'TLS refused on a socket');
  }, skip: loginSkip ?? (env['NUCLEUS_SOCKET'] == null || Platform.isWindows ? 'the server has no socket' : null));

  test('a WebSocket', () async {
    final db = await connect(options.copyWith(webSocket: env['NUCLEUS_WS']));
    eq((await db.query(r'SELECT $1::text', ['over a websocket'])).rows[0][0], 'over a websocket');
    eq((await (await db.cursor('SELECT * FROM generate_series(1, 3000)', const [], 100)).all()).length, 3000);
    await db.close();
  }, skip: env['NUCLEUS_WS'] == null ? 'the server has no web front end' : null);
}

