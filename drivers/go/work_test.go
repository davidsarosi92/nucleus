// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"
)

// Transactions, many statements at once, data in bulk.

func TestTransactions(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY)")
	insert := func(i int) error { _, err := c.Exec(ctx, "INSERT INTO "+n+" VALUES ($1)", i); return err }
	check(t, c.Transaction(ctx, func() error { return insert(1) }))
	why := errors.New("roll back")
	if err := c.Transaction(ctx, func() error { check(t, insert(2)); return why }); err != why {
		t.Error(err)
	}
	func() {
		defer func() {
			if recover() == nil {
				t.Error("the panic was swallowed")
			}
		}()
		c.Transaction(ctx, func() error { check(t, insert(3)); panic("oh") })
	}()
	// An error swallowed: what was not stored is not said to be.
	err := c.Transaction(ctx, func() error { insert(4); insert(1); return nil })
	fails(t, err, "25P02")
	err = c.Transaction(ctx, func() error { exec(t, c, ctx, "COMMIT"); return nil })
	fails(t, err, "25P01")
	same(t, c.Status(), StatusIdle)
	same(t, exec(t, c, ctx, "SELECT id FROM "+n).Rows, rowsOf([]any{int32(1)}))
	err = c.TransactionWith(ctx, TxOptions{Isolation: "SERIALIZABLE", ReadOnly: true}, func() error {
		same(t, one(t, c, ctx, "SHOW transaction_isolation"), "serializable")
		return insert(5)
	})
	fails(t, err, "25006")
	same(t, c.Status(), StatusIdle)
}

func TestPipeline(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (k INT PRIMARY KEY, v TEXT)")
	var in []Statement
	for i := range 3000 {
		in = append(in, Statement{"INSERT INTO " + n + " VALUES ($1, $2)", []any{i, fmt.Sprintf("v%d", i)}})
	}
	out, err := c.Pipeline(ctx, in)
	check(t, err)
	same(t, len(out), 3000)
	for _, r := range out {
		if r.Err != nil || r.Result.Count != 1 {
			t.Fatal(r)
		}
	}
	in = in[:0]
	for i := range 3000 {
		in = append(in, Statement{"SELECT v FROM " + n + " WHERE k = $1", []any{i}})
	}
	in[10], in[20], in[30] = Statement{SQL: "SELECT * FROM nosuch"}, Statement{}, Statement{SQL: "SELECT 1; SELECT 2::int"}
	out, err = c.Pipeline(ctx, in)
	check(t, err)
	fails(t, out[10].Err, "42P01")
	same(t, out[20].Err, nil)
	same(t, out[30].Result.Rows, rowsOf([]any{int32(2)}))
	for i, r := range out {
		if i != 10 && i != 20 && i != 30 {
			same(t, r.Result.Rows, rowsOf([]any{fmt.Sprintf("v%d", i)}))
		}
	}
	out, err = c.Pipeline(ctx, []Statement{{SQL: "BEGIN"}, {SQL: "INSERT INTO " + n + " VALUES (5000, 'x')"},
		{SQL: "SELECT 1 / 0"}, {SQL: "INSERT INTO " + n + " VALUES (5001, 'y')"}, {SQL: "ROLLBACK"}, {SQL: "SELECT count(*) FROM " + n}})
	check(t, err)
	fails(t, out[2].Err, "22012")
	fails(t, out[3].Err, "25P02")
	same(t, out[5].Result.Rows, rowsOf([]any{int64(3000)}))
	// A parameter that cannot be sent: nothing was.
	_, err = c.Pipeline(ctx, []Statement{{SQL: "DELETE FROM " + n}, {"SELECT $1", []any{struct{}{}}}})
	fails(t, err, "22000")
	same(t, one(t, c, ctx, "SELECT count(*) FROM "+n), "3000")
	// Statements longer than the window.
	long := strings.Repeat("x", 3*PipelineWindow)
	out, err = c.Pipeline(ctx, []Statement{{SQL: "SELECT 1"}, {"SELECT $1::text", []any{long}}, {"SELECT $1::text", []any{long}}})
	check(t, err)
	same(t, out[2].Err, nil)
	same(t, out[2].Result.Rows[0][0] == any(long), true)
}

