// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The client: nucleus's protocol (ncp, nucleus DOCS.md section 10) over
// any byte pipe — a TCP or TLS socket, a Unix socket, a WebSocket, the
// embedded engine's session.  One request at a time on a connection; calls
// made meanwhile wait their turn.

import 'dart:async';
import 'dart:convert';
import 'dart:math';
import 'dart:typed_data';

import 'crypto.dart';
import 'values.dart';
import 'wire.dart';

/// The protocol version this driver speaks.
///
/// 2: registered types in their binary form; 3: smallint … cidr in theirs;
/// 4: SCRAM-SHA-256; 5: errors carry a hint; 6: results fetched in batches;
/// 7: columnar results and COPY's data; 8: a subject's key presented; 9:
/// requests on a collection's documents; 10: waiting on a stream; 12: the
/// server's role and commit tokens.
const protocolVersion = 17;

/// A server's role, from its Welcome.
const rolePrimary = 0;
const roleReplica = 1;

/// A primary taking no writes (no lease, stepped down; a witness).
const roleReadOnly = 2;

/// Rows a cursor asks the server for at a time.
const defaultFetch = 1000;

/// Bytes of statements a pipeline sends before it reads their replies.
const pipelineWindow = 32 << 10;

const defaultPort = 20035;

/// What a connection runs over.
abstract class Transport {
  /// The bytes as they arrive; done when the other side closes.
  Stream<Uint8List> get input;

  void add(Uint8List bytes);

  /// Resolves once what was added has been handed on (back pressure).
  Future<void> flush();

  /// Ends the connection after what was added.
  Future<void> close();

  /// Ends it at once.
  void destroy();

  /// A TLS connection's (a password may be sent to a directory over it).
  bool get encrypted => false;

  /// A session that cannot wait mid-statement (the page's engine): a
  /// COPY's data goes with its COPY, and a cursor's batches come without
  /// being asked for.
  bool get eager => false;

  /// A TLS connection's: the server's certificate (DER), for channel
  /// binding.
  Uint8List? get peerCertificate => null;
}

/// How to reach and log in to a server.
class ConnectOptions {
  /// A host name or address — or a path, the server's Unix socket.
  final String host;
  final int port;
  final String user;
  final String password;
  final String database;
  final String clientName;
  final Duration timeout;

  /// TLS, the server's certificate checked against the system's CAs — or
  /// against [tlsCa]'s (a PEM file; giving it implies TLS).
  final bool tls;
  final String? tlsCa;

  /// `false`: encrypt without checking the certificate.
  final bool tlsVerify;

  /// A client certificate and its key (PEM files): one naming the user
  /// logs it in without a password.
  final String? tlsCert;
  final String? tlsKey;

  /// An OpenID Connect identity token to log in with instead of the
  /// password.
  final String? token;

  /// A server reached over WebSocket: `ws://host:20039/ncp` or `wss://…`.
  final String? webSocket;

  const ConnectOptions({
    this.host = '127.0.0.1',
    this.port = defaultPort,
    this.user = 'nucleus',
    this.password = 'nucleus',
    this.database = 'nucleus',
    this.clientName = 'nucleus-dart',
    this.timeout = const Duration(seconds: 10),
    this.tls = false,
    this.tlsCa,
    this.tlsVerify = true,
    this.tlsCert,
    this.tlsKey,
    this.token,
    this.webSocket,
  });

  bool get secure => tls || tlsCa != null;

  ConnectOptions copyWith({
    String? host,
    int? port,
    String? user,
    String? password,
    String? database,
    bool? tls,
    String? tlsCa,
    bool? tlsVerify,
    String? tlsCert,
    String? tlsKey,
    String? token,
    String? webSocket,
  }) => ConnectOptions(
    host: host ?? this.host,
    port: port ?? this.port,
    user: user ?? this.user,
    password: password ?? this.password,
    database: database ?? this.database,
    clientName: clientName,
    timeout: timeout,
    tls: tls ?? this.tls,
    tlsCa: tlsCa ?? this.tlsCa,
    tlsVerify: tlsVerify ?? this.tlsVerify,
    tlsCert: tlsCert ?? this.tlsCert,
    tlsKey: tlsKey ?? this.tlsKey,
    token: token ?? this.token,
    webSocket: webSocket ?? this.webSocket,
  );
}

/// The transaction status after the last request.
enum TransactionStatus { idle, inTransaction, failed }

class _Message {
  final String kind;
  final Uint8List body;
  _Message(this.kind, this.body);
}

/// Statements a pipeline runs: SQL and its parameters.
class Statement {
  final String sql;
  final List<Object?> params;
  const Statement(this.sql, [this.params = const []]);
}

/// Cancels one statement: given to [Client.query] or [Client.queryAll],
/// [cancel] stops that one and no other of the connection's, whenever it
/// comes — not sent yet, it is not sent; running, the server is asked,
/// over a connection of its own, to stop it (protocol version 17); ended,
/// nothing.  A cancelled statement throws `57014`, and the connection goes
/// on.  A database in this process and an older server cannot stop one that
/// runs: it goes to its end.
class CancelToken {
  bool _asked = false;
  bool _done = false;
  Future<bool> Function()? _stop;

  /// Whether [cancel] was called.
  bool get isCancelled => _asked;

  /// Cancels the statement: whether it was still to be answered.
  Future<bool> cancel() async {
    if (_done) return false;
    _asked = true;
    final stop = _stop;
    return stop == null ? true : stop();
  }
}

NucleusError _cancelled() => NucleusError('canceling statement due to user request', '57014');

int _subscriptions = 0;
final _random = Random.secure();

/// A connection to a nucleus server, or to a database in this process.
class Client {
  Transport _t;
  late StreamSubscription<Uint8List> _in;
  final List<Uint8List> _chunks = [];
  int _received = 0;
  Completer<void>? _arrived;
  NucleusError? _closed;
  Future<void> _queue = Future.value();

  /// Whether a statement may wait here (`CHANGES … WAIT`, a stream's
  /// wait) without holding up the database: false for a database in a
  /// page, where the engine runs one statement at a time to its end — a
  /// wait there holds every session up for its whole timeout, so poll with
  /// a timeout of 0.
  bool get canWait => !_t.eager;

