// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// What reaches a database: dart:io's sockets and the engine through FFI
// on the Dart VM and Flutter's native targets; a WebSocket and the engine
// in a worker on the web.

export 'io.dart' if (dart.library.js_interop) 'web.dart' show Database, connect, connectTo;