func TestExecMany(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (k INT PRIMARY KEY, v TEXT)")
	sql := "INSERT INTO " + n + " VALUES ($1, $2)"
	rows := func(from, to int) (out [][]any) {
		for i := from; i < to; i++ {
			out = append(out, []any{i, "x"})
		}
		return out
	}
	count := func() string { t.Helper(); return one(t, c, ctx, "SELECT count(*) FROM "+n) }
	done, err := c.ExecMany(ctx, sql, rows(0, 5000))
	check(t, err)
	same(t, []any{done, c.Status(), count()}, []any{int64(5000), StatusIdle, "5000"})
	// A duplicate in the middle: none of them stays.
	_, err = c.ExecMany(ctx, sql, append(append(rows(5000, 6000), []any{10, "y"}), rows(6000, 7000)...))
	fails(t, err, "23505")
	same(t, []any{c.Status(), count()}, []any{StatusIdle, "5000"})
	_, err = c.ExecMany(ctx, sql, append(rows(5000, 6000), []any{struct{}{}, "y"}))
	fails(t, err, "22000")
	same(t, []any{c.Status(), count()}, []any{StatusIdle, "5000"})
	// Inside a block: in it.
	exec(t, c, ctx, "BEGIN")
	_, err = c.ExecMany(ctx, sql, rows(5000, 6000))
	check(t, err)
	same(t, c.Status(), StatusInTransaction)
	_, err = c.ExecMany(ctx, sql, rows(10, 11))
	fails(t, err, "23505")
	same(t, c.Status(), StatusFailed)
	exec(t, c, ctx, "ROLLBACK")
	same(t, count(), "5000")
}

func columnarTable(t *testing.T, c *Conn, ctx context.Context) string {
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY, b BOOLEAN, s SMALLINT, big BIGINT, r REAL, f FLOAT, "+
		"n NUMERIC(10, 2), tx TEXT, ch CHAR(3), bt BYTEA, d DATE, tm TIME, ts TIMESTAMP, tz TIMESTAMPTZ, "+
		"iv INTERVAL, u UUID, ip INET, net CIDR, arr INT[], doc JSON, v vector(2))")
	exec(t, c, ctx, "INSERT INTO "+n+" SELECT i, i % 2 = 0, i::smallint, i * 1000000000000, i / 4.0, i / 8.0, i / 3.0, "+
		"'v' || i, 'c' || (i % 10), decode('ff00', 'hex'), DATE '2024-01-01' + i, "+
		"TIME '12:00' + i * INTERVAL '1 second', TIMESTAMP '2024-01-01' + i * INTERVAL '1 hour', "+
		"TIMESTAMPTZ '2024-01-01 00:00Z' + i * INTERVAL '1 minute', i * INTERVAL '1 day', "+
		"gen_random_uuid(), '10.0.0.1'::inet, '10.0.0.0/8'::cidr, ARRAY[i, NULL], '{\"a\": 1}'::json, '[1,2]'::vector "+
		"FROM generate_series(1, 300) i")
	exec(t, c, ctx, "UPDATE "+n+" SET b = NULL, s = NULL, big = NULL, r = NULL, f = NULL, n = NULL, tx = NULL, "+
		"ch = NULL, bt = NULL, d = NULL, tm = NULL, ts = NULL, tz = NULL, iv = NULL, u = NULL, ip = NULL, net = NULL, "+
		"arr = NULL, doc = NULL, v = NULL WHERE id % 3 = 0")
	return n
}

func TestBatches(t *testing.T) {
	c, ctx := open(t)
	n := columnarTable(t, c, ctx)
	sql := "SELECT * FROM " + n + " ORDER BY id"
	want := exec(t, c, ctx, sql).Rows
	bs, err := c.QueryBatches(ctx, 128, sql)
	check(t, err)
	var got [][]any
	total := 0
	for bs.Next() {
		b := bs.Batch()
		ids, ok := b.ColumnNamed("id").Int32s()
		big, ok2 := b.ColumnNamed("big").Int64s()
		if !ok || !ok2 || len(ids) != b.Len() || len(big) != b.Len() {
			t.Fatal(ok, ok2, len(ids), len(big))
		}
		for i := range b.Len() {
			got = append(got, b.Row(i))
			if null := ids[i]%3 == 0; b.ColumnNamed("big").IsNull(i) != null || !null && big[i] != int64(ids[i])*1000000000000 {
				t.Fatal(i, ids[i], big[i])
			}
		}
		if _, ok := b.ColumnNamed("tx").Int64s(); ok {
			t.Error("text read as integers")
		}
		total += b.Len()
	}
	check(t, bs.Err())
	same(t, []any{total, bs.Count()}, []any{300, int64(300)})
	same(t, got, want)
	bs, err = c.QueryBatches(ctx, 0, "SELECT * FROM "+n+" WHERE false")
	check(t, err)
	if bs.Next() || bs.Err() != nil {
		t.Error(bs.Err())
	}
	bs, err = c.QueryBatches(ctx, 100, "SELECT 1 / (250 - i) FROM generate_series(1, 400) i")
	check(t, err)
	k := 0
	for bs.Next() {
		k += bs.Batch().Len()
	}
	fails(t, bs.Err(), "22012")
	same(t, k, 249)
	// Loaded back as columns: the same rows.
	copied := n + "_copy"
	exec(t, c, ctx, "CREATE TABLE "+copied+" AS SELECT * FROM "+n+" WHERE false")
	stored, err := c.Load(ctx, copied, nil, want)
	check(t, err)
	same(t, stored, int64(300))
	same(t, exec(t, c, ctx, "SELECT * FROM "+copied+" ORDER BY id").Rows, want)
}

