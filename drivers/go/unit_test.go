// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bufio"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"net"
	"net/netip"
	"os"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"
)

// What needs no server.

func TestParseConfig(t *testing.T) {
	c, err := ParseConfig("nucleus://u%40x:p%2F%3A@a:1,b:2,[::1]:3/db?target=replica&load_balance=random&tls=true&tls_verify=false&timeout=1.5")
	if err != nil {
		t.Fatal(err)
	}
	want := &Config{Host: "a", Port: 1, Hosts: []string{"b:2", "[::1]:3"}, User: "u@x", Password: "p/:", Database: "db",
		Target: "replica", LoadBalance: true, TLS: true, TLSSkipVerify: true, Timeout: 1500 * time.Millisecond}
	if !reflect.DeepEqual(c, want) {
		t.Errorf("got %+v", c)
	}
	for in, want := range map[string]server{
		"":                               {"127.0.0.1", 20035},
		"db.internal":                    {"db.internal", 20035},
		"db.internal:7":                  {"db.internal", 7},
		"[::1]":                          {"::1", 20035},
		"/tmp/n.sock":                    {"/tmp/n.sock", 20035},
		"nucleus://":                     {"127.0.0.1", 20035},
		"nucleus://h/db":                 {"h", 20035},
		"nucleus://u@%2Ftmp%2Fn.sock/db": {"/tmp/n.sock", 20035},
	} {
		c, err := ParseConfig(in)
		if err != nil || c.Host != want.host || c.Port != want.port {
			t.Errorf("%q: %+v %v", in, c, err)
		}
	}
	for _, in := range []string{"nucleus://h?tls=ture", "nucleus://h?nope=1", "nucleus://h:99999", "nucleus://u:%zz@h",
		"file:app.db", ":memory:", "postgres://h", "nucleus://h?timeout=-1", "nucleus://[::1"} {
		if _, err := ParseConfig(in); err == nil {
			t.Errorf("%q: accepted", in)
		} else if strings.Contains(err.Error(), "zz") {
			t.Errorf("%q: the password is in the error: %v", in, err)
		}
	}
	if _, err := ConnectConfig(context.Background(), &Config{Target: "neither"}); ErrorCode(err) != "22023" {
		t.Error(err)
	}
}

func TestNumeric(t *testing.T) {
	for in, want := range map[string]string{
		"0": "0", "-0.05": "-0.05", "123.450": "123.450", "1.25e3": "1250", "1e-3": "0.001", ".5": "0.5", "+7": "7",
		"170141183460469231731687303715884105727":  "170141183460469231731687303715884105727",
		"-170141183460469231731687303715884105727": "-170141183460469231731687303715884105727",
		"-9223372036854775809":                     "-9223372036854775809",
		"9223372036854775808.5":                    "9223372036854775808.5",
	} {
		n, err := ParseNumeric(in)
		if err != nil || n.String() != want {
			t.Errorf("%s: %s %v", in, n, err)
		}
		b, _ := appendValue(nil, n)
		r := reader{b: b}
		if back := r.value(); back != n {
			t.Errorf("%s came back as %v", in, back)
		}
	}
	for _, in := range []string{"", ".", "-", "1.2.3", "NaN", "--1", "1e", "0x10", "1_000", "170141183460469231731687303715884105728", "1e300"} {
		if n, err := ParseNumeric(in); err == nil {
			t.Errorf("%q: %s", in, n)
		}
	}
	a, _ := ParseNumeric("1.50")
	b, _ := ParseNumeric("1.5")
	if a == b || a.Cmp(b) != 0 || a.Rat().Cmp(big.NewRat(3, 2)) != 0 || a.Float64() != 1.5 {
		t.Error("1.50 and 1.5")
	}
}

func TestTextForms(t *testing.T) {
	for _, i := range []Interval{{}, {1, 2, 3_000_000}, {-14, 0, -1}, {0, 5, 90_061_000_001}, {0, 0, math.MaxInt64}, {0, 0, math.MinInt64}} {
		if back, err := ParseInterval(i.String()); err != nil || back != i {
			t.Errorf("%v: %v %v", i, back, err)
		}
	}
	for _, s := range []string{"00:00:00", "12:34:56.5", "24:00:00", "23:59:59.999999"} {
		if tm, err := parseTime(s); err != nil || tm.String() != s {
			t.Errorf("%s: %v %v", s, tm, err)
		}
	}
	for _, s := range []string{"24:00:01", "-01:00", "12", "12:60:00", "1:2:3:4"} {
		if tm, err := parseTime(s); err == nil {
			t.Errorf("%s: %v", s, tm)
		}
	}
	u, err := ParseUUID("{A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11}")
	if err != nil || u.String() != "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11" {
		t.Error(u, err)
	}
	if _, err := ParseUUID("a0eebc99"); err == nil {
		t.Error("a short uuid")
	}
	b, err := json.Marshal(D{{"b", 1}, {"a", []int{2}}})
	if err != nil || string(b) != `{"b":1,"a":[2]}` {
		t.Error(string(b), err)
	}
}