  /// The transaction status after the last request.
  TransactionStatus status = TransactionStatus.idle;

  /// Whether the connection is gone (closed, or broken: its next request
  /// fails).
  bool get isClosed => _closed != null;

  /// The server's version and this session's id.
  String serverVersion = '';
  int sessionId = 0;

  /// A second connection to its server (null: none can be made).
  Future<Transport> Function()? _dial;

  /// The session's secret, for a cancellation (protocol version 17).
  Uint8List? _secret;

  /// `Q`, `O`, `w` and `k` messages sent, as the server counts them.
  int _requests = 0;

  /// The protocol version agreed with the server.
  int version = protocolVersion;

  /// The server's role ([rolePrimary], …).
  int? role;

  /// The newest commit token a reply brought.
  BigInt lastCommit = BigInt.zero;

  /// A cursor the server is still sending.
  Cursor? _active;

  /// Called when the connection closes (a database it opened closed too).
  Future<void> Function()? onClose;

  Client._(this._t) {
    _attach();
  }

  void _attach() {
    _in = _t.input.listen(
      (chunk) {
        _chunks.add(chunk);
        _received += chunk.length;
        _wake();
      },
      onError: (Object e) {
        _closed ??= e is NucleusError ? e : NucleusError('$e', '08006');
        _wake();
      },
      onDone: () {
        _closed ??= NucleusError('the server closed the connection', '08006');
        _wake();
      },
      cancelOnError: true,
    );
  }

  void _wake() {
    final c = _arrived;
    _arrived = null;
    c?.complete();
  }

  /// Says Hello over [transport] (a connection already made) and logs in.
  /// [dial] makes another connection to the same server, to cancel a
  /// statement ([CancelToken]).
  static Future<Client> hello(Transport transport, ConnectOptions options, {Future<Transport> Function()? dial}) async {
    final c = Client._(transport).._dial = dial;
    try {
      await c._hello(options);
      return c;
    } catch (_) {
      transport.destroy();
      rethrow;
    }
  }

  Future<void> _hello(ConnectOptions options) async {
    final w = Writer()
      ..u16(protocolVersion)
      ..str(options.user)
      ..str(options.database)
      ..str('')
      ..str(options.clientName);
    _send('H', w.bytes());
    _Scram? scram;
    var proven = false;
    for (;;) {
      final m = await _read();
      final r = Reader(m.body);
      switch (m.kind) {
        case 'A':
          final msg = r.str();
          final offered = msg.split(' ');
          String? reply;
          if (scram == null && options.token != null) {
            // OAUTHBEARER's initial response (RFC 7628).
            if (!offered.contains('OAUTHBEARER')) throw NucleusError('the server does not take bearer tokens');
            _send('a', (Writer()..str('n,,\u0001auth=Bearer ${options.token}\u0001\u0001')).bytes());
            continue;
          }
          if (scram == null && offered.contains('PLAIN') && !offered.contains('SCRAM-SHA-256')) {
            // A directory checks this role's password: the password itself
            // (RFC 4616), never without TLS.
            if (!_t.encrypted) throw NucleusError('the server asks for the password itself, which needs TLS');
            _send('a', (Writer()..str('\u0000${options.user}\u0000${options.password}')).bytes());
            continue;
          }
          if (scram == null) {
            if (!offered.contains('SCRAM-SHA-256')) throw NucleusError('unsupported authentication $msg');
            final cert = _t.encrypted ? _t.peerCertificate : null;
            scram = _Scram(
              options.password,
              cert == null ? null : serverEndPoint(cert),
              offered.contains('SCRAM-SHA-256-PLUS'),
            );
            reply = scram.first();
          } else if (msg.startsWith('v=')) {
            scram.verify(msg);
            proven = true;
          } else {
            reply = scram.respond(msg);
          }
          if (reply != null) _send('a', (Writer()..str(reply)).bytes());
        case 'W':
          // A server that asked for the password proves it knows it, or it
          // is another's (RFC 5802 §5).
          if (scram != null && !proven) throw NucleusError('the server could not prove it knows the password');
          version = r.u16();
          serverVersion = r.str();
          sessionId = r.u32();
          if (version >= 12) role = r.u8();
          // (Not `sublist`: compiled to WebAssembly by Dart 3.10 it cuts
          // the end off a view of bytes that came from JavaScript.)
          if (version >= 17) _secret = Uint8List.fromList(Uint8List.sublistView(m.body, m.body.length - 16));
        case 'R':
          _setStatus(m.body);
          return;
        case 'E':
          throw r.serverError();
        default:
          throw NucleusError('unexpected message ${m.kind}');
      }
    }
  }

  void _send(String kind, List<int> body) {
    if (const {'Q', 'O', 'w', 'k'}.contains(kind)) _requests++;
    _t.add(frame(kind, body));
  }

  /// Asks the server, over a connection of its own, to stop this session's
  /// request [n] alone: whether it was still to be answered.
  Future<bool> _cancelRequest(int n) async {
    final dial = _dial, secret = _secret;
    if (dial == null || secret == null) return false;
    final c = Client._(await dial());
    try {
      final w = Writer()
        ..u16(protocolVersion)
        ..u32(sessionId)
        ..raw(secret)
        ..i64(n);
      c._send('q', w.bytes());
      final m = await c._read().timeout(
        const Duration(seconds: 10),
        onTimeout: () {
          throw NucleusError('the cancellation was not answered', '08006');
        },
      );
      final r = Reader(m.body);
      if (m.kind == 'E') throw r.serverError();
      r.str();
      return r.u64Big() != BigInt.zero;
    } finally {
      c._t.destroy();
    }
  }

  /// The next whole frame.
  Future<_Message> _read() async {
    for (;;) {
      if (_received >= 5) {
        final n = _head(5).buffer.asByteData(_chunks[0].offsetInBytes, 5).getUint32(1, Endian.little);
        if (_received >= 5 + n) {
          final b = _head(5 + n);
          final m = _Message(String.fromCharCode(b[0]), Uint8List.sublistView(b, 5, 5 + n));
          if (b.length == 5 + n) {
            _chunks.removeAt(0);
          } else {
            _chunks[0] = Uint8List.sublistView(b, 5 + n);
          }
          _received -= 5 + n;
          return m;
        }
      }
      final closed = _closed;
      if (closed != null) throw closed;
      final c = _arrived = Completer<void>();
      await c.future;
    }
  }

