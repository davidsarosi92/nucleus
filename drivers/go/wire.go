// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bufio"
	"bytes"
	"encoding/binary"
	"io"
	"strings"
)

// The protocol's frames (DOCS.md section 10): a kind, a u32 length, the
// body; every integer little-endian, a string its u32 length and UTF-8.

var le = binary.LittleEndian

// maxFrame is the longest body the protocol has.
const maxFrame = 1 << 30

func putStr(b []byte, s string) []byte {
	b = le.AppendUint32(b, uint32(len(s)))
	return append(b, s...)
}

func putBytes(b, s []byte) []byte {
	b = le.AppendUint32(b, uint32(len(s)))
	return append(b, s...)
}

// frame starts a message in b, its length filled in by endFrame.
func frame(b []byte, kind byte) []byte { return append(b, kind, 0, 0, 0, 0) }

// endFrame fills in the length of the message begun at start.
func endFrame(b []byte, start int) ([]byte, error) {
	n := len(b) - start - 5
	if n > maxFrame {
		return nil, failure("54000", "a message of %d bytes: the protocol's limit is 1 GiB", n)
	}
	le.PutUint32(b[start+1:], uint32(n))
	return b, nil
}

// message is a whole one, its body known to be short.
func message(kind byte, body []byte) []byte {
	b, _ := endFrame(append(frame(make([]byte, 0, 5+len(body)), kind), body...), 0)
	return b
}

// readMessage reads one frame.  Its length is the server's word: a long
// one's memory is taken as its bytes come.
func readMessage(r *bufio.Reader) (byte, []byte, error) {
	var head [5]byte
	if _, err := io.ReadFull(r, head[:]); err != nil {
		return 0, nil, err
	}
	n := le.Uint32(head[1:])
	if n > maxFrame {
		return 0, nil, malformed("a frame past 1 GiB")
	}
	if n <= 1<<20 {
		body := make([]byte, n)
		_, err := io.ReadFull(r, body)
		return head[0], body, err
	}
	var buf bytes.Buffer
	_, err := io.CopyN(&buf, r, int64(n))
	return head[0], buf.Bytes(), err
}

func malformed(what string) error {
	return failure("08P01", "malformed message from the server: %s", what)
}

// reader reads a message's fields; the first one missing sets err, and
// everything after reads as zero.
type reader struct {
	b   []byte
	err error
}

func (r *reader) take(n int) []byte {
	if r.err != nil {
		return nil
	}
	if n < 0 || n > len(r.b) {
		r.err = malformed("too short")
		r.b = nil
		return nil
	}
	s := r.b[:n:n]
	r.b = r.b[n:]
	return s
}

func (r *reader) u8() uint8 {
	if s := r.take(1); s != nil {
		return s[0]
	}
	return 0
}

func (r *reader) u16() uint16 {
	if s := r.take(2); s != nil {
		return le.Uint16(s)
	}
	return 0
}

func (r *reader) u32() uint32 {
	if s := r.take(4); s != nil {
		return le.Uint32(s)
	}
	return 0
}

func (r *reader) u64() uint64 {
	if s := r.take(8); s != nil {
		return le.Uint64(s)
	}
	return 0
}

func (r *reader) bytes() []byte { return r.take(int(r.u32())) }
func (r *reader) str() string   { return string(r.bytes()) }

// Column is a result's column.
type Column struct {
	Name string
	Type string // "bigint", "text[]", an enum's or a registered type's name, …

	tag  uint8
	elem uint8 // an array's element's
}

// The protocol's type and value tags.
const (
	tagNull        = 0
	tagBool        = 1
	tagBigint      = 2
	tagDouble      = 3
	tagText        = 4
	tagNumeric     = 5
	tagDate        = 6
	tagTimestamp   = 7
	tagTimestamptz = 8
	tagInterval    = 9
	tagArray       = 10
	tagExt         = 11
	tagSmallint    = 12
	tagInteger     = 13
	tagReal        = 14
	tagBytea       = 15
	tagTime        = 16
	tagChar        = 17
	tagInet        = 18
	tagCidr        = 19
	tagEnum        = 20
)

var typeNames = [...]string{
	"unknown", "boolean", "bigint", "double precision", "text", "numeric", "date", "timestamp",
	"timestamptz", "interval", "array", "", "smallint", "integer", "real", "bytea", "time",
	"character", "inet", "cidr",
}

func typeName(tag uint8) string {
	if int(tag) < len(typeNames) && typeNames[tag] != "" {
		return typeNames[tag]
	}
	return "unknown"
}

// columns reads a C (or I) message.
func (r *reader) columns() []Column {
	n := int(r.u16())
	out := make([]Column, 0, min(n, len(r.b)/5))
	for i := 0; i < n && r.err == nil; i++ {
		c := Column{Name: r.str(), tag: r.u8()}
		switch c.tag {
		case tagArray:
			// (A tag alone, no name: the server says text for an array of
			// uuid or another registered type, whose values tell.)
			c.elem = r.u8()
			c.Type = typeName(c.elem) + "[]"
		case tagExt, tagEnum:
			c.Type = r.str()
		default:
			c.Type = typeName(c.tag)
		}
		out = append(out, c)
	}
	return out
}

// quoteIdent writes a name as SQL takes it.
func quoteIdent(name string) string { return `"` + strings.ReplaceAll(name, `"`, `""`) + `"` }

// quoteTable is quoteIdent for a table's name, schema.table each quoted.
func quoteTable(name string) string {
	if strings.Contains(name, `"`) {
		return quoteIdent(name)
	}
	parts := strings.Split(name, ".")
	for i, p := range parts {
		parts[i] = quoteIdent(p)
	}
	return strings.Join(parts, ".")
}
