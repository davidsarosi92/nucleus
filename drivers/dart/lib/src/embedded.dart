// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// A database in this process: nucleus's embedded engine (nucleus PLAN.md
// §M14.23, its C API `nucleus_embedded.h`) through dart:ffi (§M14.36 DF2).
//
// A session speaks the protocol exactly as a socket carries it: nce_send
// hands it a request's bytes (it does not wait), nce_recv waits for its
// replies.  So each session has an isolate of its own blocked in nce_recv
// — never the caller's, so a Flutter UI does not stall — passing what
// arrives across as TransferableTypedData (moved, not copied).  Opening
// and closing a database, which may recover or checkpoint, run on another
// isolate too.
//
// The engine is the library the package's build hook bundles for the
// target (hook/build.dart, asset `package:nucleus_db/nucleus_embedded`),
// or a library file named by `libraryPath` or NUCLEUS_EMBEDDED_LIB.  The
// library is the engine's own (AGPL-3.0-only, nucleus's COPYRIGHT); this
// file only calls it.

@DefaultAsset('package:nucleus_db/nucleus_embedded')
library;

import 'dart:async';
import 'dart:convert';
import 'dart:ffi';
import 'dart:io';
import 'dart:isolate';
import 'dart:typed_data';

import 'client.dart';
import 'values.dart';

typedef _Version = Pointer<Uint8> Function();
typedef _OpenN = Pointer<Void> Function(Pointer<Uint8>, Pointer<Uint8>, Pointer<Pointer<Uint8>>);
typedef _ConnectN = Pointer<Void> Function(Pointer<Void>, Pointer<Pointer<Uint8>>);
typedef _SendN = Int32 Function(Pointer<Void>, Pointer<Uint8>, Size);
typedef _SendD = int Function(Pointer<Void>, Pointer<Uint8>, int);
typedef _RecvN = Int64 Function(Pointer<Void>, Pointer<Uint8>, Size, Int64);
typedef _RecvD = int Function(Pointer<Void>, Pointer<Uint8>, int, int);
typedef _EndN = Void Function(Pointer<Void>);
typedef _EndD = void Function(Pointer<Void>);
typedef _CloseN = Int32 Function(Pointer<Void>, Pointer<Pointer<Uint8>>);
typedef _CloseD = int Function(Pointer<Void>, Pointer<Pointer<Uint8>>);
typedef _FreeErrorN = Void Function(Pointer<Uint8>);
typedef _FreeErrorD = void Function(Pointer<Uint8>);
typedef _AllocN = Pointer<Uint8> Function(Size);
typedef _AllocD = Pointer<Uint8> Function(int);
typedef _DeallocN = Void Function(Pointer<Uint8>, Size);
typedef _DeallocD = void Function(Pointer<Uint8>, int);

@Native<_Version>(symbol: 'nce_version')
external Pointer<Uint8> _nceVersion();
@Native<_OpenN>(symbol: 'nce_open')
external Pointer<Void> _nceOpen(Pointer<Uint8> path, Pointer<Uint8> options, Pointer<Pointer<Uint8>> error);
@Native<_ConnectN>(symbol: 'nce_connect')
external Pointer<Void> _nceConnect(Pointer<Void> db, Pointer<Pointer<Uint8>> error);
@Native<_SendN>(symbol: 'nce_send')
external int _nceSend(Pointer<Void> c, Pointer<Uint8> buf, int len);
@Native<_RecvN>(symbol: 'nce_recv')
external int _nceRecv(Pointer<Void> c, Pointer<Uint8> buf, int cap, int timeoutMs);
@Native<_EndN>(symbol: 'nce_end')
external void _nceEnd(Pointer<Void> c);
@Native<_EndN>(symbol: 'nce_disconnect')
external void _nceDisconnect(Pointer<Void> c);
@Native<_CloseN>(symbol: 'nce_close')
external int _nceClose(Pointer<Void> db, Pointer<Pointer<Uint8>> error);
@Native<_FreeErrorN>(symbol: 'nce_free_error')
external void _nceFreeError(Pointer<Uint8> error);
@Native<_AllocN>(symbol: 'nce_alloc')
external Pointer<Uint8> _nceAlloc(int len);
@Native<_DeallocN>(symbol: 'nce_dealloc')
external void _nceDealloc(Pointer<Uint8> p, int len);