  /// The first chunk holding at least [n] bytes (the chunks joined if they
  /// must be: joining only then keeps a large frame from being copied over
  /// and over).
  Uint8List _head(int n) {
    if (_chunks[0].length < n) {
      final all = Uint8List(_received);
      var at = 0;
      for (final c in _chunks) {
        all.setRange(at, at + c.length, c);
        at += c.length;
      }
      _chunks
        ..clear()
        ..add(all);
    }
    return _chunks[0];
  }

  void _setStatus(Uint8List body) {
    status = switch (body[0]) {
      1 => TransactionStatus.inTransaction,
      2 => TransactionStatus.failed,
      _ => TransactionStatus.idle,
    };
    if (body.length >= 9) {
      final t = (Reader(body)..at = 1).u64Big();
      if (t > lastCommit) lastCommit = t;
    }
  }

  /// [run] after every request before it: one at a time.
  Future<T> _serial<T>(Future<T> Function() run) {
    final active = _active;
    final next = _queue.then((_) async {
      if (active != null && !active._ended) await active._stop();
      return run();
    });
    _queue = next.then((_) {}, onError: (_) {});
    return next;
  }

  /// Runs [sql] (one statement or several: the last one's result).
  /// [cancel] cancels it: see [CancelToken].
  Future<Result> query(String sql, [List<Object?> params = const [], CancelToken? cancel]) async {
    final all = await queryAll(sql, params, cancel);
    return all.isEmpty ? Result.empty : all.last;
  }

  /// Runs [sql]; the result of each statement.  A failing statement throws
  /// its error.  [cancel] cancels it: see [CancelToken].
  Future<List<Result>> queryAll(String sql, [List<Object?> params = const [], CancelToken? cancel]) =>
      _serial(() async {
        // Cancelled while it waited its turn: not sent.
        if (cancel != null && cancel._asked) throw _cancelled();
        _sendQuery(sql, params, 0, 0);
        final n = _requests;
        cancel?._stop = () => _cancelRequest(n);
        try {
          final (results, error) = await _replies();
          if (error != null) throw error;
          return results;
        } finally {
          cancel?._done = true;
        }
      });

  /// Runs [sql]'s statements with every value as its text (the server's
  /// rendering): the results of those that ran and the error that stopped
  /// them.
  Future<(List<Result>, NucleusError?)> queryText(String sql) => _serial(() async {
    _sendQuery(sql, const [], 1, 0);
    return _replies();
  });

  /// Runs each of [statements], sent without waiting for the replies before
  /// (pipelined): in each one's place its Result or its NucleusError (not
  /// thrown).  Each runs as if sent alone.
  Future<List<Object>> pipeline(List<Statement> statements) => _serial(() async {
    final out = <Object>[];
    var at = 0;
    while (at < statements.length) {
      var size = 0;
      var end = at;
      final window = BytesBuilder(copy: false);
      while (end < statements.length) {
        final s = statements[end];
        final m = frame('Q', _queryBody(s.sql, s.params, 0, 0));
        if (end > at && size + m.length > pipelineWindow) break;
        window.add(m);
        size += m.length;
        end++;
      }
      _requests += end - at;
      _t.add(window.takeBytes());
      for (; at < end; at++) {
        final (results, error) = await _replies();
        out.add(error ?? (results.isEmpty ? Result.empty : results.last));
      }
    }
    return out;
  });

  /// Runs [sql] once for each of [rows] (its parameters), pipelined, all or
  /// none: outside a transaction block in one of its own.  The rows
  /// affected, all told; the first failure throws.
  Future<int> executeMany(String sql, List<List<Object?>> rows) async {
    if (rows.isEmpty) return 0;
    final own = status == TransactionStatus.idle;
    final statements = [
      if (own) const Statement('BEGIN'),
      for (final r in rows) Statement(sql, r),
      if (own) const Statement('COMMIT'),
    ];
    var count = 0;
    for (final r in await pipeline(statements)) {
      if (r is NucleusError) throw r;
      count += (r as Result).count;
    }
    return count;
  }

  void _sendQuery(String sql, List<Object?> params, int format, int fetch) =>
      _send('Q', _queryBody(sql, params, format, fetch));

  Uint8List _queryBody(String sql, List<Object?> params, int format, int fetch) {
    final w = Writer()
      ..str(sql)
      ..u8(format);
    if (version >= 6) w.u32(fetch);
    w.u16(params.length);
    for (final p in params) {
      w.value(p);
    }
    return w.bytes();
  }

  /// The replies to one request, up to its `R`.
  Future<(List<Result>, NucleusError?)> _replies() async {
    final results = <Result>[];
    NucleusError? error;
    List<ResultColumn>? columns;
    var rows = <ResultRow>[];
    for (;;) {
      final m = await _read();
      final r = Reader(m.body);
      switch (m.kind) {
        case 'C':
          columns = readColumns(r);
          rows = [];
        case 'D':
          final cs = columns ?? const <ResultColumn>[];
          rows.add(ResultRow(cs, [for (var i = 0; i < cs.length; i++) r.value()]));
        case 'K':
          final command = r.str();
          final count = r.u64();
          results.add(Result(columns ?? const [], columns == null ? const [] : rows, command, count));
          columns = null;
          rows = [];
        case 'E':
          error = r.serverError();
        case 'I':
          // A COPY wants data this call has none of.
          _refuseCopy();
        case 'R':
          _setStatus(m.body);
          return (results, error);
        default:
          throw NucleusError('unexpected message ${m.kind}');
      }
    }
  }

  void _refuseCopy() =>
      _send('f', (Writer()..str('this call sends no data: use Client.copy for COPY FROM STDIN')).bytes());

  /// Runs one statement and returns a [Cursor] over its rows, read as they
  /// arrive: the server sends [fetch] rows, then waits until they are
  /// read.  Closing it early stops the statement.
  Future<Cursor> cursor(String sql, [List<Object?> params = const [], int fetch = defaultFetch]) {
    final c = Cursor._(this, version >= 6 ? fetch : 0);
    return _serial(() async {
      await c._start(sql, params);
      if (!c._ended) _active = c;
      return c;
    });
  }

