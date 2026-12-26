// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bytes"
	"cmp"
	"database/sql/driver"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"math/big"
	"math/bits"
	"net/netip"
	"slices"
	"strconv"
	"strings"
	"time"
)

// The types a value has when Go has none that says the same.  Each is also
// an sql.Scanner, from its own type or its text, so database/sql's Scan
// fills it.

const (
	secondsTo2000 = 946_684_800 // 2000-01-01, the protocol's epoch, from 1970's
	dayMicros     = 86_400_000_000
)

// Numeric is an exact decimal: a whole number of up to 38 digits (128 bits)
// and how many of its digits are after the point.  1.5 and 1.50 are
// different Numerics (their scale is kept) that Cmp finds equal.
type Numeric struct {
	hi    int64
	lo    uint64
	scale uint8
}

// NewNumeric is mantissa × 10^-scale.
func NewNumeric(mantissa *big.Int, scale int) (Numeric, error) {
	m := mantissa
	if scale < 0 {
		if scale < -40 {
			return Numeric{}, failure("22003", "a numeric value out of range")
		}
		m = new(big.Int).Mul(m, new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(-scale)), nil))
		scale = 0
	}
	abs := new(big.Int).Abs(m)
	if scale > math.MaxUint8 || abs.BitLen() > 127 {
		return Numeric{}, failure("22003", "a numeric value out of range")
	}
	var b [16]byte
	abs.FillBytes(b[:])
	hi, lo := be64(b[:8]), be64(b[8:])
	if m.Sign() < 0 {
		var carry uint64
		lo, carry = bits.Add64(^lo, 1, 0)
		hi, _ = bits.Add64(^hi, 0, carry)
	}
	return Numeric{int64(hi), lo, uint8(scale)}, nil
}

func be64(b []byte) uint64 {
	var v uint64
	for _, x := range b {
		v = v<<8 | uint64(x)
	}
	return v
}

// ParseNumeric reads "-12.50" or "1.25e3".
func ParseNumeric(s string) (Numeric, error) {
	bad := func() (Numeric, error) { return Numeric{}, failure("22P02", "not a numeric value: %q", s) }
	num, exp := s, 0
	if i := strings.IndexAny(s, "eE"); i >= 0 {
		e, err := strconv.Atoi(s[i+1:])
		if err != nil || e > 10_000 || e < -10_000 {
			return bad()
		}
		num, exp = s[:i], e
	}
	whole, frac, _ := strings.Cut(num, ".")
	digits := whole + frac
	unsigned := strings.TrimLeft(whole, "+-") + frac
	if unsigned == "" || len(digits)-len(unsigned) > 1 || len(digits) > 1000 ||
		strings.Trim(unsigned, "0123456789") != "" {
		return bad()
	}
	m, ok := new(big.Int).SetString(digits, 10)
	if !ok {
		return bad()
	}
	return NewNumeric(m, len(frac)-exp)
}

// Mantissa is the number without its point: 12.50's is 1250.
func (n Numeric) Mantissa() *big.Int {
	m := new(big.Int).Lsh(big.NewInt(n.hi), 64)
	return m.Add(m, new(big.Int).SetUint64(n.lo))
}

// Scale is how many digits are after the point.
func (n Numeric) Scale() int { return int(n.scale) }

// Rat is the exact value.
func (n Numeric) Rat() *big.Rat {
	return new(big.Rat).SetFrac(n.Mantissa(), new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(n.scale)), nil))
}

// Float64 is the nearest float64.
func (n Numeric) Float64() float64 {
	f, _ := strconv.ParseFloat(n.String(), 64)
	return f
}

// Cmp compares the values: -1, 0 or +1.
func (n Numeric) Cmp(o Numeric) int {
	if n.scale == o.scale {
		if c := cmp.Compare(n.hi, o.hi); c != 0 {
			return c
		}
		return cmp.Compare(n.lo, o.lo)
	}
	return n.Rat().Cmp(o.Rat())
}