func TestDatesFarAway(t *testing.T) {
	// Past what a time.Duration holds, and before 2000.
	for _, d := range []Date{{1, 1, 1}, {1999, 12, 31}, {2000, 2, 29}, {9999, 12, 31}, {200000, 3, 4}, {-4000, 1, 2}} {
		b, err := appendValue(nil, d)
		r := reader{b: b}
		if back := r.value(); err != nil || back != d {
			t.Errorf("%v: %v %v", d, back, err)
		}
		ts := d.Time().Add(-time.Microsecond)
		b, err = appendValue(nil, ts)
		r = reader{b: b}
		if back := r.value(); err != nil || !ts.Equal(back.(time.Time)) {
			t.Errorf("%v: %v %v", ts, back, err)
		}
	}
	if _, err := appendValue(nil, time.Date(400000, 1, 1, 0, 0, 0, 0, time.UTC)); ErrorCode(err) != "22008" {
		t.Error(err)
	}
}

type color string
type otherUUID [16]byte

func (otherUUID) String() string { return "another package's" }

func TestParameters(t *testing.T) {
	seven := 7
	var none *int
	for _, c := range []struct{ in, want any }{
		{nil, nil}, {none, nil}, {&seven, int64(7)}, {uint8(3), int64(3)}, {int8(-3), int64(-3)}, {color("red"), "red"},
		{[]string{"a", "b"}, []any{"a", "b"}}, {[][]int{{1}, {2, 3}}, []any{[]any{int64(1)}, []any{int64(2), int64(3)}}},
		{[2]bool{true, false}, []any{true, false}}, {[]string(nil), nil}, {[]byte(nil), nil}, {[]byte{}, []byte{}},
		{otherUUID{1}, UUID{1}}, {map[string]any{"a": 1}, json.RawMessage(`{"a":1}`)}, {JSON{[]int{1}}, json.RawMessage("[1]")},
		{90 * time.Second, Interval{0, 0, 90_000_000}}, {netip.MustParseAddr("::1"), netip.MustParsePrefix("::1/128")},
		{net.ParseIP("10.0.0.1"), netip.MustParsePrefix("10.0.0.1/32")}, {big.NewInt(-5), numericOf(-5)},
		{[]float32{1, 2}, []float32{1, 2}},
	} {
		b, err := appendValue(nil, c.in)
		r := reader{b: b}
		if got := r.value(); err != nil || r.err != nil || !reflect.DeepEqual(got, c.want) {
			t.Errorf("%T %v: %#v, wanted %#v (%v %v)", c.in, c.in, got, c.want, err, r.err)
		}
	}
	for _, in := range []any{uint64(math.MaxUint64), struct{ A int }{1}, make(chan int), netip.Addr{}, JSON{math.NaN()},
		SparseVector{Dims: 1, Indices: []uint32{0}}} {
		if _, err := appendValue(nil, in); err == nil {
			t.Errorf("%T accepted", in)
		}
	}
	type loop []any
	l := loop{nil}
	l[0] = l
	if _, err := appendValue(nil, l); err == nil {
		t.Error("a value holding itself accepted")
	}
}

func TestMalformedValues(t *testing.T) {
	deep := []byte{}
	for range 200_000 {
		deep = append(deep, tagArray, 1, 0, 0, 0)
	}
	for _, b := range [][]byte{{}, {99}, {tagText, 255, 255, 255, 255}, {tagArray, 255, 255, 255, 255}, {tagBigint, 1},
		{tagInet, 4, 99, 1, 2, 3, 4}, deep} {
		r := reader{b: b}
		if r.value(); r.err == nil {
			t.Errorf("%v…: read", b[:min(len(b), 8)])
		}
	}
	for _, b := range [][]byte{{}, {255, 255, 255, 255, 0}, {2, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0}} {
		if _, err := parseBatch([]Column{{Name: "a", tag: tagText}}, b); err == nil {
			t.Errorf("a batch of %v read", b)
		}
	}
}

