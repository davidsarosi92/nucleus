// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"database/sql/driver"
	"encoding/json"
	"math"
	"math/big"
	"net"
	"net/netip"
	"reflect"
	"time"
)

// encoded is a parameter already in the protocol's encoding.
type encoded []byte

func appendExt(b []byte, name string, data []byte) []byte {
	return putBytes(putStr(append(b, tagExt), name), data)
}

func appendInt(b []byte, v int64) []byte { return le.AppendUint64(append(b, tagBigint), uint64(v)) }

func appendUint(b []byte, v uint64) ([]byte, error) {
	if v > math.MaxInt64 {
		return nil, failure("22003", "integer out of range for bigint")
	}
	return appendInt(b, int64(v)), nil
}

func appendJSON(b []byte, v any) ([]byte, error) {
	text, err := json.Marshal(v)
	if err != nil {
		return nil, &Error{Code: "22P02", Message: "a value json cannot hold: " + err.Error(), cause: err}
	}
	return appendExt(b, "json", text), nil
}

func appendAddr(b []byte, tag byte, p netip.Prefix) ([]byte, error) {
	a := p.Addr()
	if !p.IsValid() {
		return nil, failure("22P02", "an address that is not valid")
	}
	family := byte(6)
	if a.Is4() {
		family = 4
	}
	return append(append(b, tag, family, byte(p.Bits())), a.AsSlice()...), nil
}

// appendValue writes a parameter: a tag and its payload.
func appendValue(b []byte, v any) ([]byte, error) { return appendWithin(b, v, 100) }