func (n Numeric) String() string {
	var s string
	if n.hi == int64(n.lo)>>63 {
		s = strconv.FormatInt(int64(n.lo), 10)
	} else {
		s = n.Mantissa().String()
	}
	if n.scale == 0 {
		return s
	}
	digits, negative := strings.CutPrefix(s, "-")
	if missing := int(n.scale) + 1 - len(digits); missing > 0 {
		digits = strings.Repeat("0", missing) + digits
	}
	at := len(digits) - int(n.scale)
	s = digits[:at] + "." + digits[at:]
	if negative {
		s = "-" + s
	}
	return s
}

func (n Numeric) MarshalText() ([]byte, error) { return []byte(n.String()), nil }
func (n *Numeric) UnmarshalText(b []byte) (err error) {
	*n, err = ParseNumeric(string(b))
	return err
}

// Scan implements sql.Scanner.
func (n *Numeric) Scan(src any) error {
	switch v := src.(type) {
	case int64:
		*n = numericOf(v)
		return nil
	case float64:
		return n.UnmarshalText([]byte(strconv.FormatFloat(v, 'g', -1, 64)))
	}
	return scanText(src, n, ParseNumeric)
}

// Value implements driver.Valuer, for other drivers (this one sends the
// type itself).
func (n Numeric) Value() (driver.Value, error) { return n.String(), nil }

func numericOf(v int64) Numeric { return Numeric{hi: v >> 63, lo: uint64(v)} }

// scanText is Scan of a type with a text form.
func scanText[T any](src any, dst *T, parse func(string) (T, error)) error {
	var err error
	switch v := src.(type) {
	case T:
		*dst = v
	case string:
		*dst, err = parse(v)
	case []byte:
		*dst, err = parse(string(v))
	case nil:
		err = failure("", "a NULL does not fit a %T: scan into a pointer to one", *dst)
	default:
		err = failure("", "a %T does not fit a %T", src, *dst)
	}
	return err
}

// Date is a day of the calendar.
type Date struct {
	Year  int
	Month time.Month
	Day   int
}

// DateOf is t's day, where t is.
func DateOf(t time.Time) Date {
	y, m, d := t.Date()
	return Date{y, m, d}
}

// Time is the day's midnight in UTC.
func (d Date) Time() time.Time { return time.Date(d.Year, d.Month, d.Day, 0, 0, 0, 0, time.UTC) }

func (d Date) String() string { return d.Time().Format("2006-01-02") }

func (d Date) MarshalText() ([]byte, error) { return []byte(d.String()), nil }
func (d *Date) UnmarshalText(b []byte) (err error) {
	*d, err = parseDate(string(b))
	return err
}

func parseDate(s string) (Date, error) {
	t, err := time.Parse("2006-01-02", s)
	if err != nil {
		return Date{}, failure("22007", "not a date: %q", s)
	}
	return DateOf(t), nil
}

// Scan implements sql.Scanner.
func (d *Date) Scan(src any) error {
	if t, ok := src.(time.Time); ok {
		*d = DateOf(t)
		return nil
	}
	return scanText(src, d, parseDate)
}

// Value implements driver.Valuer.
func (d Date) Value() (driver.Value, error) { return d.String(), nil }

func (d Date) days() (int32, error) {
	n := (d.Time().Unix() - secondsTo2000) / 86400
	if n < math.MinInt32 || n > math.MaxInt32 {
		return 0, failure("22008", "date out of range")
	}
	return int32(n), nil
}

func dateOfDays(n int32) Date {
	return DateOf(time.Unix(int64(n)*86400+secondsTo2000, 0).UTC())
}

// Timestamp is a timestamp without time zone: a wall clock's reading, held
// as that reading in UTC.  Sent, its fields are taken as they show, whatever
// zone the time.Time in it has.  (A time.Time by itself is an instant, a
// timestamptz.)
type Timestamp struct{ time.Time }

func (t Timestamp) wall() time.Time {
	y, m, d := t.Date()
	h, mi, s := t.Clock()
	return time.Date(y, m, d, h, mi, s, t.Nanosecond(), time.UTC)
}

func (t Timestamp) String() string { return t.wall().Format("2006-01-02 15:04:05.999999") }