  /// Runs `COPY … FROM STDIN` ([sql]) with [data] — a String, bytes, or a
  /// Stream of byte chunks — in the text or CSV format the statement
  /// names; the rows stored.  One statement: a bad row stores nothing.
  Future<int> copy(String sql, Object data) => _serial(() async {
    if (version < 7) throw NucleusError('COPY FROM STDIN needs protocol version 7');
    Object? failure;
    if (_t.eager) {
      // Gathered first, sent with the COPY in one write.
      _requests++;
      final all = BytesBuilder(copy: false)..add(frame('Q', _queryBody(sql, const [], 0, 0)));
      if (data is String) {
        all.add(frame('d', utf8.encode(data)));
      } else if (data is List<int>) {
        all.add(frame('d', data));
      } else if (data is Stream<List<int>>) {
        await for (final chunk in data) {
          if (chunk.isNotEmpty) all.add(frame('d', chunk));
        }
      } else {
        throw NucleusError('COPY data is a String, bytes or a Stream of bytes');
      }
      all.add(frame('e', const []));
      _t.add(all.takeBytes());
    } else {
      _sendQuery(sql, const [], 0, 0);
    }
    _Message? first = await _read();
    if (_t.eager && first.kind == 'I') {
      first = null;
    } else if (first.kind == 'I') {
      first = null;
      try {
        if (data is String) {
          _send('d', utf8.encode(data));
        } else if (data is List<int>) {
          _send('d', data);
        } else if (data is Stream<List<int>>) {
          await for (final chunk in data) {
            if (chunk.isNotEmpty) {
              _send('d', chunk);
              await _t.flush();
            }
          }
        } else {
          throw NucleusError('COPY data is a String, bytes or a Stream of bytes');
        }
        _send('e', const []);
      } catch (e) {
        failure = e;
        _send('f', (Writer()..str('the client could not send its data: $e')).bytes());
      }
    }
    var count = 0;
    NucleusError? error;
    for (;;) {
      final m = first ?? await _read();
      first = null;
      final r = Reader(m.body);
      switch (m.kind) {
        case 'K':
          r.str();
          count = r.u64();
        case 'E':
          error = r.serverError();
        case 'R':
          _setStatus(m.body);
          if (failure != null) throw failure;
          if (error != null) throw error;
          return count;
        case 'C' || 'D':
          break;
        default:
          throw NucleusError('unexpected message ${m.kind}');
      }
    }
  });

  /// A request of its own and its replies (an error thrown).
  Future<Result> _request(String kind, List<int> body) => _serial(() async {
    _send(kind, body);
    final (results, error) = await _replies();
    if (error != null) throw error;
    return results.isEmpty ? Result.empty : results.last;
  });

  void _need(int v, String what) {
    if (version < v) {
      throw NucleusError('the server speaks version $version of the protocol; $what needs $v', '0A000');
    }
  }

  /// Presents [secret] — 32 bytes only the user has — for [subject]: this
  /// session then reads and writes the subject's sealed rows whose key its
  /// user holds (nucleus DOCS.md §8.40).  28000 when it does not open it.
  Future<void> presentSubjectKey(String subject, List<int> secret) => _subjectKey(0, subject, secret);

  /// Gives [subject]'s key into its user's keeping, wrapped under [secret]
  /// (an administrator's call).
  Future<void> holdSubjectKey(String subject, List<int> secret) => _subjectKey(1, subject, secret);

  Future<void> _subjectKey(int action, String subject, List<int> secret) async {
    if (secret.length != 32) throw NucleusError("a subject's secret is 32 bytes");
    _need(8, 'subject keys');
    await _request(
      'k',
      (Writer()
            ..u8(action)
            ..str(subject)
            ..blob(secret))
          .bytes(),
    );
  }

  /// Waits until stream [stream] has an entry after [after], or [timeoutMs]
  /// has passed — the server waiting without holding a transaction.  The
  /// stream's newest `seq`.
  Future<int> waitStream(String stream, int after, int timeoutMs) async {
    _need(10, 'waiting on a stream');
    final r = await _request(
      'w',
      (Writer()
            ..str(stream)
            ..i64(after)
            ..u32(timeoutMs))
          .bytes(),
    );
    return _int(r.rows[0][0]);
  }

  /// A document request (`O`, protocol 9) and its result.
  Future<Result> _document(
    int op,
    String name, {
    Object? filter,
    Object? body,
    Object? sort,
    int skip = 0,
    int limit = 0,
    bool many = false,
    bool upsert = false,
  }) async {
    _need(9, 'document requests');
    return _request(
      'O',
      (Writer()
            ..u8(op)
            ..u8((many ? 1 : 0) | (upsert ? 2 : 0))
            ..str(name)
            ..str(_documentText(filter))
            ..str(_documentText(body))
            ..str(_documentText(sort))
            ..i64(skip)
            ..i64(limit))
          .bytes(),
    );
  }

  /// A collection's documents (`CREATE COLLECTION`): MongoDB's requests,
  /// each one message, in this connection's transaction.
  Collection collection(String name) => Collection._(this, name);

  /// A stream's entries (`CREATE STREAM`).
  StreamOf streamOf(String name) => StreamOf._(this, name);

  /// A task queue's tasks (`CREATE QUEUE`).
  QueueOf queueOf(String name) => QueueOf._(this, name);

  /// Subscribes to a query (`SUBSCRIBE`, nucleus DOCS.md §8.47): its result
  /// now, kept by [Subscription.changes] as commits change it.
  Future<Subscription> subscribe(String sql, [List<Object?> params = const []]) async {
    final name = 'nc_live_${++_subscriptions}_${_random.nextInt(1 << 30)}';
    final r = await query('SUBSCRIBE $name AS $sql', params);
    final s = Subscription._(this, name, r.columns.sublist(2));
    s._apply(r.rows);
    return s;
  }