func appendWithin(b []byte, v any, depth int) ([]byte, error) {
	if depth == 0 {
		return nil, failure("22000", "a parameter nested too deep")
	}
	switch v := v.(type) {
	case nil:
		return append(b, tagNull), nil
	case encoded:
		return append(b, v...), nil
	case bool:
		if v {
			return append(b, tagBool, 1), nil
		}
		return append(b, tagBool, 0), nil
	case int:
		return appendInt(b, int64(v)), nil
	case int64:
		return appendInt(b, v), nil
	case int32:
		return le.AppendUint32(append(b, tagInteger), uint32(v)), nil
	case int16:
		return le.AppendUint16(append(b, tagSmallint), uint16(v)), nil
	case float64:
		return le.AppendUint64(append(b, tagDouble), math.Float64bits(v)), nil
	case float32:
		return le.AppendUint32(append(b, tagReal), math.Float32bits(v)), nil
	case string:
		return putStr(append(b, tagText), v), nil
	case []byte:
		if v == nil {
			return append(b, tagNull), nil
		}
		return putBytes(append(b, tagBytea), v), nil
	case []float32:
		if v == nil {
			return append(b, tagNull), nil
		}
		return appendExt(b, "vector", appendFloats(nil, v)), nil
	case Numeric:
		b = le.AppendUint64(append(b, tagNumeric), v.lo)
		return append(le.AppendUint64(b, uint64(v.hi)), v.scale), nil
	case *big.Int:
		if v == nil {
			return append(b, tagNull), nil
		}
		n, err := NewNumeric(v, 0)
		if err != nil {
			return nil, err
		}
		return appendWithin(b, n, depth)
	case Date:
		n, err := v.days()
		return le.AppendUint32(append(b, tagDate), uint32(n)), err
	case Timestamp:
		us, err := microsOf(v.wall())
		return le.AppendUint64(append(b, tagTimestamp), uint64(us)), err
	case time.Time:
		us, err := microsOf(v)
		return le.AppendUint64(append(b, tagTimestamptz), uint64(us)), err
	case Time:
		return le.AppendUint64(append(b, tagTime), uint64(v)), nil
	case Interval:
		b = le.AppendUint32(append(b, tagInterval), uint32(v.Months))
		return le.AppendUint64(le.AppendUint32(b, uint32(v.Days)), uint64(v.Microseconds)), nil
	case time.Duration:
		return appendWithin(b, Interval{Microseconds: v.Microseconds()}, depth)
	case UUID:
		return appendExt(b, "uuid", v[:]), nil
	case netip.Addr:
		return appendAddr(b, tagInet, netip.PrefixFrom(v.WithZone(""), v.BitLen()))
	case netip.Prefix:
		return appendAddr(b, tagInet, v)
	case Cidr:
		return appendAddr(b, tagCidr, v.Prefix)
	case net.IP:
		if v == nil {
			return append(b, tagNull), nil
		}
		a, ok := netip.AddrFromSlice(v)
		if !ok {
			return nil, failure("22P02", "an address that is not valid")
		}
		return appendWithin(b, a.Unmap(), depth)
	case net.IPNet:
		a, ok := netip.AddrFromSlice(v.IP)
		ones, bits := v.Mask.Size()
		if a = a.Unmap(); !ok || bits != a.BitLen() {
			return nil, failure("22P02", "a network that is not valid")
		}
		return appendAddr(b, tagCidr, netip.PrefixFrom(a, ones))
	case json.RawMessage:
		if v == nil {
			return append(b, tagNull), nil
		}
		return appendExt(b, "json", v), nil
	case JSON:
		return appendJSON(b, v.Value)
	case D:
		return appendJSON(b, v)
	case SparseVector:
		data, err := v.binary()
		return appendExt(b, "sparsevec", data), err
	case Ext:
		return appendExt(b, v.Type, v.Data), nil
	}

	rv := reflect.ValueOf(v)
	t := rv.Type()
	if t.Kind() == reflect.Pointer && rv.IsNil() {
		return append(b, tagNull), nil
	}
	// (Before driver.Valuer: other packages' UUIDs are one, giving text.)
	if t.Kind() == reflect.Array && t.Len() == 16 && t.Elem().Kind() == reflect.Uint8 {
		var u UUID
		reflect.Copy(reflect.ValueOf(&u).Elem(), rv)
		return appendWithin(b, u, depth)
	}
	if valuer, ok := v.(driver.Valuer); ok {
		inner, err := valuer.Value()
		if err != nil {
			return nil, err
		}
		return appendWithin(b, inner, depth-1)
	}
	switch t.Kind() {
	case reflect.Pointer:
		return appendWithin(b, rv.Elem().Interface(), depth-1)
	case reflect.Bool:
		return appendWithin(b, rv.Bool(), depth)
	case reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int, reflect.Int64:
		return appendInt(b, rv.Int()), nil
	case reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint, reflect.Uint64:
		return appendUint(b, rv.Uint())
	case reflect.Float32:
		return appendWithin(b, float32(rv.Float()), depth)
	case reflect.Float64:
		return appendWithin(b, rv.Float(), depth)
	case reflect.String:
		return appendWithin(b, rv.String(), depth)
	case reflect.Map:
		if rv.IsNil() {
			return append(b, tagNull), nil
		}
		return appendJSON(b, v)
	case reflect.Slice, reflect.Array:
		if t.Kind() == reflect.Slice {
			if rv.IsNil() {
				return append(b, tagNull), nil
			}
			switch t.Elem().Kind() {
			case reflect.Uint8:
				return appendWithin(b, rv.Bytes(), depth)
			case reflect.Float32:
				if t.ConvertibleTo(reflect.TypeFor[[]float32]()) {
					return appendWithin(b, rv.Convert(reflect.TypeFor[[]float32]()).Interface(), depth)
				}
			}
		}
		b = le.AppendUint32(append(b, tagArray), uint32(rv.Len()))
		var err error
		for i := range rv.Len() {
			if b, err = appendWithin(b, rv.Index(i).Interface(), depth-1); err != nil {
				return nil, err
			}
		}
		return b, nil
	}
	return nil, &Error{Code: "22000", Message: "cannot send a " + t.String() + " as a nucleus value",
		Hint: "nucleus.JSON{Value: v} sends any value as json"}
}