func TestScanRules(t *testing.T) {
	var (
		i8  int8
		u   uint32
		f   float64
		s   string
		p   *string
		ss  []string
		d   time.Duration
		doc struct{ A int }
		ou  otherUUID
		a   netip.Addr
		n   Numeric
	)
	num, _ := ParseNumeric("2.50")
	for _, c := range []struct{ dst, v, want any }{
		{&i8, int64(-5), int8(-5)}, {&u, int16(5), uint32(5)}, {&f, num, 2.5}, {&f, float32(0.1), 0.1}, {&s, num, "2.50"},
		{&p, nil, (*string)(nil)}, {&ss, []any{"a", "b"}, []string{"a", "b"}}, {&d, Interval{0, 1, 5}, 24*time.Hour + 5*time.Microsecond},
		{&doc, json.RawMessage(`{"A":3}`), struct{ A int }{3}}, {&ou, UUID{9}, otherUUID{9}},
		{&a, netip.MustParsePrefix("10.0.0.1/32"), netip.MustParseAddr("10.0.0.1")}, {&n, int64(4), numericOf(4)},
	} {
		if err := assign(c.dst, c.v); err != nil {
			t.Errorf("%v into a %T: %v", c.v, c.dst, err)
		} else if got := reflect.ValueOf(c.dst).Elem().Interface(); !reflect.DeepEqual(got, c.want) {
			t.Errorf("%v into a %T: %#v", c.v, c.dst, got)
		}
	}
	for _, c := range []struct{ dst, v any }{
		{&i8, int64(300)}, {&u, int64(-1)}, {&s, nil}, {&i8, 1.5}, {&ss, []any{nil}}, {s, "x"}, {&d, Interval{1, 0, 0}},
		{&a, netip.MustParsePrefix("10.0.0.0/8")}, {new(time.Time), "2024-01-01"}, {new(bool), "true"},
	} {
		if err := assign(c.dst, c.v); err == nil {
			t.Errorf("%v into a %T: accepted", c.v, c.dst)
		}
	}
}

func TestEncryptedColumnVectors(t *testing.T) {
	// The format's vectors, shared by every driver: beside this folder in
	// nucleus, in it in the driver's own repository.
	var text []byte
	var err error
	for _, p := range []string{os.Getenv("NUCLEUS_VECTORS"), "encrypted-columns.txt", "../encrypted-columns.txt"} {
		if text, err = os.ReadFile(p); err == nil {
			break
		}
	}
	if err != nil {
		t.Skip("no encrypted-columns.txt")
	}
	unhex := func(s string) []byte {
		b, err := hex.DecodeString(strings.TrimPrefix(s, "-"))
		if err != nil {
			t.Fatal(err)
		}
		return b
	}
	var master []byte
	checked := 0
	for _, line := range strings.Split(strings.TrimSpace(string(text)), "\n") {
		if strings.HasPrefix(line, "#") {
			continue
		}
		f := strings.Fields(line)
		if f[0] == "master" {
			master = unhex(f[1])
			continue
		}
		k, err := NewColumnKey(master, f[0])
		if err != nil {
			t.Fatal(err)
		}
		var v any
		switch f[1] {
		case "bytes":
			v = unhex(f[2])
		case "text":
			v = string(unhex(f[2]))
		case "int":
			v, _ = strconv.ParseInt(f[2], 10, 64)
		}
		sealed, err := k.encryptWith(v, unhex(f[3]))
		if err != nil || hex.EncodeToString(sealed) != f[4] {
			t.Errorf("%s: sealed %x %v", f[0], sealed, err)
		}
		index, err := k.BlindIndex(v)
		if err != nil || hex.EncodeToString(index) != f[5] {
			t.Errorf("%s: index %x %v", f[0], index, err)
		}
		if back, err := k.Decrypt(unhex(f[4])); err != nil || !reflect.DeepEqual(back, v) {
			t.Errorf("%s: opened %v %v", f[0], back, err)
		}
		sealed[len(sealed)-1] ^= 1
		if _, err := k.Decrypt(sealed); err == nil {
			t.Errorf("%s: a changed ciphertext opened", f[0])
		}
		checked++
	}
	if checked < 10 {
		t.Errorf("%d vectors checked", checked)
	}
	k, _ := NewColumnKey(make([]byte, 32), "a")
	if s := fmt.Sprintf("%v %+v %#v", k, k, k); s != "ColumnKey(..) ColumnKey(..) ColumnKey(..)" {
		t.Error("the key prints:", s)
	}
}

func TestRollbackToldApart(t *testing.T) {
	for _, yes := range []string{"ROLLBACK", "  rollback;", "Abort", "\nROLLBACK WORK"} {
		if !isRollback(yes) {
			t.Error(yes)
		}
	}
	for _, no := range []string{"INSERT INTO t VALUES (1)", "rollbacks", "COMMIT", "", "SELECT 'rollback'", "ROLLBACK TO SAVEPOINT a", "rollback to a"} {
		if isRollback(no) {
			t.Error(no)
		}
	}
}

