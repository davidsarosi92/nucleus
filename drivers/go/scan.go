// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"database/sql"
	"database/sql/driver"
	"encoding/json"
	"fmt"
	"math"
	"net/netip"
	"reflect"
	"strconv"
	"time"
)

// ScanInto makes dst — a pointer — an sql.Scanner filled by this driver's
// rules, for what database/sql's Scan does not do itself: an array into a
// slice, json into a struct or a map, an inet into a netip.Prefix.
//
//	err := db.QueryRow("SELECT tags FROM t").Scan(nucleus.ScanInto(&tags))
func ScanInto(dst any) sql.Scanner { return scanInto{dst} }

type scanInto struct{ dst any }

func (s scanInto) Scan(src any) error {
	// (database/sql gives json as bytes, and what a type's text says as text.)
	if b, ok := src.([]byte); ok {
		if v := reflect.ValueOf(s.dst); v.Kind() == reflect.Pointer && !v.IsNil() {
			switch k := v.Elem().Kind(); {
			case k == reflect.Struct, k == reflect.Map, k == reflect.Slice && v.Elem().Type().Elem().Kind() != reflect.Uint8:
				return assign(s.dst, json.RawMessage(b))
			}
		}
		src = append([]byte(nil), b...)
	}
	return assign(s.dst, src)
}

func misfit(v any, t reflect.Type) error {
	if v == nil {
		return failure("22002", "a NULL does not fit a %s: scan into a pointer to one", t)
	}
	return failure("22000", "a %T does not fit a %s", v, t)
}

// assign puts a value read into *dst.
func assign(dst, v any) error {
	switch d := dst.(type) {
	case nil:
		return nil // not wanted
	case *any:
		*d = v
		return nil
	case *string:
		if s, ok := v.(string); ok {
			*d = s
			return nil
		}
	case *int64:
		if n, ok := v.(int64); ok {
			*d = n
			return nil
		}
	case *time.Time:
		if t, ok := timeOf(v); ok {
			*d = t
			return nil
		}
	}
	p := reflect.ValueOf(dst)
	if p.Kind() != reflect.Pointer || p.IsNil() {
		return failure("22000", "Scan takes pointers, not a %T", dst)
	}
	return assignTo(p.Elem(), v)
}

func assignTo(d reflect.Value, v any) error {
	t := d.Type()
	if v != nil && reflect.TypeOf(v).AssignableTo(t) {
		d.Set(reflect.ValueOf(v))
		return nil
	}
	if s, ok := d.Addr().Interface().(sql.Scanner); ok {
		return s.Scan(driverValue(v))
	}
	if t.Kind() == reflect.Pointer {
		if v == nil {
			d.SetZero()
			return nil
		}
		p := reflect.New(t.Elem())
		if err := assignTo(p.Elem(), v); err != nil {
			return err
		}
		d.Set(p)
		return nil
	}
	if v == nil {
		switch t.Kind() {
		case reflect.Slice, reflect.Map, reflect.Interface:
			d.SetZero()
			return nil
		}
		return misfit(v, t)
	}
	if text, ok := v.(json.RawMessage); ok {
		switch {
		case t.Kind() == reflect.String:
			d.SetString(string(text))
			return nil
		case t.Kind() == reflect.Slice && t.Elem().Kind() == reflect.Uint8:
			d.SetBytes([]byte(text))
			return nil
		}
		if err := json.Unmarshal(text, d.Addr().Interface()); err != nil {
			return &Error{Code: "22000", Message: fmt.Sprintf("a json value does not fit a %s: %v", t, err), cause: err}
		}
		return nil
	}
	switch d.Addr().Interface().(type) {
	case *time.Time:
		tm, ok := timeOf(v)
		if !ok {
			return misfit(v, t)
		}
		d.Set(reflect.ValueOf(tm))
		return nil
	case *time.Duration:
		var out time.Duration
		var err error
		switch v := v.(type) {
		case Interval:
			out, err = v.Duration()
		case Time:
			out = v.Duration()
		default:
			err = misfit(v, t)
		}
		d.SetInt(int64(out))
		return err
	case *netip.Prefix:
		switch v := v.(type) {
		case Cidr:
			d.Set(reflect.ValueOf(v.Prefix))
			return nil
		case string:
			p, err := parsePrefix(v)
			d.Set(reflect.ValueOf(p))
			return err
		}
		return misfit(v, t)
	case *netip.Addr:
		if s, ok := v.(string); ok {
			p, err := parsePrefix(s)
			if err != nil {
				return err
			}
			v = p
		}
		if p, ok := v.(netip.Prefix); ok && p.IsSingleIP() {
			d.Set(reflect.ValueOf(p.Addr()))
			return nil
		}
		return misfit(v, t)
	}
	switch t.Kind() {
	case reflect.String:
		s, ok := textOf(v)
		if !ok {
			return misfit(v, t)
		}
		d.SetString(s)
		return nil
	case reflect.Bool:
		if b, ok := v.(bool); ok {
			d.SetBool(b)
			return nil
		}
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		if n, ok := wholeOf(v); ok {
			if d.OverflowInt(n) {
				return failure("22003", "%v is out of range for a %s", v, t)
			}
			d.SetInt(n)
			return nil
		}
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		if n, ok := wholeOf(v); ok {
			if n < 0 || d.OverflowUint(uint64(n)) {
				return failure("22003", "%v is out of range for a %s", v, t)
			}
			d.SetUint(uint64(n))
			return nil
		}
	case reflect.Float32, reflect.Float64:
		var f float64
		switch v := v.(type) {
		case float64:
			f = v
		case float32:
			f = shortest(v)
		case Numeric:
			f = v.Float64()
		default:
			n, ok := wholeOf(v)
			if !ok {
				return misfit(v, t)
			}
			f = float64(n)
		}
		if d.OverflowFloat(f) {
			return failure("22003", "%v is out of range for a %s", v, t)
		}
		d.SetFloat(f)
		return nil
	case reflect.Slice:
		switch v := v.(type) {
		case []any:
			out := reflect.MakeSlice(t, len(v), len(v))
			for i, x := range v {
				if err := assignTo(out.Index(i), x); err != nil {
					return err
				}
			}
			d.Set(out)
			return nil
		case []float32:
			if t.Elem().Kind() == reflect.Float32 || t.Elem().Kind() == reflect.Float64 {
				out := reflect.MakeSlice(t, len(v), len(v))
				for i, x := range v {
					out.Index(i).SetFloat(float64(x))
				}
				d.Set(out)
				return nil
			}
		case []byte:
			if t.Elem().Kind() == reflect.Uint8 {
				d.SetBytes(v)
				return nil
			}
		case string:
			if t.Elem().Kind() == reflect.Uint8 {
				d.SetBytes([]byte(v))
				return nil
			}
		}
	case reflect.Array:
		if t.Len() == 16 && t.Elem().Kind() == reflect.Uint8 {
			u, ok := v.(UUID)
			if s, isText := v.(string); isText {
				var err error
				if u, err = ParseUUID(s); err != nil {
					return err
				}
				ok = true
			}
			if ok {
				reflect.Copy(d, reflect.ValueOf(u))
				return nil
			}
		}
	case reflect.Struct, reflect.Map:
		// json, from database/sql as its text.
		if s, ok := v.(string); ok {
			return assignTo(d, json.RawMessage(s))
		}
	}
	return misfit(v, t)
}