type failingReader struct{ n int }

func (r *failingReader) Read(b []byte) (int, error) {
	if r.n--; r.n < 0 {
		return 0, errors.New("the disk is gone")
	}
	return copy(b, "77\n"), nil
}

type endless struct{}

func (endless) Read(b []byte) (int, error) { time.Sleep(time.Millisecond); return copy(b, "a\n"), nil }

func TestCopyAndLoad(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY, name TEXT DEFAULT 'none', score FLOAT, born DATE, at TIMESTAMPTZ, "+
		"n NUMERIC(8, 2), ok BOOLEAN, u UUID, tags TEXT[])")
	stored, err := c.CopyIn(ctx, "COPY "+n+" (id, name) FROM STDIN", strings.NewReader("1\tann\n2\t\\N\n"))
	check(t, err)
	same(t, stored, int64(2))
	stored, err = c.CopyIn(ctx, "COPY "+n+" (id, score) FROM STDIN WITH (FORMAT csv, HEADER)", strings.NewReader("id,score\n3,1.5\n"))
	check(t, err)
	same(t, stored, int64(1))
	_, err = c.CopyIn(ctx, "COPY "+n+" (id) FROM STDIN", strings.NewReader("9\n1\n"))
	if e := fails(t, err, "23505"); !strings.Contains(e.Message, "line 2") {
		t.Error(e)
	}
	_, err = c.CopyIn(ctx, "COPY "+n+" (id) FROM STDIN", &failingReader{1})
	if err == nil || !strings.Contains(err.Error(), "the disk is gone") {
		t.Error(err)
	}
	_, err = c.CopyIn(ctx, "COPY go_nosuch FROM STDIN", strings.NewReader("1\n"))
	fails(t, err, "42P01")
	u := UUID{1, 2, 3}
	at := time.Date(2024, 1, 2, 3, 4, 0, 0, time.UTC)
	stored, err = c.Load(ctx, n, nil, [][]any{
		{10, "x", 0.5, Date{2024, 1, 2}, at, numeric("1.25"), true, u, []any{"a", nil}},
		{11, nil, 1, nil, nil, 7, nil, u.String(), nil}})
	check(t, err)
	same(t, stored, int64(2))
	same(t, exec(t, c, ctx, "SELECT name, score, born, at, n, ok, u, tags FROM "+n+" WHERE id = 10").Rows,
		rowsOf([]any{"x", 0.5, Date{2024, 1, 2}, at, numeric("1.25"), true, u, []any{"a", nil}}))
	_, err = c.Load(ctx, n, []string{"id", "score"}, [][]any{{20, 1}, {21, 2.0}})
	check(t, err)
	same(t, exec(t, c, ctx, "SELECT name, score FROM "+n+" WHERE id = 21").Rows, rowsOf([]any{"none", 2.0}))
	if _, err = c.Load(ctx, n, []string{"id", "born"}, [][]any{{30, nil}, {31, "not a date"}}); !strings.HasPrefix(ErrorCode(err), "22") {
		t.Error(err)
	}
	if _, err = c.Load(ctx, n, []string{"id"}, [][]any{{int64(1) << 40}}); !strings.HasPrefix(ErrorCode(err), "22") {
		t.Error(err)
	}
	same(t, one(t, c, ctx, "SELECT count(*) FROM "+n+" WHERE id >= 30"), "0")
	// A COPY without data, through a plain query, is refused.
	if _, err = c.Exec(ctx, "COPY "+n+" FROM STDIN"); err == nil {
		t.Error("a COPY without its data went through")
	}
	same(t, one(t, c, ctx, "SELECT 1"), "1")
	// Past one batch.
	exec(t, c, ctx, "CREATE TABLE "+n+"_many (id INT PRIMARY KEY)")
	many := make([][]any, DefaultBatch+10)
	for i := range many {
		many[i] = []any{i}
	}
	stored, err = c.Load(ctx, n+"_many", []string{"id"}, many)
	check(t, err)
	same(t, stored, int64(len(many)))
	// Given up while the data comes: nothing stored, the session goes on.
	short, stop := context.WithTimeout(ctx, 50*time.Millisecond)
	defer stop()
	_, err = c.CopyIn(short, "COPY "+n+" (name) FROM STDIN", endless{})
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Error(err)
	}
	if !older() {
		same(t, one(t, c, ctx, "SELECT 1"), "1")
	}
}