const _symbols = [
  'nce_version', 'nce_open', 'nce_connect', 'nce_send', 'nce_recv', 'nce_end', //
  'nce_disconnect', 'nce_close', 'nce_free_error', 'nce_alloc', 'nce_dealloc',
];

/// The engine's functions, by their addresses (which any isolate of the
/// process may use); with none given, as the bundled library declares them.
final class _Api {
  final List<int> addresses;
  final _Version version;
  final _OpenN open;
  final _ConnectN connect;
  final _SendD send;
  final _RecvD recv;
  final _EndD end;
  final _EndD disconnect;
  final _CloseD close;
  final _FreeErrorD freeError;
  final _AllocD alloc;
  final _DeallocD dealloc;

  factory _Api(List<int> addresses) => addresses.isEmpty ? _Api._bundled() : _Api._at(addresses);

  _Api._at(this.addresses)
    : version = Pointer<NativeFunction<_Version>>.fromAddress(addresses[0]).asFunction(),
      open = Pointer<NativeFunction<_OpenN>>.fromAddress(addresses[1]).asFunction(),
      connect = Pointer<NativeFunction<_ConnectN>>.fromAddress(addresses[2]).asFunction(),
      send = Pointer<NativeFunction<_SendN>>.fromAddress(addresses[3]).asFunction(),
      recv = Pointer<NativeFunction<_RecvN>>.fromAddress(addresses[4]).asFunction(),
      end = Pointer<NativeFunction<_EndN>>.fromAddress(addresses[5]).asFunction(),
      disconnect = Pointer<NativeFunction<_EndN>>.fromAddress(addresses[6]).asFunction(),
      close = Pointer<NativeFunction<_CloseN>>.fromAddress(addresses[7]).asFunction(),
      freeError = Pointer<NativeFunction<_FreeErrorN>>.fromAddress(addresses[8]).asFunction(),
      alloc = Pointer<NativeFunction<_AllocN>>.fromAddress(addresses[9]).asFunction(),
      dealloc = Pointer<NativeFunction<_DeallocN>>.fromAddress(addresses[10]).asFunction();

  /// The bundled library's functions, called by their declarations.
  _Api._bundled()
    : addresses = const [],
      version = _nceVersion,
      open = _nceOpen,
      connect = _nceConnect,
      send = _nceSend,
      recv = _nceRecv,
      end = _nceEnd,
      disconnect = _nceDisconnect,
      close = _nceClose,
      freeError = _nceFreeError,
      alloc = _nceAlloc,
      dealloc = _nceDealloc;

  /// [s] as a NUL-terminated C string of the engine's memory; [use] it, then
  /// freed.
  T withString<T>(String s, T Function(Pointer<Uint8>) use) {
    final b = utf8.encode(s);
    final p = alloc(b.length + 1);
    if (p == nullptr) throw NucleusError('out of memory', '53200');
    p.asTypedList(b.length + 1)
      ..setRange(0, b.length, b)
      ..[b.length] = 0;
    try {
      return use(p);
    } finally {
      dealloc(p, b.length + 1);
    }
  }

  /// [call] given a place for an error, and the error it set (freed).
  (T, String?) withError<T>(T Function(Pointer<Pointer<Uint8>>) call) {
    final slot = alloc(sizeOf<Pointer<Uint8>>()).cast<Pointer<Uint8>>();
    if (slot == nullptr) throw NucleusError('out of memory', '53200');
    slot.value = nullptr;
    try {
      final r = call(slot);
      final e = slot.value;
      if (e == nullptr) return (r, null);
      final text = cString(e);
      freeError(e);
      return (r, text);
    } finally {
      dealloc(slot.cast(), sizeOf<Pointer<Uint8>>());
    }
  }
}

String cString(Pointer<Uint8> p) {
  var n = 0;
  while (p[n] != 0) {
    n++;
  }
  return utf8.decode(p.asTypedList(n));
}

_Api? _api;
String? _apiFrom;

