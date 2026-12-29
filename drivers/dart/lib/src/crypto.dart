// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The cryptography the driver needs, written here (Dart's SDK has none):
// SHA-256 (FIPS 180-4), HMAC (RFC 2104), PBKDF2 (RFC 8018) for SCRAM;
// SHA-384 and SHA-512 for a certificate's tls-server-end-point (RFC 5929);
// ChaCha20 and Poly1305 as RFC 8439 writes them and HChaCha20 as
// draft-irtf-cfrg-xchacha does, for encrypted columns.  The 32-bit code
// runs compiled to JavaScript too; SHA-384/512 only on the Dart VM (TLS).

import 'dart:convert';
import 'dart:typed_data';

const _m32 = 0xffffffff;

int _rotr(int x, int n) => ((x >> n) | (x << (32 - n))) & _m32;
int _rotl(int x, int n) => ((x << n) | (x >> (32 - n))) & _m32;

const _k256 = [
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, //
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 of [data].
Uint8List sha256(List<int> data) {
  final h = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
  final padded = _pad(data, 64, 8);
  final w = List<int>.filled(64, 0);
  final d = ByteData.sublistView(padded);
  for (var at = 0; at < padded.length; at += 64) {
    for (var i = 0; i < 16; i++) {
      w[i] = d.getUint32(at + 4 * i);
    }
    for (var i = 16; i < 64; i++) {
      final s0 = _rotr(w[i - 15], 7) ^ _rotr(w[i - 15], 18) ^ (w[i - 15] >> 3);
      final s1 = _rotr(w[i - 2], 17) ^ _rotr(w[i - 2], 19) ^ (w[i - 2] >> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) & _m32;
    }
    var a = h[0], b = h[1], c = h[2], dd = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
    for (var i = 0; i < 64; i++) {
      final s1 = _rotr(e, 6) ^ _rotr(e, 11) ^ _rotr(e, 25);
      final ch = (e & f) ^ ((~e & _m32) & g);
      final t1 = (hh + s1 + ch + _k256[i] + w[i]) & _m32;
      final s0 = _rotr(a, 2) ^ _rotr(a, 13) ^ _rotr(a, 22);
      final maj = (a & b) ^ (a & c) ^ (b & c);
      final t2 = (s0 + maj) & _m32;
      hh = g;
      g = f;
      f = e;
      e = (dd + t1) & _m32;
      dd = c;
      c = b;
      b = a;
      a = (t1 + t2) & _m32;
    }
    h[0] = (h[0] + a) & _m32;
    h[1] = (h[1] + b) & _m32;
    h[2] = (h[2] + c) & _m32;
    h[3] = (h[3] + dd) & _m32;
    h[4] = (h[4] + e) & _m32;
    h[5] = (h[5] + f) & _m32;
    h[6] = (h[6] + g) & _m32;
    h[7] = (h[7] + hh) & _m32;
  }
  final out = ByteData(32);
  for (var i = 0; i < 8; i++) {
    out.setUint32(4 * i, h[i]);
  }
  return out.buffer.asUint8List();
}

/// [data] padded as SHA-2 pads it: a 1 bit, zeros, the length in bits
/// (in a field of [lenBytes]) — to a multiple of [block].
Uint8List _pad(List<int> data, int block, int lenBytes) {
  final n = data.length;
  var total = n + 1 + lenBytes;
  total += (block - total % block) % block;
  final out = Uint8List(total);
  out.setRange(0, n, data);
  out[n] = 0x80;
  final bits = n * 8;
  final d = ByteData.sublistView(out);
  d.setUint32(total - 4, bits & _m32);
  d.setUint32(total - 8, (bits / 4294967296).floor());
  return out;
}

// The constants as FIPS 180-4 prints them, made 64-bit ints at first use.
List<int> _words(String hex) => [
  for (final w in hex.split(RegExp(r'\s+')).where((w) => w.isNotEmpty)) BigInt.parse(w, radix: 16).toSigned(64).toInt(),
];

final _k512 = _words(
  [
    '428a2f98d728ae22 7137449123ef65cd b5c0fbcfec4d3b2f e9b5dba58189dbbc 3956c25bf348b538 59f111f1b605d019 923f82a4af194f9b ab1c5ed5da6d8118',
    'd807aa98a3030242 12835b0145706fbe 243185be4ee4b28c 550c7dc3d5ffb4e2 72be5d74f27b896f 80deb1fe3b1696b1 9bdc06a725c71235 c19bf174cf692694',
    'e49b69c19ef14ad2 efbe4786384f25e3 0fc19dc68b8cd5b5 240ca1cc77ac9c65 2de92c6f592b0275 4a7484aa6ea6e483 5cb0a9dcbd41fbd4 76f988da831153b5',
    '983e5152ee66dfab a831c66d2db43210 b00327c898fb213f bf597fc7beef0ee4 c6e00bf33da88fc2 d5a79147930aa725 06ca6351e003826f 142929670a0e6e70',
    '27b70a8546d22ffc 2e1b21385c26c926 4d2c6dfc5ac42aed 53380d139d95b3df 650a73548baf63de 766a0abb3c77b2a8 81c2c92e47edaee6 92722c851482353b',
    'a2bfe8a14cf10364 a81a664bbc423001 c24b8b70d0f89791 c76c51a30654be30 d192e819d6ef5218 d69906245565a910 f40e35855771202a 106aa07032bbd1b8',
    '19a4c116b8d2d0c8 1e376c085141ab53 2748774cdf8eeb99 34b0bcb5e19b48a8 391c0cb3c5c95a63 4ed8aa4ae3418acb 5b9cca4f7763e373 682e6ff3d6b2b8a3',
    '748f82ee5defb2fc 78a5636f43172f60 84c87814a1f0ab72 8cc702081a6439ec 90befffa23631e28 a4506cebde82bde9 bef9a3f7b2c67915 c67178f2e372532b',
    'ca273eceea26619c d186b8c721c0c207 eada7dd6cde0eb1e f57d4f7fee6ed178 06f067aa72176fba 0a637dc5a2c898a6 113f9804bef90dae 1b710b35131c471b',
    '28db77f523047d84 32caab7b40c72493 3c9ebe0a15c9bebc 431d67c49c100d4c 4cc5d4becb3e42b6 597f299cfc657e2a 5fcb6fab3ad6faec 6c44198c4a475817',
  ].join(' '),
);
final _h512 = _words(
  '6a09e667f3bcc908 bb67ae8584caa73b 3c6ef372fe94f82b a54ff53a5f1d36f1 '
  '510e527fade682d1 9b05688c2b3e6c1f 1f83d9abfb41bd6b 5be0cd19137e2179',
);
final _h384 = _words(
  'cbbb9d5dc1059ed8 629a292a367cd507 9159015a3070dd17 152fecd8f70e5939 '
  '67332667ffc00b31 8eb44a8768581511 db0c2e0d64f98fa7 47b5481dbefa4fa4',
);

int _rotr64(int x, int n) => (x >>> n) | (x << (64 - n));

/// SHA-512, or SHA-384 with [bits] 384 (the Dart VM only: 64-bit ints).
Uint8List sha512(List<int> data, {int bits = 512}) {
  final h = List<int>.of(bits == 384 ? _h384 : _h512);
  final padded = _pad(data, 128, 16);
  final d = ByteData.sublistView(padded);
  final w = List<int>.filled(80, 0);
  for (var at = 0; at < padded.length; at += 128) {
    for (var i = 0; i < 16; i++) {
      w[i] = d.getInt64(at + 8 * i);
    }
    for (var i = 16; i < 80; i++) {
      final s0 = _rotr64(w[i - 15], 1) ^ _rotr64(w[i - 15], 8) ^ (w[i - 15] >>> 7);
      final s1 = _rotr64(w[i - 2], 19) ^ _rotr64(w[i - 2], 61) ^ (w[i - 2] >>> 6);
      w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    var a = h[0], b = h[1], c = h[2], dd = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
    for (var i = 0; i < 80; i++) {
      final s1 = _rotr64(e, 14) ^ _rotr64(e, 18) ^ _rotr64(e, 41);
      final ch = (e & f) ^ (~e & g);
      final t1 = hh + s1 + ch + _k512[i] + w[i];
      final s0 = _rotr64(a, 28) ^ _rotr64(a, 34) ^ _rotr64(a, 39);
      final maj = (a & b) ^ (a & c) ^ (b & c);
      final t2 = s0 + maj;
      hh = g;
      g = f;
      f = e;
      e = dd + t1;
      dd = c;
      c = b;
      b = a;
      a = t1 + t2;
    }
    h[0] += a;
    h[1] += b;
    h[2] += c;
    h[3] += dd;
    h[4] += e;
    h[5] += f;
    h[6] += g;
    h[7] += hh;
  }
  final out = ByteData(64);
  for (var i = 0; i < 8; i++) {
    out.setInt64(8 * i, h[i]);
  }
  return out.buffer.asUint8List(0, bits ~/ 8);
}

/// HMAC-SHA-256.
Uint8List hmacSha256(List<int> key, List<int> data) {
  var k = key.length > 64 ? sha256(key) : key;
  final block = Uint8List(64)..setRange(0, k.length, k);
  final inner = Uint8List(64 + data.length);
  final outer = Uint8List(64 + 32);
  for (var i = 0; i < 64; i++) {
    inner[i] = block[i] ^ 0x36;
    outer[i] = block[i] ^ 0x5c;
  }
  inner.setRange(64, inner.length, data);
  outer.setRange(64, 96, sha256(inner));
  return sha256(outer);
}

/// PBKDF2-HMAC-SHA-256, one 32-byte block.
Uint8List pbkdf2Sha256(List<int> password, List<int> salt, int iterations) {
  final first = Uint8List(salt.length + 4)
    ..setRange(0, salt.length, salt)
    ..[salt.length + 3] = 1;
  var u = hmacSha256(password, first);
  final out = Uint8List.fromList(u);
  for (var i = 1; i < iterations; i++) {
    u = hmacSha256(password, u);
    for (var j = 0; j < 32; j++) {
      out[j] ^= u[j];
    }
  }
  return out;
}

Uint8List utf8Bytes(String s) => Uint8List.fromList(utf8.encode(s));

// ------------------------------------------------- XChaCha20-Poly1305

const _sigma = [0x61707865, 0x3320646e, 0x79622d32, 0x6b206574];

void _rounds(List<int> s) {
  void q(int a, int b, int c, int d) {
    s[a] = (s[a] + s[b]) & _m32;
    s[d] = _rotl(s[d] ^ s[a], 16);
    s[c] = (s[c] + s[d]) & _m32;
    s[b] = _rotl(s[b] ^ s[c], 12);
    s[a] = (s[a] + s[b]) & _m32;
    s[d] = _rotl(s[d] ^ s[a], 8);
    s[c] = (s[c] + s[d]) & _m32;
    s[b] = _rotl(s[b] ^ s[c], 7);
  }

  for (var i = 0; i < 10; i++) {
    q(0, 4, 8, 12);
    q(1, 5, 9, 13);
    q(2, 6, 10, 14);
    q(3, 7, 11, 15);
    q(0, 5, 10, 15);
    q(1, 6, 11, 12);
    q(2, 7, 8, 13);
    q(3, 4, 9, 14);
  }
}

List<int> _state(List<int> key, List<int> words) {
  final k = ByteData.sublistView(Uint8List.fromList(key));
  final w = ByteData.sublistView(Uint8List.fromList(words));
  return [
    ..._sigma,
    for (var i = 0; i < 8; i++) k.getUint32(4 * i, Endian.little),
    for (var i = 0; i < 4; i++) w.getUint32(4 * i, Endian.little),
  ];
}

Uint8List _hchacha20(List<int> key, List<int> nonce16) {
  final s = _state(key, nonce16);
  _rounds(s);
  final out = ByteData(32);
  for (var i = 0; i < 4; i++) {
    out.setUint32(4 * i, s[i], Endian.little);
    out.setUint32(16 + 4 * i, s[12 + i], Endian.little);
  }
  return out.buffer.asUint8List();
}

Uint8List _chacha20(List<int> key, int counter, List<int> nonce12, List<int> data) {
  final words = Uint8List(16)..setRange(4, 16, nonce12);
  final init = _state(key, words);
  final out = Uint8List.fromList(data);
  final block = ByteData(64);
  for (var at = 0; at < data.length; at += 64) {
    init[12] = (counter + at ~/ 64) & _m32;
    final s = List<int>.of(init);
    _rounds(s);
    for (var i = 0; i < 16; i++) {
      block.setUint32(4 * i, (s[i] + init[i]) & _m32, Endian.little);
    }
    for (var i = 0; i < 64 && at + i < data.length; i++) {
      out[at + i] ^= block.getUint8(i);
    }
  }
  return out;
}

BigInt _leInt(List<int> b) {
  var n = BigInt.zero;
  for (var i = b.length - 1; i >= 0; i--) {
    n = (n << 8) | BigInt.from(b[i]);
  }
  return n;
}

Uint8List _poly1305(List<int> key, List<int> msg) {
  final r = _leInt(key.sublist(0, 16)) & BigInt.parse('0ffffffc0ffffffc0ffffffc0fffffff', radix: 16);
  final s = _leInt(key.sublist(16, 32));
  final p = (BigInt.one << 130) - BigInt.from(5);
  var acc = BigInt.zero;
  for (var at = 0; at < msg.length; at += 16) {
    final chunk = msg.sublist(at, at + 16 > msg.length ? msg.length : at + 16);
    acc = ((acc + _leInt(chunk) + (BigInt.one << (8 * chunk.length))) * r) % p;
  }
  var t = (acc + s) & ((BigInt.one << 128) - BigInt.one);
  final out = Uint8List(16);
  for (var i = 0; i < 16; i++) {
    out[i] = (t & BigInt.from(0xff)).toInt();
    t >>= 8;
  }
  return out;
}

int _pad16(int n) => (16 - n % 16) % 16;

Uint8List _tag(List<int> key, List<int> nonce12, List<int> aad, List<int> ct) {
  final otk = _chacha20(key, 0, nonce12, Uint8List(32));
  final mac = Uint8List(aad.length + _pad16(aad.length) + ct.length + _pad16(ct.length) + 16);
  mac.setRange(0, aad.length, aad);
  final at = aad.length + _pad16(aad.length);
  mac.setRange(at, at + ct.length, ct);
  final d = ByteData.sublistView(mac);
  d.setUint32(mac.length - 16, aad.length, Endian.little);
  d.setUint32(mac.length - 8, ct.length, Endian.little);
  return _poly1305(otk, mac);
}

(Uint8List, Uint8List) _xkey(List<int> key, List<int> nonce24) {
  final n = Uint8List(12)..setRange(4, 12, nonce24.sublist(16, 24));
  return (_hchacha20(key, nonce24.sublist(0, 16)), n);
}

/// XChaCha20-Poly1305: the ciphertext and its 16-byte tag.
Uint8List xseal(List<int> key, List<int> nonce24, List<int> aad, List<int> plaintext) {
  final (k, n) = _xkey(key, nonce24);
  final ct = _chacha20(k, 1, n, plaintext);
  return Uint8List(ct.length + 16)
    ..setRange(0, ct.length, ct)
    ..setRange(ct.length, ct.length + 16, _tag(k, n, aad, ct));
}

/// What [xseal] made, or null when it does not open.
Uint8List? xopen(List<int> key, List<int> nonce24, List<int> aad, List<int> sealed) {
  if (sealed.length < 16) return null;
  final (k, n) = _xkey(key, nonce24);
  final ct = sealed.sublist(0, sealed.length - 16);
  final want = _tag(k, n, aad, ct);
  var diff = 0;
  for (var i = 0; i < 16; i++) {
    diff |= want[i] ^ sealed[ct.length + i];
  }
  return diff == 0 ? _chacha20(k, 1, n, ct) : null;
}
