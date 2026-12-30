// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The Dart driver's tests on the Dart VM — `dart run test/nucleus_test.dart`,
// no dependencies: the conformance cases and the common tests (suite.dart),
// then what needs files, a server's logins and its other doors.  Against a
// running server: NUCLEUS_HOST, NUCLEUS_PORT (127.0.0.1:20035 when unset);
// NUCLEUS_TLS_CA, _CERT, _KEY; NUCLEUS_SOCKET; NUCLEUS_WS; NUCLEUS_TOKEN;
// NUCLEUS_LDAP_USER, _PASSWORD; NUCLEUS_VECTORS (else encrypted-columns.txt
// beside the package, in its own repository, or in nucleus's drivers/).
// NUCLEUS_URL: a connection string to test on instead — `file:dir` or
// `:memory:` a database in this process (the engine NUCLEUS_EMBEDDED_LIB
// names, else the bundled one), `ws://…/ncp` a server over a WebSocket.

import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:nucleus_db/nucleus_db.dart';

import 'suite.dart';

final env = Platform.environment;
final options = ConnectOptions(
  host: env['NUCLEUS_HOST'] ?? '127.0.0.1',
  port: int.parse(env['NUCLEUS_PORT'] ?? '$defaultPort'),
);
final url = env['NUCLEUS_URL'];
bool _inApp = false;

Future<void> main() async {
  embedded = url != null && (url!.startsWith('file:') || url == ':memory:');
  noCancel = env['NUCLEUS_NO_CANCEL'] != null;
  open = () => url == null ? connect(options) : connectTo(url!, options: options);
  exit(await runTests(_all) == 0 ? 0 : 1);
}

/// The tests inside an app (examples/flutter's integration test): on the
/// databases [opener] opens — each a session on the app's database.  How
/// many failed.
Future<int> runInApp(Future<Client> Function() opener) {
  open = opener;
  embedded = true;
  _inApp = true;
  return runTests(_all);
}

void _all() {
  conformance();
  common();
  vm();
}

Uint8List _hex(String s) =>
    Uint8List.fromList([for (var i = 0; i < s.length; i += 2) int.parse(s.substring(i, i + 2), radix: 16)]);
String _toHex(List<int> b) => b.map((x) => x.toRadixString(16).padLeft(2, '0')).join();

