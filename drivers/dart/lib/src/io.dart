// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Connections through dart:io: TCP, TLS, a Unix socket, a WebSocket (the
// Dart VM and Flutter's mobile and desktop targets).

import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'client.dart';
import 'values.dart';

class _SocketTransport implements Transport {
  final Socket _s;
  _SocketTransport(this._s);

  @override
  Stream<Uint8List> get input => _s;

  @override
  void add(Uint8List bytes) => _s.add(bytes);

  @override
  Future<void> flush() => _s.flush();

  @override
  Future<void> close() async {
    await _s.flush();
    await _s.close();
  }

  @override
  void destroy() => _s.destroy();

  @override
  bool get encrypted => _s is SecureSocket;

  @override
  Uint8List? get peerCertificate {
    final s = _s;
    return s is SecureSocket ? s.peerCertificate?.der : null;
  }
}

class _WebSocketTransport implements Transport {
  final WebSocket _ws;
  final bool _secure;
  _WebSocketTransport(this._ws, this._secure);

  @override
  Stream<Uint8List> get input => _ws.where((m) => m is List<int>).map((m) => m is Uint8List ? m : Uint8List.fromList(m as List<int>));

  @override
  void add(Uint8List bytes) => _ws.add(bytes);

  @override
  Future<void> flush() async {}

  @override
  Future<void> close() => _ws.close();

  @override
  void destroy() => _ws.close();

  @override
  bool get encrypted => _secure;

  @override
  Uint8List? get peerCertificate => null;
}

/// Connects to a server and logs in.
///
/// `connect()` reaches 127.0.0.1:20035 as `nucleus`; a host starting with
/// `/` is a Unix socket; `tls` or `tlsCa` encrypts; `webSocket:
/// 'wss://host:20039/ncp'` goes over a WebSocket.
Future<Client> connect([ConnectOptions options = const ConnectOptions()]) async {
  // A WebSocket's URL may carry the login: ws://user:password@host/ncp.
  final ws = options.webSocket == null ? null : Uri.parse(options.webSocket!);
  if (ws != null && ws.userInfo.isNotEmpty) {
    final at = ws.userInfo.indexOf(':');
    options = options.copyWith(
      user: Uri.decodeComponent(at < 0 ? ws.userInfo : ws.userInfo.substring(0, at)),
      password: at < 0 ? null : Uri.decodeComponent(ws.userInfo.substring(at + 1)),
      webSocket: ws.replace(userInfo: '').toString(),
    );
  }
  final transport = await _open(options).timeout(
    options.timeout,
    onTimeout: () => throw NucleusError('cannot connect to ${options.host}:${options.port}: timed out', '08001'),
  );
  return Client.hello(transport, options).timeout(options.timeout, onTimeout: () {
    transport.destroy();
    throw NucleusError('the server did not answer the login in time', '08001');
  });
}

Future<Transport> _open(ConnectOptions o) async {
  final url = o.webSocket;
  if (url != null) {
    final ws = await WebSocket.connect(url, protocols: const ['ncp']).catchError(
      (Object e) => throw NucleusError('cannot connect to $url: $e', '08001'),
    );
    return _WebSocketTransport(ws, url.startsWith('wss:'));
  }
  final local = o.host.startsWith('/');
  if (local && o.secure) throw NucleusError('TLS is not offered on a Unix socket', '08001');
  final address = local ? InternetAddress(o.host, type: InternetAddressType.unix) : o.host;
  try {
    if (!o.secure) {
      final s = await Socket.connect(address, local ? 0 : o.port);
      if (!local) s.setOption(SocketOption.tcpNoDelay, true);
      return _SocketTransport(s);
    }
    final context = SecurityContext(withTrustedRoots: o.tlsCa == null);
    if (o.tlsCa != null) context.setTrustedCertificates(o.tlsCa!);
    if (o.tlsCert != null) context.useCertificateChain(o.tlsCert!);
    if (o.tlsKey != null) context.usePrivateKey(o.tlsKey!);
    final s = await SecureSocket.connect(
      address,
      o.port,
      context: context,
      onBadCertificate: o.tlsVerify ? null : (_) => true,
    );
    s.setOption(SocketOption.tcpNoDelay, true);
    return _SocketTransport(s);
  } on NucleusError {
    rethrow;
  } catch (e) {
    throw NucleusError('cannot connect to ${o.host}:${o.port}: $e', '08001');
  }
}
