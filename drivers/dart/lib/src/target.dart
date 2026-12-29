// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Connection strings, as every driver reads them (nucleus DOCS.md §11):
// `:memory:` and `file:path?cache=64MB` a database in this process;
// `nucleus://user:password@host:port/database?token=…&tls=…` a server over
// TCP; `ws://…/ncp`, `wss://…/ncp` one over a WebSocket.

import 'client.dart';
import 'values.dart';

/// A database in this process: its directory (or `:memory:`) and options.
class FileTarget {
  final String path;
  final String options;
  const FileTarget(this.path, this.options);
}

/// [target] read: a [FileTarget], or the [ConnectOptions] for a server
/// ([base]'s, changed by what the string says).
Object parseTarget(String target, [ConnectOptions base = const ConnectOptions()]) {
  if (target == ':memory:') return const FileTarget(':memory:', '');
  if (target.startsWith('file:')) {
    var path = target.substring(5);
    var query = '';
    final q = path.indexOf('?');
    if (q >= 0) {
      query = path.substring(q + 1);
      path = path.substring(0, q);
    }
    if (path.startsWith('//')) path = path.substring(2);
    final options = query.isEmpty
        ? ''
        : Uri.splitQueryString(query).entries.map((e) => '${e.key}=${e.value}').join('; ');
    return FileTarget(Uri.decodeComponent(path), options);
  }
  final u = Uri.tryParse(target);
  if (u == null || !const ['nucleus', 'ws', 'wss'].contains(u.scheme)) {
    throw NucleusError('not a connection string: $target');
  }
  var o = base;
  if (u.userInfo.isNotEmpty) {
    final at = u.userInfo.indexOf(':');
    o = o.copyWith(
      user: Uri.decodeComponent(at < 0 ? u.userInfo : u.userInfo.substring(0, at)),
      password: at < 0 ? null : Uri.decodeComponent(u.userInfo.substring(at + 1)),
    );
  }
  for (final MapEntry(:key, :value) in u.queryParameters.entries) {
    o = switch (key) {
      'database' => o.copyWith(database: value),
      'token' => o.copyWith(token: value),
      'tls' => o.copyWith(tls: value == 'true' || value == '1' || value == 'require'),
      'tlsCa' || 'sslrootcert' => o.copyWith(tlsCa: value),
      'tlsVerify' => o.copyWith(tlsVerify: value != 'false' && value != '0'),
      _ => throw NucleusError('unknown connection option $key'),
    };
  }
  if (u.scheme != 'nucleus') {
    return o.copyWith(
      webSocket: u.replace(userInfo: '', query: '').toString().replaceFirst(RegExp(r'\?$'), ''),
    );
  }
  final db = u.path.replaceFirst('/', '');
  return o.copyWith(
    host: u.host.isEmpty ? null : u.host,
    port: u.hasPort ? u.port : null,
    database: db.isEmpty ? null : Uri.decodeComponent(db),
  );
}

/// [o] with the login a WebSocket's URL carries (`ws://user:password@host/ncp`)
/// taken out of the URL.
ConnectOptions withUrlLogin(ConnectOptions o) {
  final ws = o.webSocket == null ? null : Uri.parse(o.webSocket!);
  if (ws == null || ws.userInfo.isEmpty) return o;
  final at = ws.userInfo.indexOf(':');
  return o.copyWith(
    user: Uri.decodeComponent(at < 0 ? ws.userInfo : ws.userInfo.substring(0, at)),
    password: at < 0 ? null : Uri.decodeComponent(ws.userInfo.substring(at + 1)),
    webSocket: ws.replace(userInfo: '').toString(),
  );
}