  /// One round of sync (nucleus DOCS.md §8.48), this client the device and
  /// [server] the server.  With [waitMs], a server with nothing to send
  /// waits up to that long for a change.
  ///
  /// A large shape's first copy comes in parts: then this is as many
  /// exchanges as it takes, each part kept as it comes.
  Future<void> sync(Client server, {int? waitMs}) async {
    var ask = waitMs == null ? 'SYNC REQUEST' : 'SYNC REQUEST WAIT ${max(0, waitMs)}';
    while (true) {
      final request = await _textValue(ask);
      final answer = await server._textValue(r'SYNC $1', [request]);
      final r = await query(r'SYNC APPLY $1', [answer]);
      if (r.command != 'SYNC APPLY MORE') return;
      ask = 'SYNC REQUEST';
    }
  }

  /// Rounds of [sync] until this device has nothing left to send (at most
  /// [rounds]); whether it got there.
  Future<bool> syncSettle(Client server, {int rounds = 10}) async {
    for (var i = 0; i < rounds; i++) {
      await sync(server);
      if (await syncPending() == 0) return true;
    }
    return false;
  }

  /// This device's writes not yet answered by the server.
  Future<int> syncPending() async => _int((await query('SELECT count(*)::int FROM nc_catalog.sync_outbox')).rows[0][0]);

  Future<String> _textValue(String sql, [List<Object?> params = const []]) => _serial(() async {
    _sendQuery(sql, params, 1, 0);
    final (results, error) = await _replies();
    if (error != null) throw error;
    final v = results.isEmpty || results.last.rows.isEmpty ? null : results.last.rows[0][0];
    if (v is! String) throw NucleusError('$sql: no text');
    return v;
  });

  /// Keeps a memory in a memory store for [subject] (`REMEMBER`): its id
  /// and what was done — `inserted`, `merged` or `replaced`.
  Future<({String id, String action})> remember(
    String store,
    String subject,
    String content, {
    String? kind,
    double? confidence,
    Object? expires,
    String? source,
    String? replaces,
  }) async {
    final params = <Object?>[content, subject];
    String param(Object? v, [String? cast]) {
      params.add(v);
      return cast == null ? '\$${params.length}' : 'CAST(\$${params.length} AS $cast)';
    }

    var sql = 'REMEMBER \$1 FOR \$2 IN ${ident(store)}';
    if (kind != null) sql += ' AS ${param(kind)}';
    if (confidence != null) sql += ' CONFIDENCE ${param(confidence, 'real')}';
    if (expires is DateTime) {
      sql += ' EXPIRES ${param(expires)}';
    } else if (expires != null) {
      sql += ' EXPIRES now() + ${param(expires, 'interval')}';
    }
    if (source != null) sql += ' SOURCE ${param(source)}';
    if (replaces != null) sql += ' REPLACING ${param(replaces, 'text')}';
    final row = (await query(sql, params)).rows[0];
    return (id: '${row[0]}', action: '${row[1]}');
  }

  /// The subject's current memories most relevant to [text], best first.
  Future<List<Map<String, Object?>>> recall(String store, String subject, String text, {int k = 10}) async =>
      (await query("SELECT * FROM recall('${store.replaceAll("'", "''")}', \$1, \$2, \$3)", [
        subject,
        text,
        k,
      ])).records();

  /// Deletes the memory [id]; whether there was one.
  Future<bool> forget(String store, String id) async =>
      (await query('DELETE FROM ${ident(store)} WHERE id = CAST(CAST(\$1 AS text) AS uuid)', [id])).count > 0;

  /// Erases every row of [subject] (`FORGET SUBJECT`): the erasure's number,
  /// the rows deleted, whether the scrub ran through, the places a value
  /// was still found in (0 the proof; null: not searched).
  Future<({int erasure, int rows, bool scrubbed, int? found})> forgetSubject(Object subject) async {
    final r = (await query(r'FORGET SUBJECT CAST($1 AS text)', ['$subject'])).rows[0];
    return (erasure: _int(r[0]), rows: _int(r[1]), scrubbed: r[2] == true, found: r[3] == null ? null : _int(r[3]));
  }

  /// Waits until this server's snapshot has commit [token], at most
  /// [timeoutMs]: whether it does.
  Future<bool> waitCommit(BigInt token, int timeoutMs) async =>
      (await query(r'SELECT nc_wait_commit($1, $2)', [token, timeoutMs])).rows[0][0] == true;

  /// BEGIN, [work], then COMMIT — or ROLLBACK if it throws.
  Future<T> transaction<T>(Future<T> Function(Client db) work) async {
    await query('BEGIN');
    try {
      final v = await work(this);
      await query(status == TransactionStatus.failed ? 'ROLLBACK' : 'COMMIT');
      return v;
    } catch (_) {
      await query('ROLLBACK');
      rethrow;
    }
  }

  /// Says Bye and closes (and the database it opened, if it did).
  Future<void> close() async {
    try {
      await _queue;
      final a = _active;
      if (a != null && !a._ended) await a._stop();
      if (_closed == null) {
        _send('X', const []);
        await _t.close();
      }
    } catch (_) {
      _t.destroy();
    }
    await _in.cancel();
    final done = onClose;
    onClose = null;
    await done?.call();
  }
}

int _int(Object? v) => v is int
    ? v
    : v is BigInt
    ? v.toInt()
    : int.parse('$v');

/// A name as SQL takes it: as it is when plain, else quoted.
String ident(String name, {bool dotted = false}) {
  if (dotted && name.contains('.') && !name.contains('"')) return name.split('.').map(ident).join('.');
  return RegExp(r'^[a-z_][a-z0-9_]*$').hasMatch(name) ? name : '"${name.replaceAll('"', '""')}"';
}

/// A filter, document, update, projection or sort as JSON text: a String as
/// it is, null empty, anything else jsonEncode'd.
String _documentText(Object? part) => part == null
    ? ''
    : part is String
    ? part
    : part is Json
    ? part.text
    : Json(part).text;

/// One statement's rows as they arrive ([Client.cursor]).
class Cursor {
  final Client _c;
  final int _fetch;
  List<ResultColumn> columns = const [];

  /// `SELECT`, …, and the rows sent, once the statement has ended.
  String? command;
  int? count;
  bool _ended = false;

  /// Stopped by another statement on the connection (or its close) before
  /// its last row: read after that, an error.
  bool _stopped = false;
  NucleusError? _error;

  Cursor._(this._c, this._fetch);