// Scan implements sql.Scanner.
func (t *Timestamp) Scan(src any) error {
	switch v := src.(type) {
	case time.Time:
		*t = Timestamp{Timestamp{v}.wall()}
		return nil
	case Timestamp:
		*t = v
		return nil
	}
	return failure("", "a %T does not fit a Timestamp", src)
}

// Value implements driver.Valuer.
func (t Timestamp) Value() (driver.Value, error) { return t.wall(), nil }

func microsOf(t time.Time) (int64, error) {
	s := t.Unix() - secondsTo2000
	if s > math.MaxInt64/1_000_000-1 || s < math.MinInt64/1_000_000+1 {
		return 0, failure("22008", "timestamp out of range")
	}
	return s*1_000_000 + int64(t.Nanosecond()/1000), nil
}

func timeOfMicros(us int64) time.Time {
	s, rest := floorDiv(us, 1_000_000)
	return time.Unix(s+secondsTo2000, rest*1000).UTC()
}

func floorDiv(a, b int64) (q, r int64) {
	q, r = a/b, a%b
	if r < 0 {
		q, r = q-1, r+b
	}
	return q, r
}

// Time is a time of day: microseconds since midnight, up to 24:00:00.
type Time int64

// NewTime is the time of day h:m:s and micros after it.
func NewTime(h, m, s, micros int) Time {
	return Time(((int64(h)*60+int64(m))*60+int64(s))*1_000_000 + int64(micros))
}

// Duration is the time since midnight.
func (t Time) Duration() time.Duration { return time.Duration(t) * time.Microsecond }

func (t Time) String() string { return clock(int64(t)) }

func (t Time) MarshalText() ([]byte, error) { return []byte(t.String()), nil }
func (t *Time) UnmarshalText(b []byte) (err error) {
	*t, err = parseTime(string(b))
	return err
}

// Scan implements sql.Scanner.
func (t *Time) Scan(src any) error { return scanText(src, t, parseTime) }

// Value implements driver.Valuer.
func (t Time) Value() (driver.Value, error) { return t.String(), nil }

func parseTime(s string) (Time, error) {
	us, ok := parseClock(s)
	if !ok || us > dayMicros || strings.HasPrefix(s, "-") {
		return 0, failure("22007", "not a time: %q", s)
	}
	return Time(us), nil
}

// clock writes microseconds as [-]HH:MM:SS[.ffffff].
func clock(us int64) string {
	sign, u := "", uint64(us)
	if us < 0 {
		sign, u = "-", -u
	}
	s := fmt.Sprintf("%s%02d:%02d:%02d", sign, u/3_600_000_000, u/60_000_000%60, u/1_000_000%60)
	if f := u % 1_000_000; f != 0 {
		s += strings.TrimRight(fmt.Sprintf(".%06d", f), "0")
	}
	return s
}

func parseClock(s string) (int64, bool) {
	s, negative := strings.CutPrefix(s, "-")
	parts := strings.Split(s, ":")
	if len(parts) < 2 || len(parts) > 3 {
		return 0, false
	}
	var micros uint64
	if len(parts) == 3 {
		sec, frac, dot := strings.Cut(parts[2], ".")
		if dot && (frac == "" || len(frac) > 6) {
			return 0, false
		}
		f, err := strconv.ParseUint((frac + "000000")[:6], 10, 32)
		n, err2 := strconv.ParseUint(sec, 10, 8)
		if err != nil || err2 != nil || n > 59 {
			return 0, false
		}
		micros = n*1_000_000 + f
	}
	h, err := strconv.ParseUint(parts[0], 10, 32)
	m, err2 := strconv.ParseUint(parts[1], 10, 8)
	if err != nil || err2 != nil || m > 59 {
		return 0, false
	}
	us := h*3_600_000_000 + m*60_000_000 + micros
	if negative {
		return int64(-us), us <= 1<<63
	}
	return int64(us), us < 1<<63
}

// Interval is a span of time: months, days and microseconds kept apart (a
// month has no fixed number of days, nor a day of hours).
type Interval struct {
	Months, Days int32
	Microseconds int64
}

