// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The drivers' conformance cases (drivers/README.md) in Dart, and the
// tests every platform runs — the Dart VM's (nucleus_test.dart), an app's
// (examples/flutter), a page's (test/web/) — on the connections [open]
// opens.  No dart:io: it compiles for the web too.

import 'dart:async';
import 'dart:math';
import 'dart:typed_data';

import 'package:nucleus_db/nucleus_db.dart';

/// Opens a connection to the database under test.
late Future<Client> Function() open;

/// Whether that database is in this process (no login, no server).
bool embedded = false;

/// Whether the database runs each statement to its end (a page's): a
/// cursor's whole result is made, a wait holds every session up.
bool stepped = false;

/// A server from before protocol 17, which cancels nothing.
bool noCancel = false;

/// Where results go (print, or a page's log).
void Function(String) log = print;

final _random = Random();

String table() =>
    'dart_${_random.nextInt(0x3fffffff).toRadixString(16)}${_random.nextInt(0x3fffffff).toRadixString(16)}';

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
  final db = await open();
  try {
    await body(db);
  } finally {
    await db.close();
  }
}, skip: skip);

/// Runs the tests [register] registers; how many failed.
Future<int> runTests(void Function() register) async {
  _tests.clear();
  register();
  var failed = 0, skipped = 0;
  for (final (name, body, skip) in _tests) {
    if (skip != null) {
      skipped++;
      log('skip  $name: $skip');
      continue;
    }
    final watch = Stopwatch()..start();
    try {
      await body().timeout(const Duration(seconds: 120));
      log('ok    $name (${watch.elapsedMilliseconds} ms)');
    } catch (e, s) {
      failed++;
      log('FAIL  $name: $e');
      if (e is! Failure) log('$s');
    }
  }
  log('${_tests.length - failed - skipped} passed, $failed failed, $skipped skipped');
  return failed;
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
    final r = await db.query(
      r'INSERT INTO '
      '$t'
      r' VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)',
      row,
    );
    eq(r.command, 'INSERT');
    eq(r.count, 1);
    final got = await db.query('SELECT * FROM $t');
    eq(
      [for (final c in got.columns) c.type],
      [
        'integer', 'boolean', 'double precision', 'text', 'numeric', 'date', 'timestamp', 'timestamptz', //
        'interval', 'text[]', 'bigint',
      ],
    );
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
    await db.query(
      r'INSERT INTO '
      '$t'
      r' VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)',
      row,
    );
    final got = await db.query('SELECT * FROM $t');
    eq(
      [for (final c in got.columns) c.type],
      ['smallint', 'integer', 'real', 'bytea', 'time', 'character', 'inet', 'cidr', mood],
    );
    eq(got.rows[0].values, row);
    eq('${got.rows[0][4]}', '12:34:56.5');
    eq('${got.rows[0][6]}', '10.1.2.3/8');
    eq('${got.rows[0][7]}', '2001:db8::/32');
    final n = await db.query('SELECT count(*) FROM $t WHERE b = \$1 AND ip <<= \$2', [
      Uint8List.fromList([0, 255]),
      Cidr.parse('10.0.0.0/8'),
    ]);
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
      [
        1,
        v([1, 2, 3]),
        SparseVector(100000, [0, 99999], [1, 2]),
      ],
      [
        2,
        v([4, 6, 3]),
        SparseVector(100000, [5], [-3.5]),
      ],
      [
        3,
        v([1, 2, 3.5]),
        null,
      ],
      [4, null, null],
    ];
    eq(await db.executeMany('INSERT INTO $t VALUES (\$1, \$2, \$3)', rows), 4);
    final r = await db.query(
      r'SELECT id, v FROM '
      '$t'
      r' WHERE v IS NOT NULL ORDER BY v <-> $1 LIMIT 2',
      [
        v([1, 2, 3.4]),
      ],
    );
    eq(r.columns[1].type, 'vector');
    eq([for (final row in r.rows) row[0]], [3, 1]);
    eq((r.rows[1][1] as Float32List).toList(), [1.0, 2.0, 3.0]);
    final s = await db.query('SELECT s FROM $t WHERE id = 1');
    eq(s.columns[0].type, 'sparsevec');
    eq(s.rows[0][0], SparseVector(100000, [0, 99999], [1, 2]));
    eq('${s.rows[0][0]}', '{1:1,100000:2}/100000');
    await fails(
      '22000',
      () => db.query('INSERT INTO $t VALUES (7, \$1)', [
        v([1, 2]),
      ]),
    );
  });

  dbTest('json', (db) async {
    final t = table();
    await db.query('CREATE TABLE $t (id INT PRIMARY KEY, doc JSON)');
    await db.query('INSERT INTO $t VALUES (1, \$1)', [const Json.text('{"b": [1, 2.50], "a": null}')]);
    await db.query('INSERT INTO $t VALUES (2, \$1)', [
      {
        'k': 'v',
        'n': [1, 2],
      },
    ]);
    final r = await db.query('SELECT doc FROM $t ORDER BY id');
    eq(r.columns[0].type, 'json');
    eq(r.rows[0][0], {
      'a': null,
      'b': [1, 2.5],
    });
    eq(r.rows[1][0], {
      'k': 'v',
      'n': [1, 2],
    });
    await fails('22P02', () => db.query("SELECT '{bad'::json"));
  });

  dbTest('arrays of json and uuid', (db) async {
    try {
      await db.query("SELECT ARRAY['1'::json]");
    } on NucleusError catch (e) {
      eq(e.code, '0A000'); // (They came with 0.5.0.)
      return;
    }
    final t = table();
    const u = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11';
    await db.query('CREATE TABLE $t (docs JSON[], ids UUID[])');
    await db.query('INSERT INTO $t VALUES (\$1, \$2)', [
      [
        {
          'a': [1, 'x'],
        },
        null,
        const Json.text('2'),
      ],
      [u, null],
    ]);
    final r = await db.query('SELECT docs, ids::text[] FROM $t');
    eq(r.rows[0][0], [
      {
        'a': [1, 'x'],
      },
      null,
      2,
    ]);
    eq(r.rows[0][1], [u, null]);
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
    await fails(
      null,
      () => db.transaction((db) async {
        await db.query('INSERT INTO $t VALUES (2)');
        throw StateError('roll back');
      }),
    );
    eq(db.status, TransactionStatus.idle);
    eq([for (final r in (await db.query('SELECT id FROM $t')).rows) r[0]], [1]);
  });

  dbTest('documents', (db) async {
    final t = table();
    await db.query('CREATE COLLECTION $t');
    await db.query('CREATE TABLE ${t}_audit (n INT)');
    final p = db.collection(t);
    eq(await p.insertOne({'_id': 1, 'name': 'ann', 'age': 34}), 1);
    eq(
      await p.insertMany([
        {'_id': 2, 'name': 'bob', 'age': 25},
        '{"_id": 3, "name": "cy", "age": 40}',
      ]),
      [2, 3],
    );
    eq(
      await p.find(
        {
          'age': {r'$gte': 25},
        },
        {'name': 1, '_id': 0},
        {'age': -1},
        1,
        1,
      ),
      [
        {'name': 'ann'},
      ],
    );
    eq(
      await p.countDocuments({
        'age': {r'$gt': 30},
      }),
      2,
    );
    eq(
      await p.updateMany({}, {
        r'$max': {'age': 30},
      }),
      const UpdateResult(3, 1, null),
    );
    final u = await p.updateOne(
      {'name': 'dan'},
      {
        r'$set': {'age': 5},
      },
      upsert: true,
    );
    eq(u.matched + u.modified, 0);
    check(u.upsertedId != null, 'an upserted id');
    eq(await p.replaceOne({'_id': 3}, {'name': 'cyrus'}), const UpdateResult(1, 1, null));
    eq(await p.findOne({'_id': 3}), {'_id': 3, 'name': 'cyrus'});
    // An update needs operators; a replacement has none.
    await fails('22023', () => p.updateOne({}, {'name': 'x'}));
    await fails(
      '22023',
      () => p.replaceOne({}, {
        r'$set': {'a': 1},
      }),
    );
    eq(
      await p.deleteOne({
        'age': {r'$gte': 30},
      }),
      1,
    );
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
    Future<void> work(List<ResultRow> entries) async {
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
    await fails(
      null,
      () => s.process('workers', (_) async {
        await db.query("INSERT INTO ${t}_done VALUES (99, 'x')");
        throw StateError('failed');
      }),
    );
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
    // Ten billion rows: only what is read is produced (not in a page:
    // there a statement runs through, its result bounded).
    final big = await db.cursor(
      stepped
          ? 'SELECT 1 AS a, b FROM generate_series(1, 2000) b'
          : 'SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b',
      const [],
      500,
    );
    eq([for (final c in big.columns) c.name], ['a', 'b']);
    var n = 0;
    for (ResultRow? row; (row = await big.next()) != null;) {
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
    // A cursor left open: the next call skips its rows, and reading it
    // after that throws (not an end that looks like its last row).
    final unread = await db.cursor('SELECT * FROM generate_series(1, 5000)', const [], 100);
    eq((await db.query('SELECT 3')).rows[0][0], 3);
    final stopped = await fails(null, () => unread.next());
    eq(stopped!.message.contains('another statement'), true);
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
      2,
    );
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
    await fails(
      '23505',
      () => db.executeMany('INSERT INTO $t VALUES (\$1, \$2)', [
        [4, 'four'],
        [1, 'again'],
      ]),
    );
    eq((await db.query('SELECT count(*) FROM $t')).rows[0][0], 3);
    // Many statements: past the pipeline's window.
    final many = await db.pipeline([
      for (var i = 0; i < 3000; i++) Statement('SELECT \$1::text', ['x' * 40 + '$i']),
    ]);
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
    for (final (i, who, money) in [
      (1, 'ann@example.com', 100),
      (2, 'bob@example.com', -5),
      (3, 'ann@example.com', 7),
    ]) {
      await db.query('INSERT INTO $t VALUES (\$1, \$2, \$3, \$4)', [
        i,
        email.encrypt(who),
        email.blindIndex(who),
        balance.encrypt(money),
      ]);
    }
    final rows = (await db.query('SELECT id, email, balance FROM $t WHERE email_index = \$1 ORDER BY id', [
      email.blindIndex('ann@example.com'),
    ])).rows;
    eq(
      [
        for (final r in rows) [r[0], email.decrypt(r[1] as Uint8List), balance.decrypt(r[2] as Uint8List)],
      ],
      [
        [1, 'ann@example.com', 100],
        [3, 'ann@example.com', 7],
      ],
    );
  });
}

