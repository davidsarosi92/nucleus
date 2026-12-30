// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The web (nucleus PLAN.md §M14.36 DF5): a database in the page — the
// embedded engine compiled to WebAssembly (§M14.23), run in a Web Worker
// with its storage in OPFS (it survives reloads; one tab holds a directory
// at a time), or in memory — and servers over a WebSocket.  The worker is
// the JavaScript driver's (`worker.js`, its wasm beside it), which
// `dart run nucleus_db:setup_web` copies into the app's `web/nucleus/`;
// this file sends it whole protocol messages through dart:js_interop.
//
// The engine runs a statement to its end in one call (nothing in a page
// may wait), so a session is eager: what the client writes in one turn of
// the event loop goes together — a COPY with its data — and the replies
// come back whole.

import 'dart:async';
import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'client.dart';
import 'target.dart';
import 'values.dart';

@JS('Worker')
extension type _Worker._(JSObject _) implements JSObject {
  external _Worker(JSString url, JSObject options);
  external void postMessage(JSAny? message);
  external set onmessage(JSFunction? f);
  external set onerror(JSFunction? f);
}

@JS('WebSocket')
extension type _WebSocket._(JSObject _) implements JSObject {
  external _WebSocket(JSString url, JSArray<JSString> protocols);
  external set binaryType(JSString t);
  external void send(JSAny data);
  external void close();
  external set onopen(JSFunction? f);
  external set onmessage(JSFunction? f);
  external set onclose(JSFunction? f);
  external set onerror(JSFunction? f);
}

JSObject _object(Map<String, JSAny?> fields) {
  final o = JSObject();
  fields.forEach((k, v) => o[k] = v);
  return o;
}

/// The engine's worker, one per page (or per settings given).
class _Engine {
  final _Worker _w;
  int _next = 1;
  final Map<int, Completer<JSAny?>> _waiting = {};

  _Engine(String worker, String? wasm, String? pool) : _w = _Worker(worker.toJS, _object({'type': 'module'.toJS})) {
    _w.onmessage = ((JSObject ev) {
      final d = ev['data'] as JSObject;
      final c = _waiting.remove((d['id'] as JSNumber).toDartInt);
      if (c == null) return;
      if ((d['ok'] as JSBoolean).toDart) {
        c.complete(d['value']);
      } else {
        c.completeError(NucleusError('${(d['error'] as JSString?)?.toDart}', (d['code'] as JSString?)?.toDart));
      }
    }).toJS;
    _w.onerror = ((JSObject ev) {
      final why = (ev['message'] as JSString?)?.toDart ?? 'the worker failed to load ($worker)';
      for (final c in _waiting.values) {
        c.completeError(NucleusError(why));
      }
      _waiting.clear();
    }).toJS;
    unawaited(
      call('init', [
        _object({'wasm': wasm?.toJS, 'pool': pool?.toJS}),
      ]).catchError((_) => null),
    );
  }

  Future<JSAny?> call(String op, List<JSAny?> args) {
    final id = _next++;
    final c = _waiting[id] = Completer<JSAny?>();
    _w.postMessage(_object({'id': id.toJS, 'op': op.toJS, 'args': args.toJS}));
    return c.future;
  }
}

final Map<String, _Engine> _engines = {};

_Engine _engine(String worker, String? wasm, String? pool) =>
    _engines.putIfAbsent('$worker|$wasm|$pool', () => _Engine(worker, wasm, pool));

/// A database in the page: in directory [path] of the page's storage
/// (OPFS), or for `":memory:"` in memory.  Each [connect] is a session
/// with the API a server's connection has.  There is no login.
class Database {
  final String path;
  final _Engine _e;
  int? _db;

  Database._(this.path, this._e, this._db);