// Duration is the interval as a time.Duration, a day taken as 24 hours; an
// error when it has months or does not fit.
func (i Interval) Duration() (time.Duration, error) {
	if i.Months != 0 {
		return 0, failure("22008", "an interval with months has no fixed length")
	}
	day := int64(i.Days) * dayMicros
	us := day + i.Microseconds
	const most = math.MaxInt64 / 1000
	if i.Microseconds > most || i.Microseconds < -most || us > most || us < -most {
		return 0, failure("22008", "an interval too long for a time.Duration")
	}
	return time.Duration(us) * time.Microsecond, nil
}

// String writes it as "1 mons 2 days 00:00:03", which the server and
// ParseInterval read.
func (i Interval) String() string {
	var parts []string
	if i.Months != 0 {
		parts = append(parts, fmt.Sprintf("%d mons", i.Months))
	}
	if i.Days != 0 {
		parts = append(parts, fmt.Sprintf("%d days", i.Days))
	}
	if i.Microseconds != 0 || len(parts) == 0 {
		parts = append(parts, clock(i.Microseconds))
	}
	return strings.Join(parts, " ")
}

// ParseInterval reads what String writes, and the units year, mon(th), week
// and day.
func ParseInterval(s string) (Interval, error) {
	bad := func() (Interval, error) { return Interval{}, failure("22007", "not an interval: %q", s) }
	fields := strings.Fields(s)
	if len(fields) == 0 {
		return bad()
	}
	var months, days, micros int64
	for len(fields) > 0 {
		if strings.Contains(fields[0], ":") {
			us, ok := parseClock(fields[0])
			if !ok || len(fields) > 1 {
				return bad()
			}
			micros, fields = us, nil
			continue
		}
		if len(fields) < 2 {
			return bad()
		}
		n, err := strconv.ParseInt(fields[0], 10, 32)
		if err != nil {
			return bad()
		}
		switch strings.TrimSuffix(fields[1], "s") {
		case "year":
			months += n * 12
		case "mon", "month":
			months += n
		case "week":
			days += n * 7
		case "day":
			days += n
		default:
			return bad()
		}
		fields = fields[2:]
	}
	if int64(int32(months)) != months || int64(int32(days)) != days {
		return bad()
	}
	return Interval{int32(months), int32(days), micros}, nil
}

// Scan implements sql.Scanner.
func (i *Interval) Scan(src any) error { return scanText(src, i, ParseInterval) }

// Value implements driver.Valuer.
func (i Interval) Value() (driver.Value, error) { return i.String(), nil }

// UUID is a uuid.  Any type that is an array of 16 bytes, as other
// packages' UUIDs are, is sent and scanned as one too.
type UUID [16]byte

// ParseUUID reads a uuid's text, with or without its hyphens and braces.
func ParseUUID(s string) (UUID, error) {
	var u UUID
	t := s
	if strings.HasPrefix(t, "{") && strings.HasSuffix(t, "}") {
		t = t[1 : len(t)-1]
	}
	if len(t) == 36 && t[8] == '-' && t[13] == '-' && t[18] == '-' && t[23] == '-' {
		t = t[:8] + t[9:13] + t[14:18] + t[19:23] + t[24:]
	}
	if len(t) != 32 {
		return u, failure("22P02", "not a uuid: %q", s)
	}
	if _, err := hex.Decode(u[:], []byte(t)); err != nil {
		return UUID{}, failure("22P02", "not a uuid: %q", s)
	}
	return u, nil
}

func (u UUID) String() string {
	h := hex.EncodeToString(u[:])
	return h[:8] + "-" + h[8:12] + "-" + h[12:16] + "-" + h[16:20] + "-" + h[20:]
}

func (u UUID) MarshalText() ([]byte, error) { return []byte(u.String()), nil }
func (u *UUID) UnmarshalText(b []byte) (err error) {
	*u, err = ParseUUID(string(b))
	return err
}