  Future<void> _start(String sql, List<Object?> params) async {
    _c._sendQuery(sql, params, 0, _fetch);
    for (;;) {
      final m = await _c._read();
      final r = Reader(m.body);
      switch (m.kind) {
        case 'C':
          columns = readColumns(r);
          return;
        case 'K':
          command = r.str();
          count = r.u64();
        case 'E':
          _error = r.serverError();
        case 'I':
          _c._refuseCopy();
        case 'R':
          _end(m.body);
          final e = _error;
          _error = null;
          if (e != null) throw e;
          return;
        default:
          throw NucleusError('unexpected message ${m.kind}');
      }
    }
  }

  void _end(Uint8List body) {
    _c._setStatus(body);
    _ended = true;
    if (identical(_c._active, this)) _c._active = null;
  }

  /// The next row; null after the last.  Stopped by another statement on
  /// its connection, it throws: not an end that looks like its last row.
  Future<ResultRow?> next() async {
    if (_stopped) {
      throw NucleusError(
        'this cursor was stopped: another statement ran on its connection '
        '(read a cursor to its end before running another)',
      );
    }
    while (!_ended) {
      final m = await _c._read();
      final r = Reader(m.body);
      switch (m.kind) {
        case 'D':
          return ResultRow(columns, [for (var i = 0; i < columns.length; i++) r.value()]);
        case 'S':
          // The batch is read: the next.
          _c._send('F', (Writer()..u32(_fetch)).bytes());
        case 'K':
          command = r.str();
          count = r.u64();
        case 'E':
          _error = r.serverError();
        case 'R':
          _end(m.body);
          final e = _error;
          _error = null;
          if (e != null) throw e;
        case 'C':
          throw NucleusError('a cursor runs one statement; this query holds several');
        default:
          throw NucleusError('unexpected message ${m.kind}');
      }
    }
    return null;
  }

  /// Every row left.
  Future<List<ResultRow>> all() async {
    final out = <ResultRow>[];
    for (ResultRow? r; (r = await next()) != null;) {
      out.add(r!);
    }
    return out;
  }

  /// The rows as a Stream.
  Stream<ResultRow> stream() async* {
    for (ResultRow? r; (r = await next()) != null;) {
      yield r!;
    }
  }

  /// Stops reading: the server is told to send no more, and what it
  /// already sent is skipped.
  Future<void> close() => _drain();

  Future<void> _stop() {
    if (!_ended) _stopped = true;
    return _drain();
  }

  Future<void> _drain() async {
    while (!_ended) {
      final m = await _c._read();
      final r = Reader(m.body);
      if (m.kind == 'S') {
        _c._send('c', const []);
      } else if (m.kind == 'K') {
        command = r.str();
        count = r.u64();
      } else if (m.kind == 'R') {
        _end(m.body);
      }
    }
  }
}

/// One row's change in a live query's batch: [diff] copies of [row] came
/// (+n) or went (-n); an update is a -1 and a +1.  [at] is the commit
/// that made it (a batch may hold several).
class Change {
  final int diff;
  final List<Object?> row;
  final int at;
  const Change(this.diff, this.row, [this.at = 0]);

  @override
  String toString() => '$diff $row';
}

bool _same(Object? a, Object? b) {
  if (a == b) return true;
  if (a is List && b is List) {
    if (a.length != b.length) return false;
    for (var i = 0; i < a.length; i++) {
      if (!_same(a[i], b[i])) return false;
    }
    return true;
  }
  if (a is Map && b is Map) {
    if (a.length != b.length) return false;
    for (final k in a.keys) {
      if (!b.containsKey(k) || !_same(a[k], b[k])) return false;
    }
    return true;
  }
  return false;
}

/// A live query ([Client.subscribe]): [rows] its result as of the last
/// batch; [changes] the next batch, applied; [close].
class Subscription {
  final Client client;

  /// Its name in the session (`CHANGES` and `UNSUBSCRIBE` take it).
  final String name;
  final List<ResultColumn> columns;

  /// The result as of the last batch.
  final List<List<Object?>> rows = [];

  /// The commit the last batch was read at.
  int at = 0;

  Subscription._(this.client, this.name, this.columns);

  /// The next batch (`CHANGES … WAIT`), applied to [rows]: waiting up to
  /// [timeoutMs] for a commit that changes the result; empty when none
  /// came in time.
  Future<List<Change>> changes({int timeoutMs = 0}) async =>
      _apply((await client.query('CHANGES $name WAIT \$1', [timeoutMs])).rows);

  /// [rows] as maps by column name.
  List<Map<String, Object?>> records() => [
    for (final r in rows) {for (var i = 0; i < columns.length; i++) columns[i].name: r[i]},
  ];

  /// Ends it (`UNSUBSCRIBE`).
  Future<void> close() => client.query('UNSUBSCRIBE $name');

  List<Change> _apply(List<ResultRow> batch) {
    final out = <Change>[];
    for (final r in batch) {
      at = _int(r[0]);
      final diff = _int(r[1]);
      final row = r.values.sublist(2);
      if (diff > 0) {
        for (var i = 0; i < diff; i++) {
          rows.add(row);
        }
      } else {
        for (var i = 0; i < -diff; i++) {
          final k = rows.indexWhere((x) => _same(x, row));
          if (k < 0) throw NucleusError("a live query's batch took out a row it did not hold", 'XX000');
          rows.removeAt(k);
        }
      }
      out.add(Change(diff, row, at));
    }
    return out;
  }
}

/// A stream's entries ([Client.streamOf]).
class StreamOf {
  final Client client;
  final String name;
  StreamOf._(this.client, this.name);

  /// Appends an entry: [values] by column.  In the connection's transaction.
  Future<void> append(Map<String, Object?> values) async {
    final names = values.keys.toList();
    await client.query(
      'INSERT INTO ${ident(name)} (${names.map(ident).join(', ')}) '
      'VALUES (${[for (var i = 1; i <= names.length; i++) '\$$i'].join(', ')})',
      [for (final n in names) values[n]],
    );
  }

  /// Group [group]'s next entries, at most [limit] (`seq` first); its
  /// position moves past them in the connection's transaction.
  Future<List<ResultRow>> consume(String group, {int limit = 100}) async =>
      (await client.query('CONSUME FROM ${ident(name)} GROUP ${ident(group)} LIMIT \$1', [limit])).rows;

