// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"crypto/rand"
	"crypto/subtle"
	"math/bits"
	"reflect"
	"unicode/utf8"
)

// ColumnKey encrypts a column's values before they are sent and decrypts
// them after they are read: the server stores bytea ciphertext and never
// holds the key.  Equality can be asked through a blind index stored beside
// it; nothing else can.  The format (1) is every driver's (nucleus DOCS.md
// section 11, Client-side encrypted columns):
//
//   - the keys: HMAC-SHA-256(master, "nucleus column 1 encrypt\0" + name)
//     and HMAC-SHA-256(master, "nucleus column 1 index\0" + name);
//   - a value: a type byte (0 bytes, 1 text, 2 an integer of 8 bytes) and
//     its bytes;
//   - a ciphertext: the byte 1, a random nonce of 24 bytes, the value under
//     XChaCha20-Poly1305 with the byte 1 authenticated beside it;
//   - a blind index: the first 16 bytes of HMAC-SHA-256 of the value.
//
// XChaCha20-Poly1305 is written here from RFC 8439 and
// draft-irtf-cfrg-xchacha: Go's standard library offers none.
type ColumnKey struct {
	encrypt, index [32]byte
}

const (
	columnFormat = 1
	nonceSize    = 24
	tagSize      = 16
	// BlindIndexSize is a blind index's length in bytes.
	BlindIndexSize = 16
)

// NewColumnKey makes the keys of the column called name ("users.email")
// from a master key of 32 bytes that the application keeps: a KMS's, a
// keychain's, never the database's.
func NewColumnKey(master []byte, name string) (*ColumnKey, error) {
	if len(master) != 32 {
		return nil, failure("22023", "a master key is 32 bytes")
	}
	k := &ColumnKey{}
	copy(k.encrypt[:], hmac256(master, []byte("nucleus column 1 encrypt\x00"), []byte(name)))
	copy(k.index[:], hmac256(master, []byte("nucleus column 1 index\x00"), []byte(name)))
	return k, nil
}

// String keeps the keys out of logs.
func (k *ColumnKey) String() string   { return "ColumnKey(..)" }
func (k *ColumnKey) GoString() string { return "ColumnKey(..)" }

// Encrypt encrypts a []byte, a string or an integer: the bytes to store, a
// fresh nonce each time.
func (k *ColumnKey) Encrypt(v any) ([]byte, error) {
	var nonce [nonceSize]byte
	rand.Read(nonce[:])
	return k.encryptWith(v, nonce[:])
}

func (k *ColumnKey) encryptWith(v any, nonce []byte) ([]byte, error) {
	plain, err := columnValue(v)
	if err != nil {
		return nil, err
	}
	out := append([]byte{columnFormat}, nonce...)
	return append(out, xseal(&k.encrypt, nonce, out[:1], plain)...), nil
}

// Decrypt is the value in sealed — a []byte, a string or an int64; nil
// stays nil.  An error when this key did not make it, or it was changed.
func (k *ColumnKey) Decrypt(sealed []byte) (any, error) {
	if sealed == nil {
		return nil, nil
	}
	refused := failure("22000", "an encrypted value this column's key does not open")
	if len(sealed) < 1+nonceSize+tagSize || sealed[0] != columnFormat {
		return nil, refused
	}
	plain, ok := xopen(&k.encrypt, sealed[1:1+nonceSize], sealed[:1], sealed[1+nonceSize:])
	if !ok || len(plain) == 0 {
		return nil, refused
	}
	switch kind, rest := plain[0], plain[1:]; {
	case kind == 0:
		return rest, nil
	case kind == 1 && utf8.Valid(rest):
		return string(rest), nil
	case kind == 2 && len(rest) == 8:
		return int64(le.Uint64(rest)), nil
	}
	return nil, failure("22000", "an encrypted value of no type known")
}

// BlindIndex is a value's blind index: equal values have equal ones, so
// WHERE email_index = $1 with it finds a value's rows.
func (k *ColumnKey) BlindIndex(v any) ([]byte, error) {
	plain, err := columnValue(v)
	if err != nil {
		return nil, err
	}
	return hmac256(k.index[:], plain)[:BlindIndexSize], nil
}

func columnValue(v any) ([]byte, error) {
	switch v := v.(type) {
	case []byte:
		return append([]byte{0}, v...), nil
	case string:
		return append([]byte{1}, v...), nil
	}
	if r := reflect.ValueOf(v); r.IsValid() && r.CanInt() {
		return le.AppendUint64([]byte{2}, uint64(r.Int())), nil
	}
	return nil, failure("22000", "an encrypted column holds bytes, text or an integer, not a %T", v)
}

func quarter(s *[16]uint32, a, b, c, d int) {
	s[a] += s[b]
	s[d] = bits.RotateLeft32(s[d]^s[a], 16)
	s[c] += s[d]
	s[b] = bits.RotateLeft32(s[b]^s[c], 12)
	s[a] += s[b]
	s[d] = bits.RotateLeft32(s[d]^s[a], 8)
	s[c] += s[d]
	s[b] = bits.RotateLeft32(s[b]^s[c], 7)
}

func chachaRounds(s *[16]uint32) {
	for range 10 {
		for i := range 4 {
			quarter(s, i, 4+i, 8+i, 12+i)
		}
		for i := range 4 {
			quarter(s, i, 4+(i+1)%4, 8+(i+2)%4, 12+(i+3)%4)
		}
	}
}