// Scan implements sql.Scanner.
func (u *UUID) Scan(src any) error {
	if b, ok := src.([]byte); ok && len(b) == 16 {
		copy(u[:], b)
		return nil
	}
	return scanText(src, u, ParseUUID)
}

// Value implements driver.Valuer.
func (u UUID) Value() (driver.Value, error) { return u.String(), nil }

// Cidr is a network, a cidr.  An inet — an address and its network's mask
// length, host bits and all — is a netip.Prefix.
type Cidr struct{ netip.Prefix }

// Scan implements sql.Scanner.
func (c *Cidr) Scan(src any) error {
	return scanText(src, c, func(s string) (Cidr, error) {
		p, err := parsePrefix(s)
		return Cidr{p}, err
	})
}

// Value implements driver.Valuer.
func (c Cidr) Value() (driver.Value, error) { return c.String(), nil }

func parsePrefix(s string) (netip.Prefix, error) {
	if !strings.Contains(s, "/") {
		a, err := netip.ParseAddr(s)
		if err != nil {
			return netip.Prefix{}, failure("22P02", "not an address: %q", s)
		}
		return netip.PrefixFrom(a, a.BitLen()), nil
	}
	p, err := netip.ParsePrefix(s)
	if err != nil {
		return netip.Prefix{}, failure("22P02", "not an address: %q", s)
	}
	return p, nil
}

// JSON sends Value as json, whatever it is: a struct, a slice, a string.
// (A map and a json.RawMessage go as json by themselves.)  A json value read
// is a json.RawMessage, and Scan decodes it into what it is given.
type JSON struct{ Value any }

// D is a JSON object with its keys in order, for what a map would lose it
// in — a sort of several fields: nucleus.D{{"age", -1}, {"name", 1}}.
type D []E

// E is one key of a D.
type E struct {
	Key   string
	Value any
}

func (d D) MarshalJSON() ([]byte, error) {
	var b bytes.Buffer
	b.WriteByte('{')
	for i, e := range d {
		if i > 0 {
			b.WriteByte(',')
		}
		k, err := json.Marshal(e.Key)
		if err != nil {
			return nil, err
		}
		v, err := json.Marshal(e.Value)
		if err != nil {
			return nil, err
		}
		b.Write(k)
		b.WriteByte(':')
		b.Write(v)
	}
	b.WriteByte('}')
	return b.Bytes(), nil
}

// SparseVector is a sparsevec: its dimensions and its components that are
// not zero, by their positions from 0, ascending (the text form counts from
// 1: "{1:0.5,4:2}/10").
type SparseVector struct {
	Dims    uint32
	Indices []uint32
	Values  []float32
}

// SparseVectorOf makes one from its components by position; zeros are left
// out.
func SparseVectorOf(components map[uint32]float32, dims uint32) SparseVector {
	v := SparseVector{Dims: dims, Indices: []uint32{}, Values: []float32{}}
	for i, x := range components {
		if x != 0 {
			v.Indices = append(v.Indices, i)
		}
	}
	slices.Sort(v.Indices)
	for _, i := range v.Indices {
		v.Values = append(v.Values, components[i])
	}
	return v
}

// Map is the components by position.
func (v SparseVector) Map() map[uint32]float32 {
	m := make(map[uint32]float32, len(v.Indices))
	for k, i := range v.Indices {
		m[i] = v.Values[k]
	}
	return m
}

func (v SparseVector) String() string {
	b := []byte{'{'}
	for k, i := range v.Indices {
		if k > 0 {
			b = append(b, ',')
		}
		b = strconv.AppendUint(b, uint64(i)+1, 10)
		b = append(b, ':')
		b = strconv.AppendFloat(b, float64(v.Values[k]), 'g', -1, 32)
	}
	b = append(b, "}/"...)
	return string(strconv.AppendUint(b, uint64(v.Dims), 10))
}

func (v SparseVector) binary() ([]byte, error) {
	if len(v.Indices) != len(v.Values) {
		return nil, failure("22000", "a sparse vector's indices and values differ in number")
	}
	b := le.AppendUint32(nil, v.Dims)
	b = le.AppendUint32(b, uint32(len(v.Indices)))
	for _, i := range v.Indices {
		b = le.AppendUint32(b, i)
	}
	return appendFloats(b, v.Values), nil
}

