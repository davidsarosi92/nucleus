// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

/// The Dart and Flutter driver for nucleus (nucleus PLAN.md §M14.36): its
/// own protocol over TCP, TLS, a Unix socket or a WebSocket.
///
/// ```dart
/// final db = await connect();
/// final r = await db.query(r'SELECT $1::int + 1', [41]);
/// print(r.rows[0][0]); // 42
/// await db.close();
/// ```
library;

export 'src/client.dart'
    show
        CancelToken,
        Client,
        Collection,
        Change,
        ConnectOptions,
        Cursor,
        QueueOf,
        Statement,
        StreamOf,
        Subscription,
        Transport,
        TransactionStatus,
        UpdateResult,
        defaultFetch,
        defaultPort,
        ident,
        protocolVersion,
        rolePrimary,
        roleReadOnly,
        roleReplica;
export 'src/columns.dart' show ColumnKey;
export 'src/boxes.dart';
export 'src/platform.dart' show Database, connect, connectTo;
export 'src/target.dart' show FileTarget, parseTarget;
export 'src/pool.dart';
export 'src/values.dart';
