// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"errors"
	"io"
	"math"
	"strings"
	"time"
)

// CopyIn runs COPY … FROM STDIN with data, in the text or CSV format sql
// names, and returns the rows stored.  The load is one statement: a bad row
// stores nothing (its error names the line).  Once ctx ends no more of data
// is sent; a Read of data under way is waited for.
func (c *Conn) CopyIn(ctx context.Context, sql string, data io.Reader) (int64, error) {
	return c.copyIn(ctx, sql, func(q *request, _ []Column) error {
		buf := make([]byte, 5+1<<16)
		buf[0] = 'd'
		for {
			if err := ctx.Err(); err != nil {
				return err
			}
			n, err := data.Read(buf[5:])
			if n > 0 {
				le.PutUint32(buf[1:], uint32(n))
				if err := q.write(buf[:5+n]); err != nil {
					return err
				}
			}
			if err == io.EOF {
				return nil
			}
			if err != nil {
				return err
			}
		}
	})
}

// copyIn runs a COPY, its data sent by send once the server takes it.
func (c *Conn) copyIn(ctx context.Context, sql string, send func(*request, []Column) error) (count int64, err error) {
	err = c.run(ctx, sql, nil, formatTyped, 0, func(q *request) (bool, error) {
		defer q.end()
		var failed, own error
		begun := false
		for {
			kind, body, err := q.read()
			if err != nil {
				return false, err
			}
			r := reader{b: body}
			switch kind {
			case 'I':
				columns := r.columns()
				if r.err != nil {
					break
				}
				begun = true
				if own = send(q, columns); c.broken {
					return false, own
				}
				end := message('e', nil)
				if own != nil {
					// Given up: the server stores nothing.
					why := own.Error()
					end = message('f', putStr(nil, "the client could not send its data: "+why[:min(len(why), 1000)]))
				}
				if err := q.write(end); err != nil {
					return false, err
				}
			case 'K':
				r.str()
				count = int64(r.u64())
			case 'E':
				failed = q.serverError(body)
			case 'C', 'D':
			case 'R':
				if err := q.ready(body); err != nil {
					return false, err
				}
				if own != nil {
					return false, own
				}
				return !begun, failed
			default:
				r.err = unexpected(kind)
			}
			if r.err != nil {
				return false, q.broke(r.err)
			}
		}
	})
	if err != nil {
		return 0, err
	}
	return count, nil
}

// Load stores rows in table by one COPY, as columnar batches: the fastest
// way in.  columns names the table's columns the rows fill (none: every one,
// in order).  A value goes as its column's type when it fits it, else it is
// an error; a bad row stores nothing.  It returns the rows stored.
func (c *Conn) Load(ctx context.Context, table string, columns []string, rows [][]any) (int64, error) {
	sql := "COPY " + quoteTable(table)
	if len(columns) > 0 {
		quoted := make([]string, len(columns))
		for i, n := range columns {
			quoted[i] = quoteIdent(n)
		}
		sql += " (" + strings.Join(quoted, ", ") + ")"
	}
	return c.copyIn(ctx, sql+" FROM STDIN", func(q *request, into []Column) error {
		b := newBatchBuilder(into)
		for i, row := range rows {
			if err := b.add(row); err != nil {
				var e *Error
				if errors.As(err, &e) {
					err = &Error{Code: e.Code, Message: failure("", "row %d: %s", i, e.Message).Message, cause: err}
				}
				return err
			}
			if b.rows == DefaultBatch || b.size > 4<<20 || i == len(rows)-1 {
				if err := ctx.Err(); err != nil {
					return err
				}
				msg, err := b.finish()
				if err != nil {
					return err
				}
				if err := q.write(msg); err != nil {
					return err
				}
			}
		}
		return nil
	})
}

// width is a fixed-width column's slot in a columnar batch, 0 for the
// others.
func (c *Column) width() int {
	switch c.tag {
	case tagBool:
		return 1
	case tagSmallint:
		return 2
	case tagInteger, tagReal, tagDate:
		return 4
	case tagBigint, tagDouble, tagTimestamp, tagTimestamptz, tagTime:
		return 8
	case tagInterval:
		return 16
	case tagNumeric:
		return 17
	case tagExt:
		if c.Type == "uuid" {
			return 16
		}
	}
	return 0
}

// batchBuilder gathers rows into a columnar batch (DOCS.md section 10,
// Columnar results).
type batchBuilder struct {
	columns []Column
	cols    []columnBuilder
	rows    int
	size    int
}

type columnBuilder struct {
	valid   []byte
	nulls   bool
	offsets []uint32
	data    []byte
}

func newBatchBuilder(columns []Column) *batchBuilder {
	return &batchBuilder{columns: columns, cols: make([]columnBuilder, len(columns))}
}

func (b *batchBuilder) add(row []any) error {
	if len(row) != len(b.columns) {
		return failure("22000", "%d values for %d columns", len(row), len(b.columns))
	}
	b.size = 0
	for i, v := range row {
		c, column := &b.cols[i], &b.columns[i]
		w := column.width()
		slot, err := slotOf(column, v)
		if err != nil {
			return err
		}
		if b.rows%8 == 0 {
			c.valid = append(c.valid, 0)
		}
		if slot == nil {
			c.nulls = true
			slot = make([]byte, w)
		} else {
			c.valid[b.rows/8] |= 1 << (b.rows % 8)
		}
		if w == 0 {
			if len(c.data)+len(slot) > maxFrame {
				return failure("54000", "column %q: a batch past 1 GiB", column.Name)
			}
			c.offsets = append(c.offsets, uint32(len(c.data)))
		}
		c.data = append(c.data, slot...)
		b.size += len(c.data) + 4*len(c.offsets)
	}
	b.rows++
	return nil
}