/// Where the bundled library's functions are: none where
/// `Native.addressOf` fails, as it does in a program compiled by
/// `dart build cli` (Dart 3.14); a call finds the library there.
List<int> _bundledAddresses() {
  try {
    return [
      Native.addressOf<NativeFunction<_Version>>(_nceVersion).address,
      Native.addressOf<NativeFunction<_OpenN>>(_nceOpen).address,
      Native.addressOf<NativeFunction<_ConnectN>>(_nceConnect).address,
      Native.addressOf<NativeFunction<_SendN>>(_nceSend).address,
      Native.addressOf<NativeFunction<_RecvN>>(_nceRecv).address,
      Native.addressOf<NativeFunction<_EndN>>(_nceEnd).address,
      Native.addressOf<NativeFunction<_EndN>>(_nceDisconnect).address,
      Native.addressOf<NativeFunction<_CloseN>>(_nceClose).address,
      Native.addressOf<NativeFunction<_FreeErrorN>>(_nceFreeError).address,
      Native.addressOf<NativeFunction<_AllocN>>(_nceAlloc).address,
      Native.addressOf<NativeFunction<_DeallocN>>(_nceDealloc).address,
    ];
  } on ArgumentError {
    _nceVersion(); // (Fails where there is no library.)
    return const [];
  }
}

/// The engine: the library at [path] (or NUCLEUS_EMBEDDED_LIB's), else the
/// one the build hook bundled.
_Api _load(String? path) {
  path ??= Platform.environment['NUCLEUS_EMBEDDED_LIB'];
  final from = path ?? 'package:nucleus_db/nucleus_embedded';
  final loaded = _api;
  if (loaded != null) {
    if (_apiFrom != from) throw NucleusError('the embedded engine is loaded from $_apiFrom already, not $from');
    return loaded;
  }
  List<int> addresses;
  try {
    if (path != null) {
      final lib = DynamicLibrary.open(path);
      addresses = [for (final s in _symbols) lib.lookup<Void>(s).address];
    } else {
      addresses = _bundledAddresses();
    }
  } catch (e) {
    throw NucleusError(
      'the embedded engine is not available ($from: $e): the package bundles it for the target '
      'when its release has one (hook/build.dart); or name a library with libraryPath or NUCLEUS_EMBEDDED_LIB',
    );
  }
  _apiFrom = from;
  return _api = _Api(addresses);
}

/// A database in this process — nucleus's embedded engine, no server: in
/// directory [path] (made if missing), or for `":memory:"` a new one in
/// memory, gone when closed.  Each [connect] is a session on it with the
/// API a server's connection has.  A directory this process has open
/// already is shared; another process's is refused.  There is no login:
/// the directory's file permissions guard it.
class Database {
  final String path;
  final _Api _e;
  int _db;
  final Set<_Session> _sessions = {};

  Database._(this.path, this._e, this._db);

  /// The engine's version.
  static String engineVersion({String? libraryPath}) => cString(_load(libraryPath).version());

  /// Opens it.  [options]: `"cache=64MB; sync=ordered|full; wal=minimal|full;
  /// history=1h; checkpoint=16MB; upgrade=auto|hold;
  /// upgrade-backup=on|off|DIR"`.  `checkpoint` is how much log is kept on
  /// disk before it is let go of: 16MB on Android and iOS unless given,
  /// 1GB elsewhere.
  /// [libraryPath] names the engine's library instead of the bundled one.
  static Future<Database> open([String path = ':memory:', String options = '', String? libraryPath]) async {
    final e = _load(libraryPath);
    final addresses = e.addresses;
    // Recovering a database's log may take a while: not on this isolate.
    final (db, error) = await Isolate.run(() {
      final e = _Api(addresses);
      final (p, error) = e.withError(
        (err) => e.withString(path, (cp) => e.withString(options, (co) => e.open(cp, co, err))),
      );
      return (p.address, error);
    });
    if (db == 0) throw NucleusError('cannot open $path: ${error ?? 'unknown error'}', '58000');
    return Database._(path, e, db);
  }

  bool get isOpen => _db != 0;

  /// A new session, as [user] (who it runs as: there is no login).
  Future<Client> connect({
    String user = 'nucleus',
    String database = 'nucleus',
    String clientName = 'nucleus-dart',
  }) async {
    final s = await _session();
    try {
      return await Client.hello(
        s,
        ConnectOptions(user: user, database: database, clientName: clientName),
        dial: _session,
      );
    } catch (_) {
      s.destroy();
      rethrow;
    }
  }

  Future<_Session> _session() async {
    if (_db == 0) throw NucleusError('the database is closed', '08003');
    final (c, error) = _e.withError((err) => _e.connect(Pointer.fromAddress(_db), err));
    if (c == nullptr) throw NucleusError('cannot start a session: ${error ?? 'unknown error'}', '08001');
    return _Session.start(_e, c, this);
  }