func sparseVectorOf(b []byte) (SparseVector, bool) {
	if len(b) < 8 {
		return SparseVector{}, false
	}
	n := uint64(le.Uint32(b[4:]))
	if uint64(len(b)) != 8+8*n {
		return SparseVector{}, false
	}
	v := SparseVector{Dims: le.Uint32(b), Indices: make([]uint32, n)}
	for i := range v.Indices {
		v.Indices[i] = le.Uint32(b[8+4*i:])
	}
	v.Values, _ = vectorOf(b[8+4*n:])
	return v, true
}

func appendFloats(b []byte, fs []float32) []byte {
	b = slices.Grow(b, 4*len(fs))
	for _, f := range fs {
		b = le.AppendUint32(b, math.Float32bits(f))
	}
	return b
}

func vectorOf(b []byte) ([]float32, bool) {
	if len(b)%4 != 0 {
		return nil, false
	}
	out := make([]float32, len(b)/4)
	for i := range out {
		out[i] = math.Float32frombits(le.Uint32(b[4*i:]))
	}
	return out, true
}

// Ext is a value of a registered type the driver has no Go type for: the
// type's name and the value's binary form.
type Ext struct {
	Type string
	Data []byte
}

// value reads one value of the protocol as its Go type.
func (r *reader) value() any { return r.valueWithin(100) }

// valueWithin bounds how deep arrays nest: what the server sends must not
// overflow the stack.
func (r *reader) valueWithin(depth int) any {
	switch tag := r.u8(); tag {
	case tagNull:
		return nil
	case tagBool:
		return r.u8() != 0
	case tagBigint:
		return int64(r.u64())
	case tagDouble:
		return math.Float64frombits(r.u64())
	case tagText:
		return r.str()
	case tagNumeric:
		lo, hi := r.u64(), r.u64()
		return Numeric{int64(hi), lo, r.u8()}
	case tagDate:
		return dateOfDays(int32(r.u32()))
	case tagTimestamp:
		return Timestamp{timeOfMicros(int64(r.u64()))}
	case tagTimestamptz:
		return timeOfMicros(int64(r.u64()))
	case tagInterval:
		return Interval{int32(r.u32()), int32(r.u32()), int64(r.u64())}
	case tagArray:
		n := int(r.u32())
		if n > len(r.b) || depth == 0 {
			r.err = malformed("an array")
			return nil
		}
		out := make([]any, 0, min(n, 1<<16))
		for i := 0; i < n && r.err == nil; i++ {
			out = append(out, r.valueWithin(depth-1))
		}
		return out
	case tagExt:
		return extValue(r.str(), r.bytes())
	case tagSmallint:
		return int16(r.u16())
	case tagInteger:
		return int32(r.u32())
	case tagReal:
		return math.Float32frombits(r.u32())
	case tagBytea:
		return r.bytes()
	case tagTime:
		return Time(r.u64())
	case tagInet, tagCidr:
		family, bits := r.u8(), r.u8()
		n := 16
		if family == 4 {
			n = 4
		}
		addr, _ := netip.AddrFromSlice(r.take(n))
		p := netip.PrefixFrom(addr, int(bits))
		if r.err == nil && !p.IsValid() {
			r.err = malformed("an address")
		}
		if tag == tagCidr {
			return Cidr{p}
		}
		return p
	default:
		if r.err == nil {
			r.err = malformed(fmt.Sprintf("a value of tag %d", tag))
		}
		return nil
	}
}

// extValue is a registered type's value from its binary form.
func extValue(name string, data []byte) any {
	switch name {
	case "uuid":
		if len(data) == 16 {
			return UUID(data)
		}
	case "json":
		return json.RawMessage(data)
	case "vector":
		if v, ok := vectorOf(data); ok {
			return v
		}
	case "sparsevec":
		if v, ok := sparseVectorOf(data); ok {
			return v
		}
	}
	return Ext{name, data}
}