  /// Opens it.  [worker] is the engine's worker script (default
  /// `nucleus/dist/worker.js`, where setup_web puts it), [wasm] the engine
  /// (default: `wasm/nucleus.wasm` beside the worker), [pool] the OPFS
  /// directory databases are kept in (default `.nucleus`).
  static Future<Database> open([
    String path = ':memory:',
    String options = '',
    String? worker,
    String? wasm,
    String? pool,
  ]) async {
    final e = _engine(worker ?? 'nucleus/dist/worker.js', wasm, pool);
    final db = await e.call('open', [path.toJS, options.toJS]);
    return Database._(path, e, (db as JSNumber).toDartInt);
  }

  /// [open] of a database kept encrypted, all that is written to the
  /// page's storage, under
  /// [encryptionKey] (32 bytes): a new database is made under it, an
  /// existing one opens with its own alone. The error's code says what is
  /// wrong with it: `28000` (one is needed: [open] says so too), `28P01`
  /// (another is), `55000` (the database is not encrypted). Keep the key:
  /// without it the data is lost. [libraryPath] is the worker's script.
  static Future<Database> openEncrypted(
    String path,
    Uint8List encryptionKey, {
    String options = '',
    String? libraryPath,
    String? wasm,
    String? pool,
  }) async {
    final e = _engine(libraryPath ?? 'nucleus/dist/worker.js', wasm, pool);
    final db = await e.call('openKey', [path.toJS, options.toJS, encryptionKey.toJS]);
    return Database._(path, e, (db as JSNumber).toDartInt);
  }

  bool get isOpen => _db != null;

  /// A new session, as [user] (who it runs as: there is no login).
  Future<Client> connect({
    String user = 'nucleus',
    String database = 'nucleus',
    String clientName = 'nucleus-dart',
  }) async {
    final db = _db;
    if (db == null) throw NucleusError('the database is closed', '08003');
    final x = (await _e.call('session', [db.toJS]) as JSNumber).toDartInt;
    final s = _Session(_e, x);
    try {
      return await Client.hello(s, ConnectOptions(user: user, database: database, clientName: clientName));
    } catch (_) {
      s.destroy();
      rethrow;
    }
  }

  /// Writes what the log holds to the data files and lets go of the log.
  /// (`CHECKPOINT`, on a session of its own.)
  Future<void> checkpoint() async {
    final c = await connect();
    try {
      await c.query('CHECKPOINT');
    } finally {
      await c.close();
    }
  }

  /// Closes it: a directory is checkpointed and free for others again.
  Future<void> close() async {
    final db = _db;
    _db = null;
    if (db != null) await _e.call('close', [db.toJS]);
  }
}

/// A session's bytes, as a socket carries them.
class _Session implements Transport {
  final _Engine _e;
  final int _x;
  final StreamController<Uint8List> _in = StreamController(sync: true);
  final List<Uint8List> _pending = [];
  Future<void> _flushing = Future.value();
  bool _scheduled = false;
  bool _ended = false;

  _Session(this._e, this._x);

  @override
  Stream<Uint8List> get input => _in.stream;

  @override
  bool get eager => true;

  @override
  void add(Uint8List bytes) {
    if (_ended) {
      _in.addError(NucleusError('the session has ended', '08006'));
      return;
    }
    _pending.add(bytes);
    if (!_scheduled) {
      _scheduled = true;
      scheduleMicrotask(() {
        _scheduled = false;
        _flush();
      });
    }
  }

  /// Sends what is pending, after what was sent before.
  Future<void> _flush() {
    if (_pending.isEmpty) return _flushing;
    final b = BytesBuilder(copy: false);
    for (final p in _pending) {
      b.add(p);
    }
    _pending.clear();
    final bytes = b.takeBytes();
    return _flushing = _flushing.then((_) async {
      try {
        final r = await _e.call('feed', [_x.toJS, bytes.toJS]) as JSObject;
        final reply = (r['reply'] as JSUint8Array).toDart;
        if (reply.isNotEmpty) _in.add(reply);
        if ((r['ended'] as JSBoolean).toDart) _finish();
      } catch (e) {
        _in.addError(e is NucleusError ? e : NucleusError('$e', '08006'));
        _finish();
      }
    });
  }