  /// Writes what the log holds to the data files and lets go of the log:
  /// for when an app goes to the background, where it may be killed
  /// rather than closed.  (`CHECKPOINT`, on a session of its own.)
  Future<void> checkpoint() async {
    final c = await connect();
    try {
      await c.query('CHECKPOINT');
    } finally {
      await c.close();
    }
  }

  /// Closes it: its sessions end (each after its statement), and a
  /// directory is checkpointed and free for others again.
  Future<void> close() async {
    final db = _db;
    if (db == 0) return;
    _db = 0;
    final addresses = _e.addresses;
    final error = await Isolate.run(() {
      final e = _Api(addresses);
      final (rc, error) = e.withError((err) => e.close(Pointer.fromAddress(db), err));
      return rc == 0 ? null : (error ?? 'unknown error');
    });
    // The sessions' readers saw their end; their connections are freed.
    for (final s in List.of(_sessions)) {
      await s._finished;
    }
    if (error != null) throw NucleusError('cannot close $path: $error', '58000');
  }
}

/// What a session's reader does: wait in nce_recv on its own isolate and
/// pass each chunk on; null at the end.
void _read((SendPort, List<int>, int) args) {
  final (port, addresses, conn) = args;
  final e = _Api(addresses);
  const cap = 256 << 10;
  final buf = e.alloc(cap);
  final c = Pointer<Void>.fromAddress(conn);
  try {
    if (buf == nullptr) return;
    for (;;) {
      final n = e.recv(c, buf, cap, -1);
      if (n <= 0) break;
      port.send(TransferableTypedData.fromList([buf.asTypedList(n)]));
    }
  } finally {
    if (buf != nullptr) e.dealloc(buf, cap);
    port.send(null);
  }
}

/// A session's bytes, as a socket carries them.
class _Session implements Transport {
  final _Api _e;
  final Pointer<Void> _c;
  final Database _db;
  final StreamController<Uint8List> _in = StreamController(sync: true);
  final ReceivePort _port = ReceivePort();
  final Completer<void> _done = Completer();
  Pointer<Uint8> _out = nullptr;
  int _outCap = 0;
  bool _ended = false;

  _Session._(this._e, this._c, this._db);

  static Future<_Session> start(_Api e, Pointer<Void> c, Database db) async {
    final s = _Session._(e, c, db);
    db._sessions.add(s);
    s._port.listen((m) {
      if (m == null) {
        s._port.close();
        // The reader has left nce_recv: the connection may be freed.
        e.disconnect(c);
        s._freeOut();
        db._sessions.remove(s);
        s._done.complete();
        s._in.close();
      } else {
        s._in.add((m as TransferableTypedData).materialize().asUint8List());
      }
    });
    try {
      await Isolate.spawn(_read, (s._port.sendPort, e.addresses, c.address), debugName: 'nucleus session');
    } catch (err) {
      s._port.close();
      e.disconnect(c);
      db._sessions.remove(s);
      s._done.complete();
      throw NucleusError('cannot start the session\'s reader: $err', '08001');
    }
    return s;
  }

  Future<void> get _finished => _done.future;

  void _freeOut() {
    if (_out != nullptr) _e.dealloc(_out, _outCap);
    _out = nullptr;
    _outCap = 0;
  }

  @override
  Stream<Uint8List> get input => _in.stream;

  @override
  void add(Uint8List bytes) {
    if (_ended || _done.isCompleted) {
      _in.addError(NucleusError('the session has ended', '08006'));
      return;
    }
    if (bytes.length > _outCap) {
      _freeOut();
      final cap = bytes.length < 64 << 10 ? 64 << 10 : bytes.length;
      final p = _e.alloc(cap);
      if (p == nullptr) throw NucleusError('out of memory', '53200');
      _out = p;
      _outCap = cap;
    }
    _out.asTypedList(bytes.length).setAll(0, bytes);
    if (_e.send(_c, _out, bytes.length) != 0) {
      _in.addError(NucleusError('the session has ended', '08006'));
    }
  }

  @override
  Future<void> flush() async {}

  @override
  Future<void> close() async {
    _end();
    await _done.future;
  }

  @override
  void destroy() => _end();

  void _end() {
    if (_ended || _done.isCompleted) return;
    _ended = true;
    _e.end(_c);
  }

  @override
  bool get encrypted => true;

  @override
  bool get eager => false;

  @override
  Uint8List? get peerCertificate => null;

  // (Unused: a Database closing ends its sessions itself.)
  Database get database => _db;
}
