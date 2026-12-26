// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/netip"
	"os"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"
)

// The driver against a running server: NUCLEUS_HOST and NUCLEUS_PORT, and
// what else scripts/driver-tests.sh sets.  Without them these are skipped.

func serverConfig(t testing.TB) *Config {
	t.Helper()
	host := os.Getenv("NUCLEUS_HOST")
	if host == "" {
		t.Skip("no server: NUCLEUS_HOST is not set")
	}
	port, err := strconv.Atoi(os.Getenv("NUCLEUS_PORT"))
	if err != nil {
		port = DefaultPort
	}
	return &Config{Host: host, Port: port}
}

func env(t testing.TB, name string) string {
	t.Helper()
	v := os.Getenv(name)
	if v == "" {
		t.Skipf("%s is not set", name)
	}
	return v
}

// timed is the context of a test: none may hang.
func timed(t testing.TB) context.Context {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	t.Cleanup(cancel)
	return ctx
}

func open(t testing.TB, change ...func(*Config)) (*Conn, context.Context) {
	t.Helper()
	cfg := serverConfig(t)
	for _, f := range change {
		f(cfg)
	}
	ctx := timed(t)
	c, err := ConnectConfig(ctx, cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c, ctx
}

func table() string {
	var b [4]byte
	rand.Read(b[:])
	return "go_" + hex.EncodeToString(b[:])
}

func exec(t testing.TB, c *Conn, ctx context.Context, sql string, params ...any) *Result {
	t.Helper()
	r, err := c.Exec(ctx, sql, params...)
	if err != nil {
		t.Fatalf("%s: %v", sql, err)
	}
	return r
}

func check(t testing.TB, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func same(t testing.TB, got, want any) {
	t.Helper()
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got    %#v\nwanted %#v", got, want)
	}
}

func fails(t testing.TB, err error, code string) *Error {
	t.Helper()
	var e *Error
	if !errors.As(err, &e) || e.Code != code {
		t.Fatalf("got %v, wanted %s", err, code)
	}
	return e
}

func numeric(s string) Numeric {
	n, err := ParseNumeric(s)
	if err != nil {
		panic(err)
	}
	return n
}

func types(r *Result) (out []string) {
	for _, c := range r.Columns {
		out = append(out, c.Type)
	}
	return out
}

func rowsOf(rows ...[]any) [][]any { return rows }

func TestTypesBothWays(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (id BIGINT PRIMARY KEY, b BOOLEAN, f FLOAT, s TEXT, n NUMERIC(10, 2), d DATE, "+
		"ts TIMESTAMP, tz TIMESTAMPTZ, iv INTERVAL, tags TEXT[])")
	row := []any{int64(1), true, 0.5, "héllo", numeric("123.45"), Date{2024, 2, 29},
		Timestamp{time.Date(2024, 3, 10, 14, 5, 6, 500_000_000, time.UTC)},
		time.Date(2024, 3, 10, 12, 0, 0, 0, time.UTC), Interval{1, 2, 3_000_000}, []any{"a", nil, "c"}}
	r := exec(t, c, ctx, "INSERT INTO "+n+" VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)", row...)
	same(t, []any{r.Command, r.Count}, []any{"INSERT", int64(1)})
	r = exec(t, c, ctx, "SELECT * FROM "+n)
	same(t, r.Rows, rowsOf(row))
	same(t, types(r), []string{"bigint", "boolean", "double precision", "text", "numeric", "date", "timestamp",
		"timestamptz", "interval", "text[]"})
	same(t, r.Records()[0]["s"], "héllo")
	// NULLs, big integers, a duration, text parameters.
	exec(t, c, ctx, "INSERT INTO "+n+" (id, iv) VALUES ($1, $2)", int64(1)<<62, 24*time.Hour+5*time.Second)
	same(t, exec(t, c, ctx, "SELECT b, iv FROM "+n+" WHERE id = $1", int64(1)<<62).Rows,
		rowsOf([]any{nil, Interval{0, 0, 86_405_000_000}}))
	same(t, exec(t, c, ctx, "SELECT id FROM "+n+" WHERE d = $1", "2024-02-29").Rows, rowsOf([]any{int64(1)}))
	same(t, exec(t, c, ctx, "SELECT 1.50 + 1, 7 / 2.0").Rows, rowsOf([]any{numeric("2.50"), numeric("3.5000000000000000")}))
	// A wall clock keeps its reading whatever its zone; an instant is one.
	at := time.Date(2024, 7, 1, 10, 0, 0, 0, time.FixedZone("east", 2*3600))
	var wall, instant time.Time
	check(t, c.QueryRow(ctx, "SELECT $1::timestamp, $2::timestamptz", Timestamp{at}, at).Scan(&wall, &instant))
	if wall.Hour() != 10 || !instant.Equal(at) {
		t.Error(wall, instant)
	}
	// And as columns are scanned.
	var (
		id     int
		b      bool
		s, num string
		day    time.Time
		tags   []*string
		iv     Interval
	)
	check(t, c.QueryRow(ctx, "SELECT id, b, s, n, d, tags, iv, f FROM "+n+" WHERE id = 1").Scan(&id, &b, &s, &num, &day, &tags, &iv, nil))
	if id != 1 || !b || s != "héllo" || num != "123.45" || day.Day() != 29 || len(tags) != 3 || tags[1] != nil || *tags[2] != "c" || iv.Months != 1 {
		t.Error(id, b, s, num, day, tags, iv)
	}
	if err := c.QueryRow(ctx, "SELECT id FROM "+n+" WHERE false").Scan(&id); err != ErrNoRows {
		t.Error(err)
	}
}

func TestCoreTypes(t *testing.T) {
	c, ctx := open(t)
	n := table()
	mood := n + "_mood"
	exec(t, c, ctx, "CREATE TYPE "+mood+" AS ENUM ('sad', 'happy')")
	exec(t, c, ctx, "CREATE TABLE "+n+" (s SMALLINT, i INTEGER, r REAL, b BYTEA, tm TIME, ch CHAR(3), ip INET, net CIDR, m "+mood+")")
	row := []any{int16(-2), int32(70000), float32(0.1), []byte{0, 255}, NewTime(12, 34, 56, 500_000), "ab ",
		netip.MustParsePrefix("10.1.2.3/8"), Cidr{netip.MustParsePrefix("2001:db8::/32")}, "happy"}
	exec(t, c, ctx, "INSERT INTO "+n+" VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)", row...)
	r := exec(t, c, ctx, "SELECT * FROM "+n)
	same(t, r.Rows, rowsOf(row))
	same(t, types(r), []string{"smallint", "integer", "real", "bytea", "time", "character", "inet", "cidr", mood})
	r = exec(t, c, ctx, "SELECT $1::inet, time '24:00'", netip.MustParseAddr("::1"))
	same(t, r.Rows, rowsOf([]any{netip.MustParsePrefix("::1/128"), NewTime(24, 0, 0, 0)}))
	same(t, exec(t, c, ctx, "SELECT count(*) FROM "+n+" WHERE b = $1 AND ip <<= $2", []byte{0, 255},
		Cidr{netip.MustParsePrefix("10.0.0.0/8")}).Rows, rowsOf([]any{int64(1)}))
	_, err := c.Exec(ctx, "SELECT $1::cidr", Cidr{netip.MustParsePrefix("10.0.0.1/8")})
	fails(t, err, "22P02")
	// A date past year 9999.
	same(t, exec(t, c, ctx, "SELECT DATE '9999-12-31' + 10").Rows, rowsOf([]any{Date{10000, 1, 10}}))
}

func TestRegisteredTypes(t *testing.T) {
	c, ctx := open(t)
	n := table()
	u, err := ParseUUID("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
	check(t, err)
	exec(t, c, ctx, "CREATE TABLE "+n+" (id UUID PRIMARY KEY, v vector(3), sv sparsevec(100000), doc JSON)")
	v := []float32{-1, 0.5, 1e-7}
	sv := SparseVectorOf(map[uint32]float32{99999: 2, 0: 1, 5: 0}, 100000)
	exec(t, c, ctx, "INSERT INTO "+n+" VALUES ($1, $2, $3, $4)", u, v, sv, map[string]any{"name": "Ann", "tags": []string{"a", "b"}, "n": 2.5})
	r := exec(t, c, ctx, "SELECT id, v, sv, doc, id::text, v::text, sv::text, gen_random_uuid() FROM "+n)
	same(t, types(r)[:4], []string{"uuid", "vector", "sparsevec", "json"})
	same(t, r.Rows[0][:3], []any{u, v, sv})
	same(t, r.Rows[0][4:7], []any{u.String(), "[-1,0.5,1e-7]", sv.String()})
	if made := r.Rows[0][7].(UUID); made[6]>>4 != 4 {
		t.Error(made)
	}
	var doc struct {
		Name string
		Tags []string
		N    float64
	}
	var text string
	check(t, c.QueryRow(ctx, "SELECT doc, doc FROM "+n+" WHERE id = $1", strings.ToUpper(u.String())).Scan(&doc, &text))
	if doc.Name != "Ann" || len(doc.Tags) != 2 || doc.N != 2.5 || !json.Valid([]byte(text)) {
		t.Error(doc, text)
	}
	same(t, exec(t, c, ctx, "SELECT $1::text", JSON{[]any{1, "two", nil}}).Rows, rowsOf([]any{`[1, "two", null]`}))
	// Refused by the types' checks, the connection going on.
	_, err = c.Exec(ctx, "UPDATE "+n+" SET v = $1", []float32{1})
	if !strings.HasPrefix(ErrorCode(err), "22") {
		t.Error(err)
	}
	_, err = c.Exec(ctx, "UPDATE "+n+" SET sv = $1", SparseVector{3, []uint32{3}, []float32{1}})
	fails(t, err, "22000")
	_, err = c.Exec(ctx, "SELECT $1", Ext{"go_nosuch", []byte{1}})
	fails(t, err, "42704")
	_, err = c.Exec(ctx, "SELECT '{bad'::json")
	fails(t, err, "22P02")
	// Arrays.
	var us []UUID
	check(t, c.QueryRow(ctx, "SELECT ARRAY[$1, $1]", u.String()).Scan(&us))
	same(t, us, []UUID{u, u})
	var ints []int
	check(t, c.QueryRow(ctx, "SELECT $1::int[]", []int{3, 4}).Scan(&ints))
	same(t, ints, []int{3, 4})
}

// Arrays of json and uuid came with 0.5.0.
func TestJSONAndUUIDArrays(t *testing.T) {
	c, ctx := open(t)
	if _, err := c.Exec(ctx, "SELECT ARRAY['1'::json]"); err != nil {
		var e *Error
		if !errors.As(err, &e) || e.Code != "0A000" {
			t.Fatal(err)
		}
		t.Skip("an older server")
	}
	n := table()
	u, err := ParseUUID("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
	check(t, err)
	exec(t, c, ctx, "CREATE TABLE "+n+" (docs JSON[], ids UUID[])")
	exec(t, c, ctx, "INSERT INTO "+n+" VALUES ($1, $2)", []any{map[string]any{"a": 1}, nil, JSON{"two"}}, []any{u, nil})
	same(t, exec(t, c, ctx, "SELECT docs, ids FROM "+n).Rows,
		rowsOf([]any{[]any{json.RawMessage(`{"a": 1}`), nil, json.RawMessage(`"two"`)}, []any{u, nil}}))
}

func TestErrors(t *testing.T) {
	c, ctx := open(t)
	n := table()
	_, err := c.Exec(ctx, "SELECT * FROM nosuch")
	fails(t, err, "42P01")
	_, err = c.Exec(ctx, "SELECT 1 / 0")
	fails(t, err, "22012")
	exec(t, c, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY)")
	exec(t, c, ctx, "INSERT INTO "+n+" VALUES (1)")
	_, err = c.Exec(ctx, "INSERT INTO "+n+" VALUES (1)")
	fails(t, err, "23505")
	_, err = c.Exec(ctx, "SELECT ib FROM "+n)
	same(t, fails(t, err, "42703").Hint, `Perhaps you meant column "id".`)
	// A parameter that cannot be sent: nothing is.
	_, err = c.Exec(ctx, "SELECT $1", struct{}{})
	fails(t, err, "22000")
	// Several statements: results until the first error.
	rs, err := c.QueryAll(ctx, "SELECT 1; SELECT 1 / 0; SELECT 2")
	fails(t, err, "22012")
	same(t, len(rs), 1)
	rs, err = c.QueryAll(ctx, "SELECT 1::int; SELECT 2::int")
	check(t, err)
	same(t, rs[1].Rows, rowsOf([]any{int32(2)}))
	rs, err = c.QueryText(ctx, "SELECT 1.50, NULL")
	check(t, err)
	same(t, rs[0].Rows, rowsOf([]any{"1.50", nil}))
	check(t, c.Ping(ctx))
}

// one runs a statement of one value and gives it, as text.
func one(t testing.TB, c *Conn, ctx context.Context, sql string, params ...any) string {
	t.Helper()
	var s string
	if err := c.QueryRow(ctx, sql, params...).Scan(&s); err != nil {
		t.Fatalf("%s: %v", sql, err)
	}
	return s
}

func TestStreamedRows(t *testing.T) {
	c, ctx := open(t)
	big := "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b"
	// Ten billion rows: only what is read is produced.
	rows, err := c.QueryFetch(ctx, 500, big)
	check(t, err)
	n := 0
	for n < 1201 && rows.Next() {
		n++
	}
	check(t, rows.Close())
	same(t, []any{n, rows.Count(), rows.Err()}, []any{1201, int64(1500), nil})
	same(t, one(t, c, ctx, "SELECT 1"), "1")
	rows, err = c.QueryFetch(ctx, 100, "SELECT i FROM generate_series(1, 2500) i")
	check(t, err)
	sum := 0
	for rows.Next() {
		var i int
		check(t, rows.Scan(&i))
		sum += i
	}
	same(t, []any{sum, rows.Err(), rows.Command(), rows.Count()}, []any{2500 * 2501 / 2, nil, "SELECT", int64(2500)})
	// An error before the first row is Query's; after rows, Err's.
	_, err = c.Query(ctx, "SELECT nope")
	fails(t, err, "42703")
	rows, err = c.QueryFetch(ctx, 64, "SELECT 1 / (300 - i) FROM generate_series(1, 400) i")
	check(t, err)
	for n = 0; rows.Next(); n++ {
	}
	fails(t, rows.Err(), "22012")
	same(t, n, 299)
	// Stopped by another statement: an error, not an end.
	rows, err = c.Query(ctx, big)
	check(t, err)
	rows.Next()
	same(t, one(t, c, ctx, "SELECT 2"), "2")
	if rows.Next() || rows.Err() != ErrStopped {
		t.Error(rows.Err())
	}
	_, err = c.Query(ctx, "SELECT 1; SELECT 2")
	fails(t, err, "42601")
	same(t, c.Status(), StatusIdle)
	// A statement without rows.
	rows, err = c.Query(ctx, "SET timezone = 'UTC'")
	check(t, err)
	if rows.Next() || rows.Err() != nil || rows.Command() != "SET" {
		t.Error(rows.Err(), rows.Command())
	}
}