  /// Group [group]'s position: the last `seq` it consumed.
  Future<int> position(String group) async =>
      _int((await client.query(r'SELECT stream_position($1, $2)', [name, group])).rows[0][0]);

  /// [Client.waitStream] on this stream.
  Future<int> wait(int after, int timeoutMs) => client.waitStream(name, after, timeoutMs);

  /// One batch for [group], exactly once: in a transaction, its next
  /// entries (waiting up to [timeoutMs] for one) given to [work], then the
  /// commit.  A conflict runs it again; an error of [work] rolls all back
  /// and is rethrown.  How many entries were processed.
  Future<int> process(
    String group,
    Future<void> Function(List<ResultRow> entries) work, {
    int limit = 100,
    int timeoutMs = 0,
  }) async {
    var waited = false;
    for (;;) {
      await client.query('BEGIN');
      try {
        final entries = await consume(group, limit: limit);
        if (entries.isEmpty) {
          final at = await position(group);
          await client.query('ROLLBACK');
          if (waited || timeoutMs == 0) return 0;
          await wait(at, timeoutMs);
          waited = true;
          continue;
        }
        await work(entries);
        await client.query('COMMIT');
        return entries.length;
      } catch (e) {
        if (client.status != TransactionStatus.idle) await client.query('ROLLBACK');
        if (!(e is NucleusError && e.code == '40001')) rethrow;
      }
    }
  }
}

/// A task queue's tasks ([Client.queueOf]).  A task is a row: `id`,
/// `attempt`, then the queue's columns.
class QueueOf {
  final Client client;
  final String name;
  QueueOf._(this.client, this.name);

  /// Adds a task: [values] by column (`priority`, `available_at` among
  /// them if given).  Its id.
  Future<int> add([Map<String, Object?> values = const {}]) async {
    final names = values.keys.toList();
    final sql = names.isEmpty
        ? 'INSERT INTO ${ident(name)} DEFAULT VALUES RETURNING id'
        : 'INSERT INTO ${ident(name)} (${names.map(ident).join(', ')}) '
              'VALUES (${[for (var i = 1; i <= names.length; i++) '\$$i'].join(', ')}) RETURNING id';
    return _int((await client.query(sql, [for (final n in names) values[n]])).rows[0][0]);
  }

  /// The next available tasks, at most [limit], leased for [leaseMs]
  /// (absent: the queue's lease).
  Future<List<ResultRow>> take({int limit = 1, int? leaseMs}) async {
    final lease = leaseMs == null ? '' : " LEASE interval '$leaseMs milliseconds'";
    return (await client.query('TAKE FROM ${ident(name)} LIMIT ${max(limit, 1)}$lease')).rows;
  }

  /// Finishes [task] (in the connection's transaction); 55000 if its
  /// attempt no longer holds it.
  Future<void> finish(ResultRow task) =>
      client.query('FINISH TASK \$1 OF ${ident(name)} ATTEMPT \$2', [task['id'], task['attempt']]);

  /// Fails [task]: available again after [retryAfterMs] or the queue's
  /// backoff, or — its last attempt — a dead letter.  `retry` or `dead`.
  Future<String> fail(ResultRow task, {String? error, int? retryAfterMs}) async {
    var sql = 'FAIL TASK \$1 OF ${ident(name)} ATTEMPT \$2';
    final params = <Object?>[task['id'], task['attempt']];
    if (error != null) {
      sql += r' ERROR $3';
      params.add(error);
    }
    if (retryAfterMs != null) sql += " RETRY AFTER interval '$retryAfterMs milliseconds'";
    return '${(await client.query(sql, params)).rows[0][0]}';
  }

  /// Takes up to [limit] tasks and does each exactly once: in a
  /// transaction, [work] then [finish] then the commit.  A task whose work
  /// throws is failed with the error's text; a conflict runs it again.
  /// How many were finished.
  Future<int> process(Future<void> Function(ResultRow task) work, {int limit = 1, int? leaseMs}) async {
    String? code(Object e) => e is NucleusError ? e.code : null;
    var finished = 0;
    for (final task in await take(limit: limit, leaseMs: leaseMs)) {
      for (var tries = 0; tries < 10; tries++) {
        await client.query('BEGIN');
        try {
          await work(task);
          await finish(task);
          await client.query('COMMIT');
          finished++;
          break;
        } catch (e) {
          if (client.status != TransactionStatus.idle) await client.query('ROLLBACK');
          if (code(e) == '40001') continue;
          if (code(e) != '55000') {
            try {
              await fail(task, error: e is NucleusError ? e.message : '$e');
            } catch (f) {
              if (code(f) != '40001' && code(f) != '55000') rethrow;
            }
          }
          break;
        }
      }
    }
    return finished;
  }
}

/// What an update or a replacement did.
class UpdateResult {
  final int matched;
  final int modified;

  /// The `_id` of the document an upsert inserted, else null.
  final Object? upsertedId;

  const UpdateResult(this.matched, this.modified, this.upsertedId);

  @override
  bool operator ==(Object other) =>
      other is UpdateResult &&
      other.matched == matched &&
      other.modified == modified &&
      _same(other.upsertedId, upsertedId);

  @override
  int get hashCode => Object.hash(matched, modified);

  @override
  String toString() => 'UpdateResult($matched matched, $modified modified, upserted $upsertedId)';
}

/// A collection's documents ([Client.collection]).  Filters, documents,
/// updates, projections and sorts are Maps (or JSON texts); documents come
/// back as Maps.
class Collection {
  final Client client;
  final String name;
  Collection._(this.client, this.name);

  /// The documents [filter] matches (none given: all).
  Future<List<Object?>> find([Object? filter, Object? projection, Object? sort, int skip = 0, int limit = 0]) async => [
    for (final r in (await client._document(
      1,
      name,
      filter: filter,
      body: projection,
      sort: sort,
      skip: skip,
      limit: limit,
    )).rows)
      r[0],
  ];

  /// The first document [filter] matches, or null.
  Future<Object?> findOne([Object? filter, Object? projection]) async {
    final found = await find(filter, projection, null, 0, 1);
    return found.isEmpty ? null : found.first;
  }

  /// How many documents [filter] matches.
  Future<int> countDocuments([Object? filter]) async =>
      _int((await client._document(2, name, filter: filter)).rows[0][0]);

