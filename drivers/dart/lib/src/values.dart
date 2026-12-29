// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// nucleus's values in Dart (nucleus DOCS.md section 10): what a parameter
// may be and what a row holds.
//
// boolean as bool; smallint, integer and bigint as int (on the web an int
// past 2^53 arrives as BigInt); real (its shortest digits) and double
// precision as double; numeric as Decimal (exact); text, char(n) and enums
// as String; bytea as Uint8List; date, timestamp and timestamptz as a UTC
// DateTime; time as Time; interval as Interval; inet as Inet; cidr as Cidr;
// uuid as Uuid; vector as Float32List; sparsevec as SparseVector; json as
// what jsonDecode makes (a Map as a parameter is json; Json(x) sends any
// value as json); arrays as List; NULL as null; another registered type as
// Ext (its name and binary form).

import 'dart:convert';
import 'dart:typed_data';

/// An error from the server ([code] is the SQLSTATE; [hint], what to do
/// about it) or the driver.
class NucleusError implements Exception {
  final String message;
  final String? code;
  final String? hint;

  NucleusError(this.message, [this.code, this.hint]);

  @override
  String toString() => code == null ? 'NucleusError: $message' : 'NucleusError: $message ($code)';
}

/// An exact decimal: `mantissa × 10^-scale`.
class Decimal {
  final BigInt mantissa;
  final int scale;

  const Decimal(this.mantissa, this.scale);

  static final _form = RegExp(r'^\s*([+-]?)(\d*)(?:\.(\d*))?(?:[eE]([+-]?\d+))?\s*$');

  /// Parses `"-12.50"`, `"1e3"`.
  static Decimal parse(String text) {
    final m = _form.firstMatch(text);
    if (m == null || (m[2]! == '' && (m[3] ?? '') == '')) {
      throw NucleusError('invalid numeric: ${jsonEncode(text)}', '22P02');
    }
    final frac = m[3] ?? '';
    var mantissa = BigInt.parse((m[2]!.isEmpty ? '0' : m[2]!) + frac);
    var scale = frac.length - int.parse(m[4] ?? '0');
    if (scale < 0) {
      mantissa *= BigInt.from(10).pow(-scale);
      scale = 0;
    }
    return Decimal(m[1] == '-' ? -mantissa : mantissa, scale);
  }

  @override
  String toString() {
    final neg = mantissa.isNegative;
    final digits = mantissa.abs().toString();
    if (scale == 0) return '${neg ? '-' : ''}$digits';
    final padded = digits.padLeft(scale + 1, '0');
    final cut = padded.length - scale;
    return '${neg ? '-' : ''}${padded.substring(0, cut)}.${padded.substring(cut)}';
  }

  double toDouble() => double.parse(toString());

  @override
  bool operator ==(Object other) => other is Decimal && other.mantissa == mantissa && other.scale == scale;

  @override
  int get hashCode => Object.hash(mantissa, scale);
}

/// An interval: months, days and microseconds, kept apart.
class Interval {
  final int months;
  final int days;
  final int micros;

  const Interval(this.months, this.days, this.micros);

  @override
  bool operator ==(Object other) =>
      other is Interval && other.months == months && other.days == days && other.micros == micros;

  @override
  int get hashCode => Object.hash(months, days, micros);

  @override
  String toString() => 'Interval($months months, $days days, $micros µs)';
}

/// A time of day: microseconds since midnight (`24:00:00` included).
class Time {
  final int micros;

  const Time(this.micros);

  static final _form = RegExp(r'^(\d{1,2}):(\d{2})(?::(\d{2})(?:\.(\d{1,6}))?)?$');

  /// Parses `"12:34:56.5"`.
  static Time parse(String text) {
    final m = _form.firstMatch(text.trim());
    if (m == null) throw NucleusError('invalid time: ${jsonEncode(text)}', '22007');
    final us = int.parse((m[4] ?? '').padRight(6, '0'));
    return Time(((int.parse(m[1]!) * 60 + int.parse(m[2]!)) * 60 + int.parse(m[3] ?? '0')) * 1000000 + us);
  }

  @override
  String toString() {
    String p(int n) => n.toString().padLeft(2, '0');
    final s = micros ~/ 1000000;
    final us = micros % 1000000;
    final frac = us == 0 ? '' : '.${us.toString().padLeft(6, '0').replaceFirst(RegExp(r'0+$'), '')}';
    return '${p(s ~/ 3600)}:${p(s ~/ 60 % 60)}:${p(s % 60)}$frac';
  }

  @override
  bool operator ==(Object other) => other is Time && other.micros == micros;

  @override
  int get hashCode => micros.hashCode;
}

