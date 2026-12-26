// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"math"
)

// Batches is a result as columnar batches, read as they arrive: Next, then
// Batch; after the loop Err.
type Batches struct {
	rows  *Rows
	batch *Batch
}

// QueryBatches runs one statement and returns its result as batches of rows
// rows (0: DefaultBatch), a buffer per column: a column of a million numbers
// without a value made for each.  As with Query, another statement on the
// connection stops it (ErrStopped).
func (c *Conn) QueryBatches(ctx context.Context, rows int, sql string, params ...any) (*Batches, error) {
	if rows <= 0 {
		rows = DefaultBatch
	}
	r, err := c.open(ctx, sql, params, formatColumnar, rows, false)
	if err != nil {
		return nil, err
	}
	return &Batches{rows: r}, nil
}

// Next goes on to the next batch; false at the end, or at an error (Err).
func (b *Batches) Next() bool {
	b.batch = nil
	if !b.rows.Next() {
		return false
	}
	batch, err := parseBatch(b.rows.columns, b.rows.body)
	if err != nil {
		b.rows.Close()
		b.rows.err = err
		return false
	}
	b.batch = batch
	return true
}

// Batch is the current one.
func (b *Batches) Batch() *Batch { return b.batch }

func (b *Batches) Err() error        { return b.rows.err }
func (b *Batches) Columns() []Column { return b.rows.columns }
func (b *Batches) Command() string   { return b.rows.command }
func (b *Batches) Count() int64      { return b.rows.count }
func (b *Batches) Close() error      { return b.rows.Close() }

// Batch is some of a result's rows, a buffer per column.
type Batch struct {
	columns []Column
	rows    int
	cols    []ColumnBatch
}

// Len is how many rows it holds.
func (b *Batch) Len() int { return b.rows }

// Column is the i'th column's values.
func (b *Batch) Column(i int) *ColumnBatch { return &b.cols[i] }

// ColumnNamed is a column's values by its name, nil when there is none.
func (b *Batch) ColumnNamed(name string) *ColumnBatch {
	for i := range b.columns {
		if b.columns[i].Name == name {
			return &b.cols[i]
		}
	}
	return nil
}

// Row is a row's values, as Rows.Values has them.
func (b *Batch) Row(i int) []any {
	row := make([]any, len(b.cols))
	for k := range b.cols {
		row[k] = b.cols[k].Value(i)
	}
	return row
}

// ColumnBatch is one column of a batch.
type ColumnBatch struct {
	column  *Column
	rows    int
	valid   []byte // a bit a row; nil: no NULLs
	offsets []byte
	data    []byte
}

func parseBatch(columns []Column, body []byte) (*Batch, error) {
	r := reader{b: body}
	align := func() { r.take((len(r.b) - len(body)) & 7) }
	n := uint64(r.u32())
	if n > maxFrame {
		return nil, malformed("a batch")
	}
	b := &Batch{columns: columns, rows: int(n), cols: make([]ColumnBatch, len(columns))}
	for i := range columns {
		c := &b.cols[i]
		c.column, c.rows = &columns[i], b.rows
		if r.u8() != 0 {
			align()
			c.valid = r.take((b.rows + 7) / 8)
		}
		align()
		if w := columns[i].width(); w > 0 {
			c.data = r.take(b.rows * w)
		} else if c.offsets = r.take(4 * (b.rows + 1)); r.err == nil {
			last := uint32(0)
			for k := 0; k <= b.rows; k++ {
				o := le.Uint32(c.offsets[4*k:])
				if o < last {
					return nil, malformed("a batch's offsets")
				}
				last = o
			}
			align()
			c.data = r.take(int(last))
		}
		align()
	}
	return b, r.err
}

// Column says which it is.
func (c *ColumnBatch) Column() Column { return *c.column }

// Len is how many rows it holds, NULLs included.
func (c *ColumnBatch) Len() int { return c.rows }

// HasNulls reports whether any may be NULL.
func (c *ColumnBatch) HasNulls() bool { return c.valid != nil }

// IsNull reports whether row i is NULL.
func (c *ColumnBatch) IsNull(i int) bool { return c.valid != nil && c.valid[i/8]>>(i%8)&1 == 0 }

// Bytes is row i as the batch holds it, not copied: a text's UTF-8, a
// bytea's bytes, a vector's float32s, a fixed width's slot.
func (c *ColumnBatch) Bytes(i int) []byte {
	if w := c.column.width(); w > 0 {
		return c.data[i*w : (i+1)*w : (i+1)*w]
	}
	from, to := le.Uint32(c.offsets[4*i:]), le.Uint32(c.offsets[4*i+4:])
	return c.data[from:to:to]
}

// Value is row i as Rows.Values has it.
func (c *ColumnBatch) Value(i int) any {
	if c.IsNull(i) {
		return nil
	}
	slot := c.Bytes(i)
	switch c.column.tag {
	case tagBool, tagBigint, tagDouble, tagNumeric, tagDate, tagTimestamp, tagTimestamptz, tagInterval,
		tagSmallint, tagInteger, tagReal, tagTime, tagInet, tagCidr:
		r := reader{b: append([]byte{c.column.tag}, slot...)}
		return r.value()
	case tagArray:
		r := reader{b: slot}
		return r.value()
	case tagExt:
		return extValue(c.column.Type, slot)
	case tagBytea:
		return slot
	}
	return string(slot)
}

func fixed[T any](c *ColumnBatch, read func([]byte) T, tags ...uint8) ([]T, bool) {
	for _, t := range tags {
		if c.column.tag == t {
			w := c.column.width()
			out := make([]T, c.rows)
			for i := range out {
				out[i] = read(c.data[i*w:])
			}
			return out, true
		}
	}
	return nil, false
}

// Int64s is a smallint, integer or bigint column's values, a NULL's zero
// (IsNull); false for a column of another type.
func (c *ColumnBatch) Int64s() ([]int64, bool) {
	switch c.column.tag {
	case tagSmallint:
		return fixed(c, func(b []byte) int64 { return int64(int16(le.Uint16(b))) }, tagSmallint)
	case tagInteger:
		return fixed(c, func(b []byte) int64 { return int64(int32(le.Uint32(b))) }, tagInteger)
	}
	return fixed(c, func(b []byte) int64 { return int64(le.Uint64(b)) }, tagBigint)
}

// Int32s is an integer column's values.
func (c *ColumnBatch) Int32s() ([]int32, bool) {
	return fixed(c, func(b []byte) int32 { return int32(le.Uint32(b)) }, tagInteger)
}

// Float64s is a real or double precision column's values.
func (c *ColumnBatch) Float64s() ([]float64, bool) {
	if c.column.tag == tagReal {
		return fixed(c, func(b []byte) float64 { return float64(math.Float32frombits(le.Uint32(b))) }, tagReal)
	}
	return fixed(c, func(b []byte) float64 { return math.Float64frombits(le.Uint64(b)) }, tagDouble)
}

// Float32s is a real column's values, or a vector column's components one
// vector after another (their number a row is the vectors' dimensions, when
// all have the same and none is NULL).
func (c *ColumnBatch) Float32s() ([]float32, bool) {
	if c.column.tag == tagExt && c.column.Type == "vector" {
		return vectorOf(c.data)
	}
	return fixed(c, func(b []byte) float32 { return math.Float32frombits(le.Uint32(b)) }, tagReal)
}

// Bools is a boolean column's values.
func (c *ColumnBatch) Bools() ([]bool, bool) {
	return fixed(c, func(b []byte) bool { return b[0] != 0 }, tagBool)
}