// timeOf is a date's or a timestamp's time.Time, in UTC.
func timeOf(v any) (time.Time, bool) {
	switch v := v.(type) {
	case time.Time:
		return v, true
	case Timestamp:
		return v.Time, true
	case Date:
		return v.Time(), true
	}
	return time.Time{}, false
}

// textOf is a value as text, where it has one.
func textOf(v any) (string, bool) {
	switch v := v.(type) {
	case string:
		return v, true
	case []byte:
		return string(v), true
	case bool:
		return strconv.FormatBool(v), true
	case int16, int32, int64:
		return fmt.Sprint(v), true
	case float32:
		return strconv.FormatFloat(float64(v), 'g', -1, 32), true
	case float64:
		return strconv.FormatFloat(v, 'g', -1, 64), true
	case time.Time:
		return v.Format(time.RFC3339Nano), true
	case fmt.Stringer:
		return v.String(), true
	}
	return "", false
}

// wholeOf is a value as an integer, when it is one exactly.
func wholeOf(v any) (int64, bool) {
	switch v := v.(type) {
	case int64:
		return v, true
	case int32:
		return int64(v), true
	case int16:
		return int64(v), true
	case float64:
		if v == math.Trunc(v) && v >= -1<<63 && v < 1<<63 {
			return int64(v), true
		}
	case Numeric:
		if r := v.Rat(); r.IsInt() && r.Num().IsInt64() {
			return r.Num().Int64(), true
		}
	}
	return 0, false
}

// shortest is a real as the float64 of its shortest digits: 0.1, not
// 0.10000000149011612.
func shortest(f float32) float64 {
	d, err := strconv.ParseFloat(strconv.FormatFloat(float64(f), 'g', -1, 32), 64)
	if err != nil {
		return float64(f)
	}
	return d
}

// driverValue is a value as database/sql has it: its own few types, a type
// with a text form as that text — what other packages' Scanners read —, an
// array as a []any and a vector as a []float32 (ScanInto).
func driverValue(v any) driver.Value {
	switch v := v.(type) {
	case nil, bool, int64, float64, string, []byte, time.Time, []float32:
		return v
	case int16:
		return int64(v)
	case int32:
		return int64(v)
	case float32:
		return shortest(v)
	case json.RawMessage:
		return []byte(v)
	case Date:
		return v.Time()
	case Timestamp:
		return v.Time
	case []any:
		out := make([]any, len(v))
		for i, x := range v {
			out[i] = driverValue(x)
		}
		return out
	case Ext:
		return v
	case fmt.Stringer:
		return v.String()
	}
	return v
}
