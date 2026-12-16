// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The protocol's encoding (nucleus DOCS.md section 10): little-endian
// integers, length-prefixed UTF-8 strings, tagged values, frames (a kind
// byte and a 4-byte length).  64-bit integers go as two 32-bit halves, so
// the same code runs compiled to JavaScript.

import 'dart:convert';
import 'dart:typed_data';

import 'values.dart';

const ext = 11;
const enumTag = 20;
const _two32 = 4294967296;

/// Whether ints are JavaScript numbers here (the web).
const bool onWeb = identical(1, 1.0);

/// 2000-01-01 in microseconds since the Unix epoch: the protocol's epoch.
const epochMicros = 946684800000000;
const _dayMicros = 86400000000;

const typeNames = [
  'unknown', 'boolean', 'bigint', 'double precision', 'text', 'numeric', //
  'date', 'timestamp', 'timestamptz', 'interval', 'array', '', 'smallint',
  'integer', 'real', 'bytea', 'time', 'character', 'inet', 'cidr',
];

class Writer {
  final BytesBuilder _b = BytesBuilder(copy: false);
  final ByteData _scratch = ByteData(8);

  void _fixed(int n) => _b.add(Uint8List.fromList(_scratch.buffer.asUint8List(0, n)));

  void u8(int v) => _b.addByte(v & 0xff);

  void u16(int v) {
    _scratch.setUint16(0, v, Endian.little);
    _fixed(2);
  }

  void u32(int v) {
    _scratch.setUint32(0, v, Endian.little);
    _fixed(4);
  }

  void i32(int v) {
    _scratch.setInt32(0, v, Endian.little);
    _fixed(4);
  }

  void i64(int v) {
    var hi = v ~/ _two32;
    var lo = v - hi * _two32;
    if (lo < 0) {
      lo += _two32;
      hi -= 1;
    }
    _scratch.setUint32(0, lo, Endian.little);
    _scratch.setInt32(4, hi, Endian.little);
    _fixed(8);
  }

  void i64Big(BigInt v) {
    final u = v.toUnsigned(64);
    _scratch.setUint32(0, (u & BigInt.from(0xffffffff)).toInt(), Endian.little);
    _scratch.setUint32(4, (u >> 32).toInt(), Endian.little);
    _fixed(8);
  }

  void f32(double v) {
    _scratch.setFloat32(0, v, Endian.little);
    _fixed(4);
  }

  void f64(double v) {
    _scratch.setFloat64(0, v, Endian.little);
    _fixed(8);
  }

  void raw(List<int> bytes) => _b.add(bytes is Uint8List ? bytes : Uint8List.fromList(bytes));

  void str(String s) {
    final b = utf8.encode(s);
    u32(b.length);
    _b.add(b);
  }

  void blob(List<int> b) {
    u32(b.length);
    raw(b);
  }

  Uint8List bytes() => _b.takeBytes();

  void value(Object? v) {
    if (v == null) return u8(0);
    if (v is bool) {
      u8(1);
      return u8(v ? 1 : 0);
    }
    if (v is int) {
      u8(2);
      return i64(v);
    }
    if (v is BigInt) {
      u8(2);
      return i64Big(v);
    }
    if (v is double) {
      u8(3);
      return f64(v);
    }
    if (v is String) {
      u8(4);
      return str(v);
    }
    if (v is Decimal) {
      u8(5);
      final u = v.mantissa.toUnsigned(128);
      final mask = BigInt.from(0xffffffff);
      for (var i = 0; i < 4; i++) {
        _scratch.setUint32(0, ((u >> (32 * i)) & mask).toInt(), Endian.little);
        _fixed(4);
      }
      return u8(v.scale);
    }
    if (v is DateTime) {
      // An instant: timestamptz.
      u8(8);
      return i64(v.toUtc().microsecondsSinceEpoch - epochMicros);
    }
    if (v is Interval) {
      u8(9);
      i32(v.months);
      i32(v.days);
      return i64(v.micros);
    }
    if (v is Time) {
      u8(16);
      return i64(v.micros);
    }
    if (v is Inet) {
      u8(v is Cidr ? 19 : 18);
      u8(v.bytes.length == 4 ? 4 : 6);
      u8(v.bits);
      return raw(v.bytes);
    }
    if (v is Uuid) return _ext('uuid', v.bytes);
    if (v is Float32List) {
      final w = Writer();
      for (final x in v) {
        w.f32(x);
      }
      return _ext('vector', w.bytes());
    }
    if (v is SparseVector) {
      final w = Writer()
        ..u32(v.dims)
        ..u32(v.indices.length);
      for (final i in v.indices) {
        w.u32(i);
      }
      for (final x in v.values) {
        w.f32(x);
      }
      return _ext('sparsevec', w.bytes());
    }
    if (v is Uint8List) {
      u8(15);
      return blob(v);
    }
    if (v is Ext) return _ext(v.typeName, v.data);
    if (v is Json) return _ext('json', utf8.encode(v.text));
    if (v is Map) return _ext('json', utf8.encode(Json(v).text));
    if (v is List) {
      u8(10);
      u32(v.length);
      for (final item in v) {
        value(item);
      }
      return;
    }
    throw NucleusError('cannot send ${v.runtimeType} as a nucleus value');
  }

  void _ext(String name, List<int> data) {
    u8(ext);
    str(name);
    blob(data);
  }
}

class Reader {
  final Uint8List b;
  final ByteData _d;
  int at = 0;

  Reader(this.b) : _d = ByteData.sublistView(b);

  bool get done => at >= b.length;

  /// An `E` message: SQLSTATE, message and (from version 5) the hint.
  NucleusError serverError() {
    final code = str();
    final message = str();
    final hint = at < b.length ? str() : '';
    return NucleusError(message, code, hint.isEmpty ? null : hint);
  }