  /// Inserts [doc]; its `_id`.
  Future<Object?> insertOne(Object doc) async => (await client._document(3, name, body: doc)).rows[0][0];

  /// Inserts [docs], in their order; their `_id`s.
  Future<List<Object?>> insertMany(List<Object> docs) async {
    final body = docs.every((d) => d is String)
        ? '[${docs.join(', ')}]'
        : [for (final d in docs) d is String ? jsonDecode(d) : d];
    return [for (final r in (await client._document(3, name, body: body)).rows) r[0]];
  }

  Future<UpdateResult> _updated(int op, Object? filter, Object body, bool many, bool upsert) async {
    final r = (await client._document(op, name, filter: filter, body: body, many: many, upsert: upsert)).rows[0];
    return UpdateResult(_int(r[0]), _int(r[1]), r[2]);
  }

  /// Updates the first document [filter] matches by [update]'s operators;
  /// with [upsert], inserts one where none matches.
  Future<UpdateResult> updateOne(Object? filter, Object update, {bool upsert = false}) =>
      _updated(4, filter, update, false, upsert);

  /// Updates every document [filter] matches.
  Future<UpdateResult> updateMany(Object? filter, Object update, {bool upsert = false}) =>
      _updated(4, filter, update, true, upsert);

  /// Replaces the first document [filter] matches (its `_id` kept).
  Future<UpdateResult> replaceOne(Object? filter, Object doc, {bool upsert = false}) =>
      _updated(5, filter, doc, false, upsert);

  /// Deletes the first document [filter] matches; how many (0 or 1).
  Future<int> deleteOne(Object? filter) async => (await client._document(6, name, filter: filter)).count;

  /// Deletes every document [filter] matches; how many.
  Future<int> deleteMany(Object? filter) async => (await client._document(6, name, filter: filter, many: true)).count;
}

// ------------------------------------------------------------------ SCRAM

/// One DER element: its tag, its contents, and what follows.
(int, Uint8List, Uint8List) _der(Uint8List b) {
  var n = b[1];
  var i = 2;
  if (n & 0x80 != 0) {
    final k = n & 0x7f;
    n = 0;
    for (var j = 0; j < k; j++) {
      n = n * 256 + b[2 + j];
    }
    i = 2 + k;
  }
  return (b[0], Uint8List.sublistView(b, i, i + n), Uint8List.sublistView(b, i + n));
}

/// Signature algorithm OIDs (hex DER) → the hash of their
/// tls-server-end-point (RFC 5929: SHA-256 for MD5 and SHA-1).
const _endPointHashes = {
  '2a864886f70d010104': 256,
  '2a864886f70d010105': 256,
  '2a864886f70d01010b': 256,
  '2a864886f70d01010c': 384,
  '2a864886f70d01010d': 512,
  '2a8648ce3d0401': 256,
  '2a8648ce3d040302': 256,
  '2a8648ce3d040303': 384,
  '2a8648ce3d040304': 512,
};

/// A certificate's tls-server-end-point value, or null.
Uint8List? serverEndPoint(Uint8List cert) {
  int? hash;
  try {
    final body = _der(cert).$2;
    final algorithm = _der(_der(body).$3).$2;
    final oid = _der(algorithm).$2.map((b) => b.toRadixString(16).padLeft(2, '0')).join();
    hash = _endPointHashes[oid];
  } catch (_) {
    return null;
  }
  return switch (hash) {
    256 => sha256(cert),
    384 => sha512(cert, bits: 384),
    512 => sha512(cert),
    _ => null,
  };
}

/// The client's side of SCRAM-SHA-256 (RFC 5802); over TLS bound to the
/// session (SCRAM-SHA-256-PLUS) when the server offers it, else saying it
/// could have been ("y"), so a stripped offer is caught.
class _Scram {
  final Uint8List _password;
  late final String _bare;
  late final String _gs2;
  late final Uint8List _binding;
  Uint8List _auth = Uint8List(0);
  Uint8List _serverKey = Uint8List(0);

  _Scram(String password, Uint8List? binding, bool offered) : _password = utf8Bytes(password) {
    final nonce = List<int>.generate(18, (_) => _random.nextInt(256));
    _bare = 'n=,r=${base64.encode(nonce)}';
    _gs2 = binding == null
        ? 'n,,'
        : offered
        ? 'p=tls-server-end-point,,'
        : 'y,,';
    _binding = binding != null && offered ? binding : Uint8List(0);
  }

  String first() => '$_gs2$_bare';

  String respond(String serverFirst) {
    final attrs = {
      for (final p in serverFirst.split(','))
        if (p.length >= 2) p[0]: p.substring(2),
    };
    final nonce = attrs['r'] ?? '';
    final own = _bare.substring(5);
    // More iterations than a second's work: a server holding the client in
    // the key derivation.
    final iterations = int.tryParse(attrs['i'] ?? '') ?? 0;
    if (!nonce.startsWith(own) || nonce.length == own.length || iterations < 1 || iterations > 1000000) {
      throw NucleusError('malformed SCRAM message');
    }
    final salted = pbkdf2Sha256(_password, base64.decode(attrs['s'] ?? ''), iterations);
    final clientKey = hmacSha256(salted, utf8Bytes('Client Key'));
    final stored = sha256(clientKey);
    _serverKey = hmacSha256(salted, utf8Bytes('Server Key'));
    final c = base64.encode([...utf8.encode(_gs2), ..._binding]);
    final withoutProof = 'c=$c,r=$nonce';
    _auth = utf8Bytes('$_bare,$serverFirst,$withoutProof');
    final signature = hmacSha256(stored, _auth);
    final proof = [for (var i = 0; i < clientKey.length; i++) clientKey[i] ^ signature[i]];
    return '$withoutProof,p=${base64.encode(proof)}';
  }

  void verify(String serverFinal) {
    final want = hmacSha256(_serverKey, _auth);
    final got = base64.decode(serverFinal.substring(2));
    // Compared in full, whatever differs first.
    var diff = got.length ^ want.length;
    for (var i = 0; i < want.length; i++) {
      diff |= (i < got.length ? got[i] : 0) ^ want[i];
    }
    if (diff != 0) throw NucleusError('the server could not prove it knows the password');
  }
}