// ------------------------------------------------- beside the conformance

/// The tests every platform runs beside the conformance.
void common() {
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

  dbTest(
    'a statement is cancelled, and that one alone',
    (db) async {
      const long =
          'SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b WHERE a.a + b.b = -1';
      final running = CancelToken();
      final stopped = Future.delayed(const Duration(milliseconds: 200), running.cancel);
      await fails('57014', () => db.query(long, const [], running));
      eq(await stopped, true);
      eq((await db.query('SELECT 1')).rows.length, 1);
      // One that waits its turn is not sent; those around it run.
      final waiting = CancelToken();
      final before = db.query('SELECT 1');
      final refused = fails('57014', () => db.query('SELECT 2', const [], waiting));
      final after = db.query('SELECT 3');
      eq(await waiting.cancel(), true);
      await refused;
      eq((await before).rows.length + (await after).rows.length, 2);
      // Late: nothing, not the statement that runs then.
      final late = CancelToken();
      await db.query('SELECT 1', const [], late);
      final next = db.query('SELECT count(*) FROM generate_series(1, 1000) a, generate_series(1, 1000) b');
      eq(await late.cancel(), false);
      eq((await next).rows[0][0], 1000000);
    },
    skip: stepped
        ? 'a statement in a page runs on its own thread'
        : noCancel
        ? 'a server from before protocol 17'
        : null,
  );

  dbTest("a subject's key", (admin) async {
    final name = table();
    final who = 'dart-${_random.nextInt(1 << 30)}';
    final secret = List<int>.generate(32, (i) => i);
    final other = await open();
    try {
      try {
        await admin.query('CREATE TABLE $name (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)');
        await admin.query('ALTER TABLE $name SET SUBJECT (owner)');
        await admin.query("INSERT INTO $name VALUES (1, \$1, 'held')", [who]);
        await admin.holdSubjectKey(who, secret);
      } on NucleusError catch (e) {
        if (e.code == '55000') return log('      (no store of subject keys here)');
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
    final (results, error) = await db.queryText(
      'CREATE TABLE $t (k INT PRIMARY KEY, n NUMERIC(6, 2), d DATE); '
      "INSERT INTO $t VALUES (1, 2.5, '2026-01-02'), (2, NULL, NULL); SELECT * FROM $t ORDER BY k",
    );
    eq(error, null);
    eq([for (final r in results) r.command], ['CREATE TABLE', 'INSERT', 'SELECT']);
    eq(results[1].count, 2);
    eq(
      [for (final r in results[2].rows) r.values],
      [
        ['1', '2.50', '2026-01-02'],
        ['2', null, null],
      ],
    );
    final (done, failed) = await db.queryText('SELECT 1; SELECT nosuch FROM $t; SELECT 2');
    eq(done.length, 1);
    eq(failed?.code, '42703');
    eq((await db.query('SELECT 3')).rows[0][0], 3);
    // The session: a primary, its commits' tokens.
    eq(db.role, rolePrimary);
    check(db.lastCommit > BigInt.zero, 'a commit token');
    check(db.sessionId > 0 && db.serverVersion.isNotEmpty, 'the Welcome read');
  });

  test('boxes', () async {
    final store = BoxStore(await open(), open);
    final name = table();
    final box = await store.box<Object?>(name);
    check(identical(await store.box<Object?>(name), box), 'the same box again');
    eq(await store.boxExists(name), true);
    final events = <BoxEvent>[];
    final watching = (await box.watching()).listen(events.add);
    final one = (await box.watching(key: 'theme')).first;
    await box.put('theme', 'dark');
    await box.put(7, {
      'n': 1,
      'tags': ['a', 'b'],
    });
    await box.putAll({'a': 1.5, 'b': true, 'c': null});
    eq(await box.get('theme'), 'dark');
    eq(await box.get(7), {
      'n': 1,
      'tags': ['a', 'b'],
    });
    eq(await box.get('missing', defaultValue: 'x'), 'x');
    eq(await box.containsKey('c'), true);
    eq(await box.get('c'), null);
    eq(await box.length, 5);
    eq(await box.keys(), ['a', 'b', 'c', 'theme', 7]);
    eq((await box.toMap())['a'], 1.5);
    await box.put('theme', 'light');
    await box.delete('b');
    await box.deleteAll(['a', 'c']);
    eq(await box.values(), [
      'light',
      {
        'n': 1,
        'tags': ['a', 'b'],
      },
    ]);
    await fails('22023', () => box.get(1.5));
    // Watched: each key's value as it commits, deletions too.
    // (In a page a watch is polled: changes between two looks come as
    // their last value.)
    final first = await one.timeout(const Duration(seconds: 10));
    eq([first.key, first.deleted], ['theme', false]);
    check(stepped ? ['dark', 'light'].contains(first.value) : first.value == 'dark', 'the first value');
    // Polled (a page), the events replayed are the box as it is; else
    // each change comes, a deletion too.
    final now = await box.toMap();
    Map<Object, Object?> replay() {
      final m = <Object, Object?>{};
      for (final e in events) {
        e.deleted ? m.remove(e.key) : m[e.key] = e.value;
      }
      return m;
    }

    bool settled() => stepped ? same(replay(), now) : events.any((e) => e.key == 'c' && e.deleted);
    for (var i = 0; i < 200 && !settled(); i++) {
      await Future<void>.delayed(const Duration(milliseconds: 25));
    }
    await watching.cancel();
    final themes = events.where((e) => e.key == 'theme').map((e) => e.value).toList();
    if (stepped) {
      eq(replay(), now);
      eq(themes.last, 'light');
    } else {
      eq(themes, ['dark', 'light']);
      check(events.any((e) => e.key == 'b' && e.deleted), 'b deleted');
    }
    // The box is a collection: SQL's and documents' too.
    eq(await store.client.collection(name).countDocuments({'v': 'light'}), 1);
    eq(await box.clear(), 2);
    await store.deleteBox(name);
    eq(await store.boxExists(name), false);
    await store.close();
  });

  test('a box in memory', () async {
    final base = await open();
    final store = BoxStore(base, open);
    final name = table();
    final errors = <Object>[];
    final box = await store.memoryBox<Object?>(name, onError: (e, _) => errors.add(e));
    check(identical(await store.memoryBox<Object?>(name), box), 'the same box again');
    // Read at once, durable once the future completes.
    final put = box.put('theme', 'dark');
    eq(box.get('theme'), 'dark');
    eq(box['missing'], null);
    eq(box.get('missing', defaultValue: 'x'), 'x');
    eq(box.unsaved, 1);
    await put;
    eq(box.unsaved, 0);
    eq(await box.box.get('theme'), 'dark');
    // Joined: a key put many times while a commit runs is written once.
    final versions = await store.box<Object?>(name);
    final events = <BoxEvent>[];
    final watching = (await versions.watching(key: 'n')).listen(events.add);
    for (var i = 0; i < 500; i++) {
      box.put('n', i);
    }
    box.putAll({
      'a': {
        'x': [1, 2],
      },
      7: null,
    });
    box.delete('theme');
    eq(box.length, 3);
    eq(box.keys, ['n', 'a', 7]);
    eq(box.values.first, 499);
    eq(box.containsKey(7), true);
    await box.flush();
    eq(await versions.toMap(), box.toMap());
    for (var i = 0; i < 200 && events.isEmpty; i++) {
      await Future<void>.delayed(const Duration(milliseconds: 25));
    }
    await watching.cancel();
    eq(events.map((e) => e.value).toList(), [499], 'written once');
    // What is written is the value as it was put.
    final list = [1];
    box.put('list', list);
    list.add(2);
    await box.flush();
    eq(await versions.get('list'), [1]);
    // A wrong value or key is refused at once, memory as it was.
    final loop = <Object?>[];
    loop.add(loop);
    await fails('22023', () async => box.put('bad', loop));
    await fails('22023', () async => box.put(1.5, 1));
    eq(box.containsKey('bad'), false);
    // Emptied, then written to: in that order.
    box.clear();
    box.put('after', 1);
    eq(box.toMap(), {'after': 1});
    await box.flush();
    eq(await versions.toMap(), {'after': 1});
    // A write that fails: memory stands, the write goes again.
    final t = ident(name);
    await base.query('ALTER TABLE $t RENAME TO ${ident('${name}_away')}');
    await fails(null, () => box.put('later', 2));
    eq(errors.length, 1);
    eq([box.get('later'), box.unsaved], [2, 1]);
    box.put('later', 3).ignore();
    box.delete('after').ignore();
    await fails(null, box.flush);
    await base.query('ALTER TABLE ${ident('${name}_away')} RENAME TO $t');
    await box.flush();
    eq(box.unsaved, 0);
    eq(await versions.toMap(), {'later': 3});
    // Not part of a transaction the store's connection is in.
    await base.query('BEGIN');
    await box.put('own', 1);
    await base.query('ROLLBACK');
    eq(await versions.get('own'), 1);
    // Closed, what it holds is written; opened again, it is read.
    box.put('last', 'x');
    await box.close();
    await fails('08003', () async => box.get('last'));
    final again = await store.memoryBox<Object?>(name, copy: true);
    eq(again.toMap(), {'last': 'x', 'later': 3, 'own': 1});
    // Copied: a value in the hand is not the box's.
    final m = <String, dynamic>{
      'a': <dynamic>[1],
    };
    again.put('m', m);
    (m['a'] as List).add(2);
    ((again.get('m') as Map)['a'] as List).add(3);
    eq(again.get('m'), {
      'a': [1],
    });
    await store.close(); // (writes it)
    final s2 = BoxStore(await open(), open);
    eq(await (await s2.box<Object?>(name)).get('m'), {
      'a': [1],
    });
    await s2.deleteBox(name);
    await s2.close();
  });

  test('a box in memory, its values frozen', () async {
    final base = await open();
    final store = BoxStore(base, open);
    final name = table();
    final errors = <String?>[];
    final box = await store.memoryBox<Object?>(
      name,
      frozen: true,
      onError: (e, _) => errors.add(e is NucleusError ? e.code : '$e'),
    );
    final plain = await store.box<Object?>(name);
    // Encoded as it is written, once however often it was put.
    final one = _Counted();
    for (var i = 0; i < 100; i++) {
      box.put('a', {'i': i, 'one': one});
    }
    eq((box.get('a') as Map)['i'], 99);
    await box.flush();
    eq(one.encoded, 1);
    eq(await plain.get('a'), {'i': 99, 'one': 'one'});
    // Also while a commit is on its way: the last one is what stays.
    final many = _Counted();
    for (var i = 0; i < 50; i++) {
      box.put('a', {'i': i, 'many': many});
      if (i % 10 == 0) await Future<void>.delayed(Duration.zero);
    }
    await box.flush();
    check(many.encoded <= 6, 'encoded ${many.encoded} times');
    eq(await plain.get('a'), {'i': 49, 'many': 'one'});
    // Put as it is: nothing is written.
    Map<String, Object?> value(Object? last) => {
      'n': 1,
      's': 'x',
      'l': [1, 2.5, null, true],
      'm': {'k': last},
    };
    await box.put('v', value(1));
    await base.query('DELETE FROM ${ident(name)}');
    await box.put('v', value(1));
    await box.flush();
    eq(await plain.keys(), []);
    // Any difference is: another value, an absent key for a null, a length.
    for (final v in [
      value(2),
      value(null),
      {
        ...value(null),
        'm': {'other': null},
      },
      {
        ...value(1),
        'l': [1, 2.5, null],
      },
      null,
      'x',
    ]) {
      await box.put('v', v);
      eq(await plain.get('v'), v);
      eq(box.get('v'), v);
    }
    // What json does not hold is told as it is written; the rest is.
    final loop = <Object?>[];
    loop.add(loop);
    box.put('good', 1).ignore();
    await fails('22023', () => box.put('v', loop));
    eq(errors, ['22023']);
    eq([box.containsKey('v'), box.unsaved], [false, 0]);
    eq(await plain.toMap(), {'good': 1});
    // One that failed to be written goes again, also where it is put again
    // as it was.
    await base.query('ALTER TABLE ${ident(name)} RENAME TO ${ident('${name}_away')}');
    await fails(null, () => box.put('later', value(1)));
    await base.query('ALTER TABLE ${ident('${name}_away')} RENAME TO ${ident(name)}');
    await box.put('later', value(1));
    eq(box.unsaved, 0);
    eq(await plain.get('later'), value(1));
    // Emptied, then put as it was before.
    box.clear();
    await box.put('good', 1);
    eq(await plain.toMap(), {'good': 1});
    await store.deleteBox(name);

    // With limits: the size is known at the commit, which keeps them.
    final sized = table();
    Future<int> stored() async =>
        (await base.query(
              "SELECT coalesce(sum(octet_length((doc -> 'v')::text) + octet_length(_id::text)), 0)::int FROM ${ident(sized)}",
            )).rows[0][0]
            as int;
    var b = await store.memoryBox<Object?>(
      sized,
      frozen: true,
      limits: BoxLimits(maxBytes: 1000, keep: (k) => k == 'root'),
      onError: (_, _) {},
    );
    b.put('root', 'é€😀' * 10);
    for (var i = 0; i < 30; i++) {
      b.put(i, 'x' * 98);
    }
    await b.flush();
    eq(await stored(), b.stats.bytes);
    check(b.stats.bytes <= 1000 && b.length >= 8 && b.containsKey('root') && b.containsKey(29), '${b.stats}');
    // One grown past them by puts of its own: others leave for it.
    b.put(29, 'x' * 10);
    b.put(29, 'x' * 600);
    await b.flush();
    eq(await stored(), b.stats.bytes);
    check(b.stats.bytes <= 1000 && b.containsKey(29), '${b.stats}');
    // Larger than the limit alone: it leaves, what came with it is kept.
    b.put('small', 1).ignore();
    await fails('53400', () => b.put(29, 'x' * 1000));
    eq([b.containsKey(29), b.get('small')], [false, 1]);
    eq((await (await store.box<Object?>(sized)).keys()).toSet(), b.keys.toSet());
    await store.deleteBox(sized);

    // Where nothing leaves for room, refused at once.
    b = await store.memoryBox<Object?>(sized, frozen: true, limits: const BoxLimits(maxBytes: 100, evict: Evict.none));
    await b.put('a', 'x' * 50);
    await fails('53400', () async => b.put('b', 'x' * 50));
    eq(b.keys, ['a']);
    await fails('53400', () async => b.put('a', 'x' * 200));
    eq(b.get('a'), 'x' * 50);
    await store.deleteBox(sized);
    // With an age, a put renews it, though the value is the same.
    b = await store.memoryBox<Object?>(
      sized,
      frozen: true,
      limits: const BoxLimits(maxAge: Duration(milliseconds: 1500)),
    );
    await b.put('a', 1);
    await Future<void>.delayed(const Duration(milliseconds: 900));
    await b.put('a', 1);
    await Future<void>.delayed(const Duration(milliseconds: 900));
    eq(b.get('a'), 1);
    await store.deleteBox(sized);
    // Copied too: a value in the hand may change.
    b = await store.memoryBox<Object?>(sized, frozen: true, copy: true);
    final list = <Object?>[1];
    b.put('l', list);
    list.add(2);
    await b.flush();
    eq(await (await store.box<Object?>(sized)).get('l'), [1]);
    await b.put('l', list);
    eq(await (await store.box<Object?>(sized)).get('l'), [1, 2]);
    await store.deleteBox(sized);
    await store.close();
  });

  test('a box in memory follows what others write', () async {
    final store = BoxStore(await open(), open);
    final name = table();
    final box = await store.memoryBox<Object?>(name, follow: true);
    final other = BoxStore(await open(), open);
    final theirs = await other.box<Object?>(name);
    Future<void> until(bool Function() ok, String what) async {
      for (var i = 0; i < 400 && !ok(); i++) {
        await Future<void>.delayed(const Duration(milliseconds: 25));
      }
      check(ok(), what);
    }

    await theirs.put('a', 1);
    await until(() => box.get('a') == 1, 'theirs seen');
    await theirs.delete('a');
    await until(() => !box.containsKey('a'), 'their delete seen');
    // Both write one key, many times: at the end both hold the same, and
    // ours is never seen going back.
    var back = false;
    for (var i = 1; i <= 60; i++) {
      box.put('mine', i);
      if (i % 3 == 0) await theirs.put('both', -i);
      if (i % 5 == 0) await box.put('both', i);
      back |= box.get('mine') != i;
    }
    await box.flush();
    check(!back, 'ours stands');
    final want = await theirs.toMap();
    await until(() => same(box.toMap(), want), 'the same at the end');
    await other.close();
    await store.deleteBox(name);
    await store.close();
  });

  test('a box with limits', () async {
    final store = BoxStore(await open(), open);
    for (final memory in [false, true]) {
      final name = table();
      Future<
        (
          Future<void> Function(Object, Object?),
          Future<Object?> Function(Object),
          Future<List<Object>> Function(),
          Future<BoxStats> Function(),
          Future<void> Function(),
        )
      >
      opened(BoxStore s, BoxLimits limits, [String? n]) async {
        if (memory) {
          final b = await s.memoryBox<Object?>(n ?? name, limits: limits);
          return (b.put, (Object k) async => b.get(k), () async => b.keys, () async => b.stats, b.flush);
        }
        final b = await s.box<Object?>(n ?? name, limits: limits);
        return (b.put, (Object k) => b.get(k), b.keys, b.stats, b.flush);
      }

      final lru = BoxLimits(maxEntries: 10, keep: (k) => k == 'root');
      var (put, get, keys, stats, flush) = await opened(store, lru);
      await put('root', 0);
      for (var i = 0; i < 10; i++) {
        await put(i, i);
        eq(await get(1), i < 1 ? null : 1); // (read again and again)
      }
      // 11 were over 10: down to 9, the least recently used gone, the
      // kept one and the one read not.
      eq((await keys()).toSet(), {'root', 1, 3, 4, 5, 6, 7, 8, 9});
      var s = await stats();
      eq([s.entries, s.evictions, s.expired], [9, 2, 0]);
      check(s.bytes > 0, 'bytes counted');
      await get(3);
      await flush();
      // The database holds what the box does, and the order is kept.
      final s2 = BoxStore(await open(), open);
      eq((await (await s2.box<Object?>(name)).keys()).toSet(), (await keys()).toSet());
      await s2.close();
      final s3 = BoxStore(await open(), open);
      (put, get, keys, stats, flush) = await opened(s3, lru);
      await put('x', 1);
      await put('y', 1);
      eq((await keys()).toSet(), {'root', 6, 7, 8, 9, 1, 3, 'x', 'y'});
      await flush();
      await s3.close();

      // Bytes: an entry that can never fit is refused.
      final sized = table();
      (put, get, keys, stats, flush) = await opened(store, const BoxLimits(maxBytes: 1000, evict: Evict.oldest), sized);
      for (var i = 0; i < 20; i++) {
        await put(i, 'x' * 98); // (100 as json, and its key)
        await get(0);
      }
      s = await stats();
      check(s.bytes <= 1000 && s.entries >= 8, '$s');
      eq((await keys()).last, 19);
      eq(await get(0), null, 'the oldest goes though it was read');
      await fails('53400', () => put('big', 'x' * 1000));
      eq((await stats()).entries, s.entries);

      // None leaves: the write is refused.
      final full = table();
      (put, get, keys, stats, flush) = await opened(store, const BoxLimits(maxEntries: 2, evict: Evict.none), full);
      await put('a', 1);
      await put('b', 1);
      await fails('53400', () => put('c', 1));
      await put('b', 2);
      eq(await keys(), ['a', 'b']);

      // Too old: not read, then deleted.
      final aged = table();
      (put, get, keys, stats, flush) = await opened(store, const BoxLimits(maxAge: Duration(milliseconds: 600)), aged);
      await put('a', 1);
      eq(await get('a'), 1);
      await Future<void>.delayed(const Duration(milliseconds: 700));
      eq(await get('a'), null);
      eq(await keys(), []);
      eq((await stats()).entries, 0);
      await put('b', 1);
      await flush();
      final plain = BoxStore(await open(), open);
      eq(await (await plain.box<Object?>(aged)).keys(), ['b']);
      for (final n in [name, sized, full, aged]) {
        await store.deleteBox(n);
      }
      await plain.close();
    }
    await store.close();
  });
}

/// Counts how often it was encoded.
class _Counted {
  int encoded = 0;

  @override
  String toString() {
    encoded++;
    return 'one';
  }
}