// chachaState is the key and the 16 bytes after it (counter and nonce).
func chachaState(key *[32]byte, tail []byte) (s [16]uint32) {
	s[0], s[1], s[2], s[3] = 0x61707865, 0x3320646e, 0x79622d32, 0x6b206574
	for i := range 8 {
		s[4+i] = le.Uint32(key[4*i:])
	}
	for i := range 4 {
		s[12+i] = le.Uint32(tail[4*i:])
	}
	return s
}

func hchacha20(key *[32]byte, nonce []byte) (out [32]byte) {
	s := chachaState(key, nonce)
	chachaRounds(&s)
	for i := range 4 {
		le.PutUint32(out[4*i:], s[i])
		le.PutUint32(out[16+4*i:], s[12+i])
	}
	return out
}

// chacha20 is data under the key stream from block counter on.
func chacha20(key *[32]byte, counter uint32, nonce *[12]byte, data []byte) []byte {
	var tail [16]byte
	copy(tail[4:], nonce[:])
	out := make([]byte, len(data))
	var block [64]byte
	for at := 0; at < len(data); at += 64 {
		le.PutUint32(tail[:], counter)
		counter++
		start := chachaState(key, tail[:])
		s := start
		chachaRounds(&s)
		for i := range s {
			le.PutUint32(block[4*i:], s[i]+start[i])
		}
		subtle.XORBytes(out[at:], data[at:min(at+64, len(data))], block[:])
	}
	return out
}

// poly1305 is the one-time authenticator of RFC 8439 over parts, each
// padded to 16 bytes as the AEAD has them.  The accumulator h is kept in
// three words below 2^131, multiplied by r modulo 2^130 - 5; no step
// branches on what it holds.
func poly1305(key *[32]byte, parts ...[]byte) (tag [16]byte) {
	r0 := le.Uint64(key[0:]) & 0x0ffffffc0fffffff
	r1 := le.Uint64(key[8:]) & 0x0ffffffc0ffffffc
	// 2^130 is 5: r1's product with a word that stands 2^128 higher is that
	// of 5/4 r1 (r1 is a multiple of 4).
	s1 := r1 + r1>>2
	var h0, h1, h2 uint64
	var block [16]byte
	for _, p := range parts {
		for len(p) > 0 {
			block = [16]byte{}
			p = p[copy(block[:], p):]
			var c uint64
			h0, c = bits.Add64(h0, le.Uint64(block[0:]), 0)
			h1, c = bits.Add64(h1, le.Uint64(block[8:]), c)
			h2 += c + 1

			hi00, lo00 := bits.Mul64(h0, r0)
			hi01, lo01 := bits.Mul64(h1, s1)
			d0, c := bits.Add64(lo00, lo01, 0)
			d0hi, _ := bits.Add64(hi00, hi01, c)

			hi10, lo10 := bits.Mul64(h0, r1)
			hi11, lo11 := bits.Mul64(h1, r0)
			d1, c := bits.Add64(lo10, lo11, 0)
			d1hi, _ := bits.Add64(hi10, hi11, c)
			d1, c = bits.Add64(d1, h2*s1, 0)
			d1hi += c
			d1, c = bits.Add64(d1, d0hi, 0)
			d1hi += c

			d2 := h2*r0 + d1hi
			// What is past 2^130 comes back five times.
			h2 = d2 & 3
			h0, c = bits.Add64(d0, d2&^3, 0)
			h1, c = bits.Add64(d1, 0, c)
			h2 += c
			h0, c = bits.Add64(h0, d2>>2, 0)
			h1, c = bits.Add64(h1, 0, c)
			h2 += c
		}
	}
	// h modulo 2^130 - 5: h + 5 when that reaches 2^130.
	t0, c := bits.Add64(h0, 5, 0)
	t1, c := bits.Add64(h1, 0, c)
	take := -((h2 + c) >> 2)
	h0 ^= take & (h0 ^ t0)
	h1 ^= take & (h1 ^ t1)
	h0, c = bits.Add64(h0, le.Uint64(key[16:]), 0)
	h1, _ = bits.Add64(h1, le.Uint64(key[24:]), c)
	le.PutUint64(tag[0:], h0)
	le.PutUint64(tag[8:], h1)
	return tag
}

func aeadTag(key *[32]byte, nonce *[12]byte, aad, sealed []byte) [16]byte {
	one := [32]byte(chacha20(key, 0, nonce, make([]byte, 32)))
	lengths := le.AppendUint64(le.AppendUint64(nil, uint64(len(aad))), uint64(len(sealed)))
	return poly1305(&one, aad, sealed, lengths)
}

func xkey(key *[32]byte, nonce []byte) (sub [32]byte, rest [12]byte) {
	copy(rest[4:], nonce[16:24])
	return hchacha20(key, nonce[:16]), rest
}

// xseal is XChaCha20-Poly1305: the ciphertext, then its tag.
func xseal(key *[32]byte, nonce, aad, plain []byte) []byte {
	sub, n := xkey(key, nonce)
	out := chacha20(&sub, 1, &n, plain)
	tag := aeadTag(&sub, &n, aad, out)
	return append(out, tag[:]...)
}

func xopen(key *[32]byte, nonce, aad, sealed []byte) ([]byte, bool) {
	sub, n := xkey(key, nonce)
	body, got := sealed[:len(sealed)-tagSize], sealed[len(sealed)-tagSize:]
	tag := aeadTag(&sub, &n, aad, body)
	if subtle.ConstantTimeCompare(tag[:], got) != 1 {
		return nil, false
	}
	return chacha20(&sub, 1, &n, body), true
}
