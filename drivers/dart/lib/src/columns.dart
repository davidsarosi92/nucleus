// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Client-side encrypted columns (nucleus PLAN.md §M14.30 K5, DOCS.md §11):
// a value the driver encrypts before it is sent and decrypts after it
// arrives, so the server stores bytea ciphertext and never holds the key.
// Equality is queryable through a blind index stored beside it.  Format 1,
// every driver's (encrypted-columns.txt holds its test vectors):
//
// - keys: HMAC-SHA-256(master, "nucleus column 1 encrypt\0" + name) and
//   HMAC-SHA-256(master, "nucleus column 1 index\0" + name);
// - a value: a type byte (0 bytes, 1 text in UTF-8, 2 an integer: 8 bytes
//   little-endian) and its bytes;
// - ciphertext: the byte 1, a random 24-byte nonce, XChaCha20-Poly1305 of
//   the value (the byte 1 authenticated beside it);
// - blind index: the first 16 bytes of HMAC-SHA-256 of the value under the
//   index key.

import 'dart:convert';
import 'dart:math';
import 'dart:typed_data';

import 'crypto.dart';
import 'values.dart';
import 'wire.dart';

/// The format's version: a ciphertext's first byte.
const columnFormat = 1;

/// A blind index's length.
const indexLength = 16;

final _random = Random.secure();

Uint8List _encode(Object value) {
  if (value is Uint8List) return Uint8List(value.length + 1)..setRange(1, value.length + 1, value);
  if (value is String) {
    final b = utf8.encode(value);
    return Uint8List(b.length + 1)
      ..[0] = 1
      ..setRange(1, b.length + 1, b);
  }
  if (value is int || value is BigInt) {
    final w = Writer()..u8(2);
    value is int ? w.i64(value) : w.i64Big(value as BigInt);
    return w.bytes();
  }
  throw NucleusError('an encrypted column holds bytes, a text or an integer', '22023');
}

Object _decode(Uint8List b) {
  if (b[0] == 0) return Uint8List.fromList(b.sublist(1));
  if (b[0] == 1) return utf8.decode(b.sublist(1));
  if (b[0] == 2 && b.length == 9) return (Reader(b)..at = 1).i64Value();
  throw NucleusError('an encrypted value of no type known', '22023');
}

/// A column's keys, from a 32-byte master key the application keeps (a
/// KMS's, a keychain's: never the database's) and the column's name:
/// encrypts values (bytes, a text, an integer), decrypts them, and makes
/// their blind indexes.
class ColumnKey {
  final Uint8List _key;
  final Uint8List _index;

  ColumnKey._(this._key, this._index);

  /// The keys of column [name] under [master].
  factory ColumnKey(List<int> master, String name) {
    if (master.length != 32) throw NucleusError('a master key is 32 bytes', '22023');
    Uint8List derive(String purpose) => hmacSha256(master, utf8.encode('nucleus column 1 $purpose\u0000$name'));
    return ColumnKey._(derive('encrypt'), derive('index'));
  }

  /// [value] encrypted, the bytea to store: a fresh random nonce each time
  /// ([nonce] for test vectors only — one used twice gives both values
  /// away).
  Uint8List encrypt(Object value, {List<int>? nonce}) {
    final n = nonce ?? List<int>.generate(24, (_) => _random.nextInt(256));
    if (n.length != 24) throw NucleusError('a nonce is 24 bytes', '22023');
    final sealed = xseal(_key, n, const [columnFormat], _encode(value));
    return Uint8List(25 + sealed.length)
      ..[0] = columnFormat
      ..setRange(1, 25, n)
      ..setRange(25, 25 + sealed.length, sealed);
  }

  /// The value in [sealed] (null stays null): Uint8List, String or int; a
  /// NucleusError (22023) when this key did not make it, or it was changed.
  Object? decrypt(Uint8List? sealed) {
    if (sealed == null) return null;
    NucleusError fail() => NucleusError("an encrypted value this column's key does not open", '22023');
    if (sealed.length < 25 || sealed[0] != columnFormat) throw fail();
    final plain = xopen(_key, sealed.sublist(1, 25), sealed.sublist(0, 1), sealed.sublist(25));
    if (plain == null) throw fail();
    return _decode(plain);
  }

  /// [value]'s blind index (16 bytes): equal values have equal ones, so
  /// `WHERE email_index = $1` with it finds a value's rows.
  Uint8List blindIndex(Object value) => Uint8List.fromList(hmacSha256(_index, _encode(value)).sublist(0, indexLength));
}