  void _finish() {
    if (_ended) return;
    _ended = true;
    unawaited(_e.call('end', [_x.toJS]).catchError((_) => null));
    unawaited(_in.close());
  }

  @override
  Future<void> flush() => _flush();

  @override
  Future<void> close() async {
    await _flush();
    _finish();
  }

  @override
  void destroy() {
    _pending.clear();
    unawaited(_flushing.then((_) => _finish()));
  }

  @override
  bool get encrypted => true;

  @override
  Uint8List? get peerCertificate => null;
}

/// A server over the page's WebSocket.
class _WebSocketTransport implements Transport {
  final _WebSocket _ws;
  final bool _secure;
  final StreamController<Uint8List> _in = StreamController(sync: true);

  _WebSocketTransport(this._ws, this._secure) {
    _ws.onmessage = ((JSObject ev) {
      final data = ev['data'];
      if (data.isA<JSArrayBuffer>()) _in.add((data as JSArrayBuffer).toDart.asUint8List());
    }).toJS;
    _ws.onclose = ((JSObject _) {
      if (!_in.isClosed) unawaited(_in.close());
    }).toJS;
  }

  @override
  Stream<Uint8List> get input => _in.stream;

  @override
  bool get eager => false;

  @override
  void add(Uint8List bytes) => _ws.send(bytes.toJS);

  @override
  Future<void> flush() async {}

  @override
  Future<void> close() async => _ws.close();

  @override
  void destroy() => _ws.close();

  @override
  bool get encrypted => _secure;

  @override
  Uint8List? get peerCertificate => null;
}

/// Connects to a server — from a page, over a WebSocket only
/// (`webSocket: 'wss://host:20039/ncp'`).
Future<Client> connect([ConnectOptions options = const ConnectOptions()]) async {
  options = withUrlLogin(options);
  final url = options.webSocket;
  if (url == null) {
    throw NucleusError('a page reaches a server over a WebSocket only: webSocket: wss://…/ncp', '08001');
  }
  Future<Transport> dial() => _openWebSocket(url, options.timeout);
  return Client.hello(await dial(), options, dial: dial);
}

Future<Transport> _openWebSocket(String url, Duration timeout) async {
  final ws = _WebSocket(url.toJS, ['ncp'.toJS].toJS)..binaryType = 'arraybuffer'.toJS;
  final opened = Completer<void>();
  ws.onopen = ((JSObject _) => opened.complete()).toJS;
  ws.onerror = ((JSObject _) {
    if (!opened.isCompleted) opened.completeError(NucleusError('cannot connect to $url', '08001'));
  }).toJS;
  await opened.future.timeout(
    timeout,
    onTimeout: () {
      ws.close();
      throw NucleusError('cannot connect to $url: timed out', '08001');
    },
  );
  return _WebSocketTransport(ws, url.startsWith('wss:'));
}

/// Connects by a connection string: `:memory:` or `file:name?cache=64MB` a
/// database in the page (opened for this connection, closed with it),
/// `ws://…/ncp` or `wss://…/ncp` a server.
/// [encryptionKey] is a database's here, as [Database.openEncrypted] takes
/// it, never in the string.
Future<Client> connectTo(
  String target, {
  ConnectOptions options = const ConnectOptions(),
  String? libraryPath,
  Uint8List? encryptionKey,
}) async {
  final t = parseTarget(target, options);
  if (t is FileTarget) {
    final db = encryptionKey == null
        ? await Database.open(t.path, t.options, libraryPath)
        : await Database.openEncrypted(t.path, encryptionKey, options: t.options, libraryPath: libraryPath);
    try {
      final c = await db.connect(user: options.user, database: options.database, clientName: options.clientName);
      c.onClose = db.close;
      return c;
    } catch (_) {
      await db.close();
      rethrow;
    }
  }
  if (encryptionKey != null) throw NucleusError('encryptionKey is for a database in this process', '22023');
  return connect(t as ConnectOptions);
}