/// An address's text: dotted IPv4, or IPv6 with the longest run of zero
/// groups as `::` (as nucleus prints it, mapped IPv4 dotted).
String _addressText(Uint8List b) {
  if (b.length == 4) return b.join('.');
  final w = [for (var i = 0; i < 8; i++) b[2 * i] << 8 | b[2 * i + 1]];
  var best = -1, len = 0;
  for (var i = 0; i < 8;) {
    if (w[i] != 0) {
      i++;
      continue;
    }
    final start = i;
    while (i < 8 && w[i] == 0) {
      i++;
    }
    if (i - start > len) {
      best = start;
      len = i - start;
    }
  }
  if (len < 2) best = -1;
  if (best == 0 && (len == 6 || (len == 5 && w[5] == 0xffff))) {
    return (len == 5 ? '::ffff:' : '::') + b.sublist(12).join('.');
  }
  final out = StringBuffer();
  for (var i = 0; i < 8;) {
    if (i == best) {
      out.write('::');
      i += len;
      continue;
    }
    final s = out.toString();
    if (s.isNotEmpty && !s.endsWith(':')) out.write(':');
    out.write(w[i].toRadixString(16));
    i++;
  }
  return out.toString();
}

/// An address's bytes from its text (IPv4 dotted, or IPv6).
Uint8List _addressBytes(String text) {
  NucleusError bad() => NucleusError('invalid address: ${jsonEncode(text)}', '22P02');
  if (!text.contains(':')) {
    final parts = text.split('.').map(int.tryParse).toList();
    if (parts.length != 4 || parts.any((n) => n == null || n < 0 || n > 255)) throw bad();
    return Uint8List.fromList(parts.cast<int>());
  }
  var t = text;
  final v4 = RegExp(r'(\d+\.\d+\.\d+\.\d+)$').firstMatch(t);
  if (v4 != null) {
    final b = _addressBytes(v4[1]!);
    t =
        t.substring(0, t.length - v4[1]!.length) +
        '${(b[0] << 8 | b[1]).toRadixString(16)}:${(b[2] << 8 | b[3]).toRadixString(16)}';
  }
  List<int> groups(String s) => s.isEmpty
      ? []
      : s.split(':').map((g) {
          if (!RegExp(r'^[0-9a-fA-F]{1,4}$').hasMatch(g)) throw bad();
          return int.parse(g, radix: 16);
        }).toList();
  final halves = t.split('::');
  if (halves.length > 2) throw bad();
  final head = groups(halves[0]);
  final rest = halves.length == 2 ? groups(halves[1]) : <int>[];
  final fill = 8 - head.length - rest.length;
  if (halves.length == 1 ? fill != 0 : fill < 1) throw bad();
  final words = [...head, ...List.filled(halves.length == 2 ? fill : 0, 0), ...rest];
  final b = Uint8List(16);
  for (var i = 0; i < 8; i++) {
    b[2 * i] = words[i] >> 8;
    b[2 * i + 1] = words[i] & 0xff;
  }
  return b;
}

bool _sameBytes(List<int> a, List<int> b) {
  if (a.length != b.length) return false;
  for (var i = 0; i < a.length; i++) {
    if (a[i] != b[i]) return false;
  }
  return true;
}

/// An `inet`: an address and its mask length (32 or 128: a host).
class Inet {
  final Uint8List bytes;
  final int bits;

  Inet(this.bytes, [int? bits]) : bits = bits ?? bytes.length * 8;

  /// Parses `"10.1.2.3/8"`, `"::1"`.
  factory Inet.parse(String text) {
    final parts = text.trim().split('/');
    return Inet(_addressBytes(parts[0]), parts.length > 1 ? int.parse(parts[1]) : null);
  }

  /// The address alone.
  String get address => _addressText(bytes);

  @override
  String toString() => bits == bytes.length * 8 ? address : '$address/$bits';

  @override
  bool operator ==(Object other) =>
      other is Inet && other.runtimeType == runtimeType && other.bits == bits && _sameBytes(other.bytes, bytes);

  @override
  int get hashCode => Object.hash(bits, Object.hashAll(bytes));
}

/// A `cidr`: a network.
class Cidr extends Inet {
  Cidr(super.bytes, [super.bits]);

  factory Cidr.parse(String text) {
    final i = Inet.parse(text);
    return Cidr(i.bytes, i.bits);
  }

  @override
  String toString() => '$address/$bits';
}

/// A `uuid`: its 16 bytes.
class Uuid {
  final Uint8List bytes;

  Uuid(this.bytes) {
    if (bytes.length != 16) throw NucleusError('a uuid is 16 bytes');
  }

  /// Parses `"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"` (hyphens optional).
  factory Uuid.parse(String text) {
    final hex = text.replaceAll('-', '');
    if (!RegExp(r'^[0-9a-fA-F]{32}$').hasMatch(hex)) throw NucleusError('invalid uuid: ${jsonEncode(text)}', '22P02');
    return Uuid(Uint8List.fromList([for (var i = 0; i < 32; i += 2) int.parse(hex.substring(i, i + 2), radix: 16)]));
  }

  @override
  String toString() {
    final h = bytes.map((b) => b.toRadixString(16).padLeft(2, '0')).join();
    return '${h.substring(0, 8)}-${h.substring(8, 12)}-${h.substring(12, 16)}-${h.substring(16, 20)}-${h.substring(20)}';
  }

  @override
  bool operator ==(Object other) => other is Uuid && _sameBytes(other.bytes, bytes);