// finish writes the B message and starts the next batch.
func (b *batchBuilder) finish() ([]byte, error) {
	out := le.AppendUint32(frame(nil, 'B'), uint32(b.rows))
	pad := func() {
		for (len(out)-5)%8 != 0 {
			out = append(out, 0)
		}
	}
	for i := range b.cols {
		c := &b.cols[i]
		if c.nulls {
			out = append(out, 1)
			pad()
			out = append(out, c.valid...)
		} else {
			out = append(out, 0)
		}
		pad()
		if b.columns[i].width() == 0 {
			for _, o := range append(c.offsets, uint32(len(c.data))) {
				out = le.AppendUint32(out, o)
			}
			pad()
		}
		out = append(out, c.data...)
		pad()
	}
	*b = *newBatchBuilder(b.columns)
	return endFrame(out, 0)
}

// slotOf is a value's bytes in a column of a batch, nil for a NULL.
func slotOf(c *Column, v any) ([]byte, error) {
	enc, err := appendValue(nil, v)
	if err != nil {
		return nil, err
	}
	tag, payload := enc[0], enc[1:]
	bad := func() ([]byte, error) {
		return nil, failure("22000", "a %T cannot be sent as column %q (%s)", v, c.Name, c.Type)
	}
	outOfRange := func() ([]byte, error) {
		return nil, failure("22003", "%v is out of range for column %q (%s)", v, c.Name, c.Type)
	}
	var whole int64
	isWhole := true
	switch tag {
	case tagNull:
		return nil, nil
	case tagBigint:
		whole = int64(le.Uint64(payload))
	case tagInteger:
		whole = int64(int32(le.Uint32(payload)))
	case tagSmallint:
		whole = int64(int16(le.Uint16(payload)))
	default:
		isWhole = false
	}
	switch c.tag {
	case tagSmallint, tagInteger, tagBigint:
		if !isWhole {
			return bad()
		}
		switch {
		case c.tag == tagSmallint && int64(int16(whole)) != whole, c.tag == tagInteger && int64(int32(whole)) != whole:
			return outOfRange()
		}
		return le.AppendUint64(nil, uint64(whole))[:c.width()], nil
	case tagReal, tagDouble:
		var f float64
		switch {
		case isWhole:
			f = float64(whole)
		case tag == tagDouble:
			f = math.Float64frombits(le.Uint64(payload))
		case tag == tagReal:
			if c.tag == tagReal {
				return payload, nil
			}
			f = float64(math.Float32frombits(le.Uint32(payload)))
		default:
			return bad()
		}
		if c.tag == tagDouble {
			return le.AppendUint64(nil, math.Float64bits(f)), nil
		}
		if math.IsInf(float64(float32(f)), 0) && !math.IsInf(f, 0) {
			return outOfRange()
		}
		return le.AppendUint32(nil, math.Float32bits(float32(f))), nil
	case tagNumeric:
		var n Numeric
		switch {
		case tag == tagNumeric:
			return payload, nil
		case isWhole:
			n = numericOf(whole)
		default:
			if err := assign(&n, v); err != nil {
				return bad()
			}
		}
		enc, _ := appendValue(nil, n)
		return enc[1:], nil
	case tagDate, tagTimestamp, tagTimestamptz:
		if tag == c.tag {
			return payload, nil
		}
		var t time.Time
		switch tag {
		case tagDate:
			t = dateOfDays(int32(le.Uint32(payload))).Time()
		case tagTimestamp, tagTimestamptz:
			// An instant in UTC, as a session's zone is unless it is set.
			t = timeOfMicros(int64(le.Uint64(payload)))
		default:
			return bad()
		}
		if c.tag == tagDate {
			n, err := DateOf(t).days()
			return le.AppendUint32(nil, uint32(n)), err
		}
		us, err := microsOf(t)
		return le.AppendUint64(nil, uint64(us)), err
	case tagBool, tagInterval, tagTime:
		if tag != c.tag {
			return bad()
		}
		return payload, nil
	case tagBytea, tagText, tagChar, tagEnum, tagNull:
		want := byte(tagText)
		if c.tag == tagBytea {
			want = tagBytea
		}
		if tag != want {
			return bad()
		}
		return payload[4:], nil
	case tagInet, tagCidr:
		if tag != tagInet && tag != tagCidr {
			return bad()
		}
		return payload, nil
	case tagArray:
		if tag != tagArray {
			return bad()
		}
		return enc, nil
	case tagExt:
		r := reader{b: payload}
		switch {
		case tag == tagExt && r.str() == c.Type:
			return notNil(r.bytes()), nil
		case tag == tagText && c.Type == "json":
			return payload[4:], nil
		case tag == tagText && c.Type == "uuid":
			u, err := ParseUUID(string(payload[4:]))
			return u[:], err
		}
	}
	return bad()
}

func notNil(b []byte) []byte {
	if b == nil {
		return []byte{}
	}
	return b
}