void vm() {
  final loginSkip = embedded
      ? 'a database in the process has no login'
      : url != null
      ? 'over the URL given'
      : null;
  final tlsCa = env['NUCLEUS_TLS_CA'];

  // The pool: of the server's connections, or of a database it opens.
  Future<Pool> pool({int maxSize = 10, Duration timeout = const Duration(seconds: 5)}) => embedded
      ? Pool.open(':memory:', maxSize: maxSize, timeout: timeout)
      : url != null
      ? Pool.open(url!, options: options, maxSize: maxSize, timeout: timeout)
      : Future.value(Pool(() => connect(options), maxSize: maxSize, timeout: timeout));

  test('another database of the server', () async {
    final here = await connect(options);
    final shop = 'dart_${DateTime.now().microsecondsSinceEpoch}';
    try {
      await here.query('CREATE DATABASE $shop');
    } on NucleusError catch (e) {
      eq(e.code, '42601', 'a server from before 0.5.0 has one database');
      await here.close();
      return;
    }
    final there = await connect(options.copyWith(database: shop));
    eq((await there.query('SELECT current_database()')).rows[0][0], shop);
    await there.query('CREATE TABLE sold (name TEXT)');
    await there.query("INSERT INTO sold VALUES ('Tihany')");
    await fails('42P01', () => here.query('SELECT * FROM sold'));
    await there.close();
    eq((await here.query('SELECT name FROM $shop.public.sold')).rows[0][0], 'Tihany');
    await here.query('DROP DATABASE $shop WITH (FORCE)');
    await here.close();
  }, skip: loginSkip);

  test('a pooled connection is lent again, left as its login left it', () async {
    final p = await pool(maxSize: 2);
    final first = await p.acquire();
    await first.query("SET statement_timeout = '5s'");
    await first.query('BEGIN');
    await p.release(first);
    final again = await p.acquire();
    check(identical(again, first), 'the idle connection lent again');
    eq(again.status, TransactionStatus.idle, 'its transaction rolled back');
    await fails('42704', () => again.query('SHOW statement_timeout'));
    await p.release(again);
    eq(p.stats(), {'size': 1, 'idle': 1, 'lent': 0, 'waiting': 0});
    await p.close();
  });

  test('a pooled transaction commits, or rolls back when it throws', () async {
    final p = await pool();
    final t = 'dpool_${DateTime.now().microsecondsSinceEpoch}';
    await p.query('CREATE TABLE $t (id int PRIMARY KEY)');
    await p.transaction((c) => c.query('INSERT INTO $t VALUES (1)'));
    await fails(
      null,
      () => p.transaction((c) async {
        await c.query('INSERT INTO $t VALUES (2)');
        throw StateError('no');
      }),
    );
    eq((await p.query('SELECT count(*) FROM $t')).rows[0][0], 1);
    await p.query('DROP TABLE $t');
    await p.close();
  });

  test('a pool lends no more than maxSize; a wait past its time throws', () async {
    final p = await pool(maxSize: 2);
    final t = 'dpool_${DateTime.now().microsecondsSinceEpoch}';
    await p.query('CREATE TABLE $t (n int PRIMARY KEY)');
    var most = 0;
    await Future.wait([
      for (var i = 0; i < 40; i++)
        p.connection((c) async {
          final size = p.stats()['size']!;
          if (size > most) most = size;
          await c.query('INSERT INTO $t VALUES (\$1)', [i]);
        }),
    ]);
    check(most <= 2, 'at most 2 connections, $most seen');
    eq((await p.query('SELECT count(*) FROM $t')).rows[0][0], 40);
    final a = await p.acquire(), b = await p.acquire();
    final e = await fails('53300', () => p.acquire(const Duration(milliseconds: 100)));
    check(e is PoolTimeout, 'a PoolTimeout');
    final waiting = p.acquire();
    await p.release(a);
    check(identical(await waiting, a), 'the one given back');
    await p.release(b);
    await p.release(a);
    await p.query('DROP TABLE $t');
    await p.close();
    check(await fails(null, () => p.acquire()) is PoolClosed, 'closed');
  });

  test('a pooled cursor left unread is stopped before its connection is lent again', () async {
    final p = await pool(maxSize: 1);
    final unread = await p.connection((c) => c.cursor('SELECT g FROM generate_series(1, 100000) g', const [], 10));
    eq((await p.query('SELECT 7')).rows[0][0], 7);
    final e = await fails(null, () => unread.next());
    check(e != null && e.message.contains('another statement'), 'stopped: $e');
    await p.close();
  });

  test("the encrypted columns' vectors", () async {
    final script = File.fromUri(Platform.script).parent;
    final path =
        env['NUCLEUS_VECTORS'] ??
        [
          '${script.parent.path}/encrypted-columns.txt',
          '${script.parent.parent.path}/encrypted-columns.txt',
        ].firstWhere((p) => File(p).existsSync());
    final lines = File(
      path,
    ).readAsLinesSync().where((l) => l.isNotEmpty && !l.startsWith('#')).map((l) => l.split(' ')).toList();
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
  }, skip: _inApp ? 'no files beside an app' : null);

  test('authentication', () async {
    await fails('28P01', () => connect(options.copyWith(password: 'wrong')));
  }, skip: loginSkip);

  // A server that asks for the password and never proves it knows it
  // (scripts/fake-server.py).
  test('impostor', () async {
    final o = ConnectOptions(host: '127.0.0.1', port: int.parse(env['NUCLEUS_IMPOSTOR']!), password: 'nucleus');
    Object? error;
    try {
      await (await connect(o)).close();
    } catch (e) {
      error = e;
    }
    eq('$error'.contains('could not prove'), true, '$error');
  }, skip: loginSkip ?? (env['NUCLEUS_IMPOSTOR'] == null ? 'no impostor' : null));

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
    eq((await db.query("SELECT current_user, current_setting('nucleus.claims.tenant')")).rows[0].values, [
      'drivers_oidc',
      'acme',
    ]);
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
      final byCert = await connect(
        options.copyWith(
          tlsCa: tlsCa,
          tlsCert: env['NUCLEUS_TLS_CERT'],
          tlsKey: env['NUCLEUS_TLS_KEY'],
          password: 'wrong',
        ),
      );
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

  test(
    'a WebSocket',
    () async {
      final db = await connect(options.copyWith(webSocket: env['NUCLEUS_WS']));
      eq((await db.query(r'SELECT $1::text', ['over a websocket'])).rows[0][0], 'over a websocket');
      eq((await (await db.cursor('SELECT * FROM generate_series(1, 3000)', const [], 100)).all()).length, 3000);
      await db.close();
    },
    skip: url != null
        ? 'over the URL given'
        : env['NUCLEUS_WS'] == null
        ? 'the server has no web front end'
        : null,
  );

  test(
    'sync: a device in the process and a server',
    () async {
      final server = await connect(options);
      final device = await connectTo(':memory:');
      try {
        final t = table();
        // A key past 2^53: the request and the answer go as text.
        const big = 4611686018427387905;
        await server.query('CREATE TABLE $t (id BIGINT PRIMARY KEY, title TEXT, done BOOLEAN)');
        await server.query("INSERT INTO $t VALUES (\$1, 'milk', false), (2, 'eggs', false)", [big]);
        await device.query('SYNC SHAPE s AS SELECT * FROM $t');
        await device.sync(server);
        eq(
          [for (final r in (await device.query('SELECT * FROM $t ORDER BY id')).rows) r.values],
          [
            [2, 'eggs', false],
            [big, 'milk', false],
          ],
        );
        // Offline on both sides; the server's write wins the row both changed.
        await device.query('UPDATE $t SET done = true WHERE id = \$1', [big]);
        await device.query("UPDATE $t SET title = 'mine' WHERE id = 2");
        await server.query("UPDATE $t SET title = 'theirs' WHERE id = 2");
        eq(await device.syncPending(), 2);
        eq(await device.syncSettle(server), true);
        final want = [
          [2, 'theirs', false],
          [big, 'milk', true],
        ];
        eq([for (final r in (await server.query('SELECT * FROM $t ORDER BY id')).rows) r.values], want);
        eq([for (final r in (await device.query('SELECT * FROM $t ORDER BY id')).rows) r.values], want);
        eq([for (final r in (await device.query('SELECT code FROM nc_sync_refused')).rows) r[0]], ['23N01']);
      } finally {
        await device.close();
        await server.close();
      }
    },
    skip: !embedded || env['NUCLEUS_PORT'] == null
        ? 'the device is a database in the process, the server a server'
        : null,
  );

  test(
    'sync: one round takes a copy in parts',
    () async {
      final server = await connect(options);
      final device = await connectTo(':memory:');
      try {
        final t = table();
        await server.query('CREATE TABLE $t (id INT PRIMARY KEY)');
        await server.query('INSERT INTO $t SELECT g FROM generate_series(1, 20) g');
        // (Parts of a few rows, for tests: else a shape past 100,000 is.)
        await server.query("SET sync_changes = 'parts'");
        await device.query('SYNC SHAPE s AS SELECT * FROM $t');
        await device.sync(server);
        eq((await device.query('SELECT count(*)::int, max(id) FROM $t')).rows[0].values, [20, 20]);
        eq((await device.query('SELECT whole FROM nc_catalog.sync_shapes')).rows[0][0], true);
      } finally {
        await device.close();
        await server.close();
      }
    },
    skip: !embedded || env['NUCLEUS_PORT'] == null
        ? 'the device is a database in the process, the server a server'
        : null,
  );

  test('a database under a key', () async {
    final key = Uint8List.fromList([for (var i = 0; i < 32; i++) i]);
    final other = Uint8List(32);
    final dir = Directory.systemTemp.createTempSync('nucleus-key-');
    try {
      final at = '${dir.path}/sealed';
      final db = await Database.openEncrypted(at, key, options: 'cache=16MB');
      final c = await db.connect();
      await c.query("CREATE TABLE kept AS SELECT 'SECRETWORD' AS v");
      await fails('28000', () => Database.open(at));
      await fails('28P01', () => Database.openEncrypted(at, other));
      final backup = "BACKUP TO '${dir.path}/backup'";
      await fails('55000', () => c.query(backup));
      await fails('22023', () async => Database.setBackupKey(Uint8List(5)));
      Database.setBackupKey(other);
      await c.query(backup);
      Database.setBackupKey(null);
      await c.close();
      await db.close();
      for (final f in dir.listSync(recursive: true).whereType<File>()) {
        if (latin1.decode(f.readAsBytesSync()).contains('SECRETWORD')) throw 'in the clear: ${f.path}';
      }
      await fails('28000', () => Database.open(at));
      await fails('28P01', () => connectTo('file:$at', encryptionKey: other));
      await fails('58000', () => Database.openEncrypted(at, Uint8List(0)));
      final pool = await Pool.open('file:$at', encryptionKey: key);
      final again = await pool.acquire();
      eq((await again.query('SELECT v FROM kept')).rows[0][0], 'SECRETWORD');
      pool.release(again);
      await pool.close();
      await (await Database.open('${dir.path}/plain')).close();
      await fails('55000', () => Database.openEncrypted('${dir.path}/plain', key));
      await fails('22023', () => connectTo('nucleus://127.0.0.1:1', encryptionKey: key));
    } finally {
      dir.deleteSync(recursive: true);
    }
  }, skip: embedded ? null : 'the engine only on a database in the process');

  test('a database in memory, and one on files', () async {
    final a = await connectTo(':memory:');
    final b = await connectTo(':memory:');
    await a.query('CREATE TABLE only_here (n INT)');
    // Each :memory: its own database.
    await fails('42P01', () => b.query('SELECT * FROM only_here'));
    await a.close();
    await b.close();
    final dir = Directory.systemTemp.createTempSync('nucleus-dart-');
    try {
      final db = await Database.open(dir.path, 'cache=16MB; checkpoint=64MB');
      final c1 = await db.connect();
      await c1.query('CREATE TABLE kept (n INT)');
      await c1.query('INSERT INTO kept VALUES (7)');
      final c2 = await db.connect();
      eq((await c2.query('SELECT n FROM kept')).rows[0][0], 7);
      // A checkpoint, sessions open, lets go of the log.
      int log() => Directory(
        '${dir.path}/wal',
      ).listSync(recursive: true).whereType<File>().fold(0, (n, f) => n + f.lengthSync());
      await c1.query("INSERT INTO kept SELECT 7 FROM generate_series(1, 200000)");
      final before = log();
      await db.checkpoint();
      if (before < 4 << 20 || log() >= 4 << 20) throw 'the log: $before, then ${log()}';
      await c1.query('DELETE FROM kept');
      await c1.query('INSERT INTO kept VALUES (7)');
      await c1.close();
      await c2.close();
      await db.close();
      // Opened again: still there.
      final again = await connectTo('file:${dir.path}');
      eq((await again.query('SELECT n FROM kept')).rows[0][0], 7);
      await again.close();
      await fails('08003', () => db.connect());
    } finally {
      dir.deleteSync(recursive: true);
    }
  }, skip: embedded ? null : 'the engine only on a database in the process');
}