  void need(int n) {
    if (at + n > b.length) throw NucleusError('message too short');
  }

  int u8() {
    need(1);
    return b[at++];
  }

  int u16() {
    need(2);
    final v = _d.getUint16(at, Endian.little);
    at += 2;
    return v;
  }

  int u32() {
    need(4);
    final v = _d.getUint32(at, Endian.little);
    at += 4;
    return v;
  }

  int i32() {
    need(4);
    final v = _d.getInt32(at, Endian.little);
    at += 4;
    return v;
  }

  /// A 64-bit integer: an int — on the web a BigInt past 2^53.
  Object i64Value() {
    need(8);
    final lo = _d.getUint32(at, Endian.little);
    final hi = _d.getInt32(at + 4, Endian.little);
    at += 8;
    if (onWeb && (hi > 0x1fffff || hi < -0x200000)) return (BigInt.from(hi) << 32) + BigInt.from(lo);
    return hi * _two32 + lo;
  }

  int i64() {
    final v = i64Value();
    return v is int ? v : (v as BigInt).toInt();
  }

  /// An unsigned 64-bit count.
  int u64() {
    need(8);
    final lo = _d.getUint32(at, Endian.little);
    final hi = _d.getUint32(at + 4, Endian.little);
    at += 8;
    return hi * _two32 + lo;
  }

  BigInt u64Big() {
    need(8);
    final lo = _d.getUint32(at, Endian.little);
    final hi = _d.getUint32(at + 4, Endian.little);
    at += 8;
    return (BigInt.from(hi) << 32) + BigInt.from(lo);
  }

  Uint8List take(int n) {
    need(n);
    final v = Uint8List.fromList(Uint8List.sublistView(b, at, at + n));
    at += n;
    return v;
  }

  String str() {
    final n = u32();
    need(n);
    final s = utf8.decode(Uint8List.sublistView(b, at, at + n));
    at += n;
    return s;
  }

  double _f32() {
    need(4);
    final v = _d.getFloat32(at, Endian.little);
    at += 4;
    return v;
  }

  Object? value() {
    final tag = u8();
    switch (tag) {
      case 0:
        return null;
      case 1:
        return u8() != 0;
      case 2:
        return i64Value();
      case 3:
        need(8);
        final v = _d.getFloat64(at, Endian.little);
        at += 8;
        return v;
      case 4:
        return str();
      case 5:
        need(17);
        var u = BigInt.zero;
        for (var i = 3; i >= 0; i--) {
          u = (u << 32) + BigInt.from(_d.getUint32(at + 4 * i, Endian.little));
        }
        at += 16;
        return Decimal(u.toSigned(128), u8());
      case 6:
        return DateTime.fromMicrosecondsSinceEpoch(epochMicros + i32() * _dayMicros, isUtc: true);
      case 7:
      case 8:
        return DateTime.fromMicrosecondsSinceEpoch(epochMicros + i64(), isUtc: true);
      case 9:
        return Interval(i32(), i32(), i64());
      case 12:
        need(2);
        final v = _d.getInt16(at, Endian.little);
        at += 2;
        return v;
      case 13:
        return i32();
      case 14:
        return realOf(_f32());
      case 15:
        return take(u32());
      case 16:
        return Time(i64());
      case 18:
      case 19:
        final family = u8();
        final bits = u8();
        final data = take(family == 4 ? 4 : 16);
        return tag == 18 ? Inet(data, bits) : Cidr(data, bits);
      case 10:
        final n = u32();
        return [for (var i = 0; i < n; i++) value()];
      case ext:
        final name = str();
        final data = take(u32());
        return extValue(name, data);
      default:
        throw NucleusError('unknown value tag $tag');
    }
  }
}

/// A registered type's value: vector, sparsevec, json and uuid as Dart
/// values, others as Ext.
Object? extValue(String name, Uint8List data) {
  final d = ByteData.sublistView(data);
  switch (name) {
    case 'vector':
      return Float32List.fromList([for (var i = 0; i + 4 <= data.length; i += 4) d.getFloat32(i, Endian.little)]);
    case 'json':
      return jsonDecode(utf8.decode(data));
    case 'uuid':
      if (data.length == 16) return Uuid(data);
    case 'sparsevec':
      if (data.length >= 8) {
        final n = d.getUint32(4, Endian.little);
        if (data.length == 8 + 8 * n) {
          return SparseVector(
            d.getUint32(0, Endian.little),
            [for (var i = 0; i < n; i++) d.getUint32(8 + 4 * i, Endian.little)],
            [for (var i = 0; i < n; i++) d.getFloat32(8 + 4 * n + 4 * i, Endian.little)],
          );
        }
      }
  }
  return Ext(name, data);
}

List<ResultColumn> readColumns(Reader r) {
  final n = r.u16();
  return [
    for (var i = 0; i < n; i++) _column(r),
  ];
}

ResultColumn _column(Reader r) {
  final name = r.str();
  final tag = r.u8();
  final type = tag == 10
      ? '${_typeName(r.u8())}[]'
      : tag == ext || tag == enumTag
          ? r.str()
          : _typeName(tag);
  return ResultColumn(name, type, tag);
}

String _typeName(int tag) => tag < typeNames.length && typeNames[tag].isNotEmpty ? typeNames[tag] : 'unknown';

/// A frame: the kind's byte, the body's length, the body.
Uint8List frame(String kind, List<int> body) {
  final out = Uint8List(5 + body.length);
  out[0] = kind.codeUnitAt(0);
  ByteData.sublistView(out).setUint32(1, body.length, Endian.little);
  out.setRange(5, out.length, body);
  return out;
}