// fake runs a server of our own making for one connection.
func fake(t *testing.T, serve func(nc net.Conn, br *bufio.Reader)) *Config {
	t.Helper()
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { l.Close() })
	go func() {
		for {
			nc, err := l.Accept()
			if err != nil {
				return
			}
			nc.SetDeadline(time.Now().Add(20 * time.Second))
			go func() {
				defer nc.Close()
				serve(nc, bufio.NewReader(nc))
			}()
		}
	}()
	return &Config{Port: l.Addr().(*net.TCPAddr).Port, Timeout: 2 * time.Second, CancelTimeout: 300 * time.Millisecond}
}

func welcome(nc net.Conn) {
	b := putStr(le.AppendUint16(nil, 17), "nucleus fake")
	b = append(le.AppendUint32(b, 1), 0)
	nc.Write(message('W', append(b, make([]byte, 16)...)))
	nc.Write(message('R', make([]byte, 9)))
}

func TestServerThatDoesNotKnowThePassword(t *testing.T) {
	ask := func(iterations int, after func(net.Conn)) *Config {
		return fake(t, func(nc net.Conn, br *bufio.Reader) {
			readMessage(br)
			nc.Write(message('A', putStr(nil, "SCRAM-SHA-256")))
			_, first, _ := readMessage(br)
			r := reader{b: first}
			_, nonce, _ := strings.Cut(r.str(), "r=")
			nc.Write(message('A', putStr(nil, fmt.Sprintf("r=%sx,s=c2FsdA==,i=%d", nonce, iterations))))
			if _, _, err := readMessage(br); err == nil {
				after(nc)
			}
		})
	}
	for name, cfg := range map[string]*Config{
		"a welcome without a proof": ask(4096, welcome),
		"a proof made up":           ask(4096, func(nc net.Conn) { nc.Write(message('A', putStr(nil, "v=AAAA"))); welcome(nc) }),
		"two million iterations":    ask(2_000_000, welcome),
	} {
		c, err := ConnectConfig(context.Background(), cfg)
		if err == nil {
			c.Close()
		}
		if code := ErrorCode(err); code != "28000" && code != "08P01" {
			t.Errorf("%s: %v", name, err)
		}
	}
	// It asks for the password itself in the clear.
	cfg := fake(t, func(nc net.Conn, br *bufio.Reader) {
		readMessage(br)
		nc.Write(message('A', putStr(nil, "PLAIN")))
		if _, body, err := readMessage(br); err == nil {
			t.Errorf("it was sent %q", body)
		}
	})
	if _, err := ConnectConfig(context.Background(), cfg); ErrorCode(err) != "28000" {
		t.Error(err)
	}
}

func TestSilentServer(t *testing.T) {
	silent := fake(t, func(nc net.Conn, br *bufio.Reader) { io.Copy(io.Discard, br) })
	silent.Timeout = 200 * time.Millisecond
	began := time.Now()
	if _, err := ConnectConfig(context.Background(), silent); ErrorCode(err) != "08001" || !errors.Is(err, context.DeadlineExceeded) {
		t.Error(err)
	}
	// It logs in, then answers nothing, a cancellation neither.
	mute := fake(t, func(nc net.Conn, br *bufio.Reader) {
		if kind, _, _ := readMessage(br); kind == 'H' {
			welcome(nc)
		}
		io.Copy(io.Discard, br)
	})
	c, err := ConnectConfig(context.Background(), mute)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	if _, err := c.Exec(ctx, "SELECT 1"); !errors.Is(err, context.DeadlineExceeded) || !c.Broken() {
		t.Error(err, c.Broken())
	}
	if _, err := c.Exec(context.Background(), "SELECT 1"); ErrorCode(err) != "08003" {
		t.Error(err)
	}
	if d := time.Since(began); d > 5*time.Second {
		t.Errorf("it took %v", d)
	}
}

func TestResultCutShort(t *testing.T) {
	// The connection ends in the middle of a result: an error, not an end.
	cfg := fake(t, func(nc net.Conn, br *bufio.Reader) {
		readMessage(br)
		welcome(nc)
		readMessage(br)
		nc.Write(message('C', append(putStr([]byte{1, 0}, "a"), tagBigint)))
		nc.Write(message('D', appendInt(nil, 1)))
	})
	c, err := ConnectConfig(context.Background(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	rows, err := c.Query(context.Background(), "SELECT a FROM t")
	if err != nil {
		t.Fatal(err)
	}
	n := 0
	for rows.Next() {
		n++
	}
	if n != 1 || ErrorCode(rows.Err()) != "08006" {
		t.Error(n, rows.Err())
	}
}
