// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The tests in a page (nucleus PLAN.md §M14.36 DF5): the conformance cases
// and the common tests (../suite.dart) on a database in the page — the
// engine in the JavaScript driver's worker, its storage in OPFS — and,
// given `?ws=<url>`, on a server over the page's WebSocket.  The page
// sets `window.done` to a promise of how many failed; nucleus's
// drivers/js/test/browser.mjs --page opens it in headless Chrome
// (index.html compiled to JavaScript, wasm.html to WebAssembly).
//
//   dart compile js -o test/web/main.dart.js test/web/main.dart

import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'package:nucleus_db/nucleus_db.dart';

import '../suite.dart';

/// The worker, as the repository is served (browser.mjs serves its root).
const _worker = '/drivers/js/dist/worker.js';

Future<int> _run() async {
  final name = 'dart-web-${DateTime.now().microsecondsSinceEpoch}';
  final db = await Database.open(name, '', _worker);
  try {
    open = db.connect;
    embedded = true;
    stepped = true;
    final failed = await runTests(() {
      conformance();
      common();
    });
    await db.checkpoint();
    log('ok    checkpoint()');
    // A connection string reaches the same engine: a second database,
    // in memory, opened and closed with its connection.
    final c = await connectTo(':memory:', libraryPath: _worker);
    final r = await c.query('SELECT 40 + 2 AS answer');
    await c.close();
    if (r.rows.single['answer'] != 42) {
      log('FAIL  connectTo(":memory:"): ${r.rows.single['answer']}');
      return failed + 1;
    }
    log('ok    connectTo(":memory:")');
    // One under a key, in the page's storage: closed, opened again.
    final (key, other) = (Uint8List(32)..[0] = 1, Uint8List(32));
    Future<String?> code(Future<Database> Function() open) async {
      try {
        await (await open()).close();
        return null;
      } on NucleusError catch (e) {
        return e.code;
      }
    }

    final sealed = '$name-sealed';
    final under = await Database.openEncrypted(sealed, key, libraryPath: _worker);
    final k = await under.connect();
    await k.query('CREATE TABLE kept AS SELECT 7 AS n');
    await k.close();
    await under.close();
    final got = [
      await code(() => Database.open(sealed, '', _worker)),
      await code(() => Database.openEncrypted(sealed, other, libraryPath: _worker)),
      await code(() => Database.openEncrypted(sealed, key, libraryPath: _worker)),
    ];
    if ('$got' != '[28000, 28P01, null]') {
      log('FAIL  openEncrypted: $got');
      return failed + 1;
    }
    log('ok    openEncrypted');
    // A server over the page's WebSocket, when the page is given one
    // (index.html?ws=ws://127.0.0.1:20039/ncp): the same tests there.
    final ws = Uri.base.queryParameters['ws'];
    if (ws == null) return failed;
    log('-- over $ws');
    open = () => connect(ConnectOptions(webSocket: ws));
    embedded = false;
    stepped = false;
    return failed +
        await runTests(() {
          conformance();
          common();
        });
  } finally {
    await db.close();
  }
}

void main() {
  globalContext['done'] = _run()
      .then(
        (n) => n.toJS,
        onError: (Object e, StackTrace s) {
          log('FAIL  $e\n$s');
          return 1.toJS;
        },
      )
      .toJS;
}