  @override
  int get hashCode => Object.hashAll(bytes);
}

/// A value of a registered type this driver has no Dart type for: the
/// type's name and the value's binary (canonical) form.
class Ext {
  final String typeName;
  final Uint8List data;

  Ext(this.typeName, this.data);

  @override
  bool operator ==(Object other) => other is Ext && other.typeName == typeName && _sameBytes(other.data, data);

  @override
  int get hashCode => Object.hash(typeName, Object.hashAll(data));
}

/// A value to send as `json`: a Map goes as json by itself; a List goes as
/// an array and a String as text unless wrapped — `Json([1, 2])`,
/// `Json('a')`; `Json.text('{"a": 1}')` sends a JSON text as it is.
class Json {
  final Object? value;
  final String? _text;

  const Json(this.value) : _text = null;

  const Json.text(String text) : value = null, _text = text;

  String get text => _text ?? jsonEncode(value, toEncodable: _encodable);
}

Object? _encodable(Object? v) {
  if (v is Decimal) return v.toString();
  if (v is DateTime) return v.toUtc().toIso8601String();
  return v.toString();
}

/// A `sparsevec`: its dimensions and its non-zero components — positions
/// from 0, ascending, each with its value (the text form counts from 1:
/// `{1:0.5,4:2}/10`).
class SparseVector {
  final int dims;
  final Uint32List indices;
  final Float32List values;

  SparseVector(this.dims, List<int> indices, List<double> values)
    : indices = Uint32List.fromList(indices),
      values = Float32List.fromList(values) {
    if (indices.length != values.length) {
      throw NucleusError("a sparse vector's indices and values differ in number");
    }
  }

  /// From a map of position (from 0) to value; zeros left out.
  factory SparseVector.of(Map<int, double> components, int dims) {
    final pairs = components.entries.where((e) => e.value != 0).toList()..sort((a, b) => a.key - b.key);
    return SparseVector(dims, [for (final p in pairs) p.key], [for (final p in pairs) p.value]);
  }

  /// The dense components.
  Float32List toList() {
    final out = Float32List(dims);
    for (var i = 0; i < indices.length; i++) {
      out[indices[i]] = values[i];
    }
    return out;
  }

  @override
  String toString() =>
      '{${[for (var i = 0; i < indices.length; i++) '${indices[i] + 1}:${realText(values[i])}'].join(',')}}/$dims';

  @override
  bool operator ==(Object other) =>
      other is SparseVector &&
      other.dims == dims &&
      _sameBytes(other.indices, indices) &&
      _sameDoubles(other.values, values);

  @override
  int get hashCode => Object.hash(dims, Object.hashAll(indices));
}

bool _sameDoubles(List<double> a, List<double> b) {
  if (a.length != b.length) return false;
  for (var i = 0; i < a.length; i++) {
    if (a[i] != b[i]) return false;
  }
  return true;
}

final _f32 = Float32List(1);

/// A real (a float32) as the double of its shortest digits: `0.1`, not
/// `0.10000000149011612`.
double realOf(double f) {
  if (!f.isFinite) return f;
  _f32[0] = f;
  final want = _f32[0];
  for (var p = 1; p <= 9; p++) {
    final n = double.parse(f.toStringAsPrecision(p));
    _f32[0] = n;
    if (_f32[0] == want) return n;
  }
  return f;
}

/// A real's shortest text (`2`, not `2.0`).
String realText(double f) {
  final r = realOf(f);
  return r == r.truncateToDouble() && r.abs() < 1e15 ? r.toInt().toString() : r.toString();
}

/// One column of a result.
class ResultColumn {
  final String name;

  /// Its type's name: `integer`, `text`, `vector`, an enum's name, `text[]`…
  final String type;

  /// The protocol's type tag (tells an enum from a registered type).
  final int tag;

  const ResultColumn(this.name, this.type, this.tag);

  @override
  String toString() => '$name $type';
}

/// One row: its values by position (`row[0]`) or by column name
/// (`row['name']`).
class ResultRow {
  final List<ResultColumn> columns;
  final List<Object?> values;

  ResultRow(this.columns, this.values);

  Object? operator [](Object key) {
    if (key is int) return values[key];
    for (var i = 0; i < columns.length; i++) {
      if (columns[i].name == key) return values[i];
    }
    throw NucleusError('no column $key');
  }

  int get length => values.length;

  /// The row as a map by column name.
  Map<String, Object?> toMap() => {for (var i = 0; i < columns.length; i++) columns[i].name: values[i]};

  @override
  String toString() => values.toString();
}

/// One statement's result.
class Result {
  final List<ResultColumn> columns;
  final List<ResultRow> rows;

  /// `SELECT`, `INSERT`, `CREATE TABLE`, …
  final String command;

  /// Rows returned or affected.
  final int count;

  Result(this.columns, this.rows, this.command, this.count);

  static final empty = Result(const [], const [], '', 0);

  /// The rows as maps by column name.
  List<Map<String, Object?>> records() => [for (final r in rows) r.toMap()];
}
