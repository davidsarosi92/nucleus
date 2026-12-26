// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/netip"
	"sync"
	"testing"
	"time"
)

// The database/sql driver.

func pool(t *testing.T, change ...func(*Config)) (*sql.DB, context.Context) {
	t.Helper()
	cfg := serverConfig(t)
	for _, f := range change {
		f(cfg)
	}
	c, err := NewConnector(cfg)
	check(t, err)
	db := sql.OpenDB(c)
	t.Cleanup(func() { db.Close() })
	return db, timed(t)
}

type execer interface {
	ExecContext(context.Context, string, ...any) (sql.Result, error)
}

func run(t testing.TB, db execer, ctx context.Context, query string, args ...any) sql.Result {
	t.Helper()
	r, err := db.ExecContext(ctx, query, args...)
	if err != nil {
		t.Fatalf("%s: %v", query, err)
	}
	return r
}

// raw gives a pooled connection's own.
func raw(t testing.TB, c *sql.Conn, f func(*Conn)) {
	t.Helper()
	check(t, c.Raw(func(d any) error { f(d.(*DriverConn).Conn()); return nil }))
}

func TestSQLByName(t *testing.T) {
	cfg := serverConfig(t)
	db, err := sql.Open("nucleus", fmt.Sprintf("nucleus://nucleus:nucleus@%s:%d/nucleus", cfg.Host, cfg.Port))
	check(t, err)
	defer db.Close()
	check(t, db.PingContext(timed(t)))
	if _, err := sql.Open("nucleus", "nucleus://h?nope=1"); ErrorCode(err) != "22023" {
		t.Error(err)
	}
}

func TestSQLTypes(t *testing.T) {
	db, ctx := pool(t)
	n := table()
	run(t, db, ctx, "CREATE TABLE "+n+" (id BIGINT PRIMARY KEY, s TEXT, n NUMERIC(10, 2), r REAL, at TIMESTAMPTZ, d DATE, u UUID, "+
		"tags TEXT[], doc JSON, v vector(2), ip INET, b BYTEA, iv INTERVAL)")
	at := time.Date(2024, 7, 1, 10, 0, 0, 123_000, time.FixedZone("east", 7200))
	u := UUID{1, 2, 3}
	r := run(t, db, ctx, "INSERT INTO "+n+" VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)", 1, "é", numeric("12.50"),
		float32(0.1), at, Date{2024, 2, 29}, u, []string{"a", "b"}, map[string]int{"n": 3}, []float32{1, 2},
		netip.MustParseAddr("10.0.0.1"), []byte{1, 2}, 90*time.Second)
	k, err := r.RowsAffected()
	check(t, err)
	same(t, k, int64(1))
	if _, err := r.LastInsertId(); ErrorCode(err) != "0A000" {
		t.Error(err)
	}
	var (
		id   int
		s    sql.NullString
		num  Numeric
		f    float32
		when sql.Null[time.Time]
		d    Date
		back UUID
		tags []string
		doc  map[string]int
		v    []float32
		ip   netip.Addr
		b    []byte
		iv   Interval
	)
	check(t, db.QueryRowContext(ctx, "SELECT * FROM "+n+" WHERE at = $1", at).Scan(&id, &s, &num, &f, &when, &d, &back,
		ScanInto(&tags), ScanInto(&doc), ScanInto(&v), ScanInto(&ip), &b, &iv))
	same(t, []any{id, s.String, num, f, d, back, tags, doc, v, ip, b, iv}, []any{1, "é", numeric("12.50"), float32(0.1), Date{2024, 2, 29}, u,
		[]string{"a", "b"}, map[string]int{"n": 3}, []float32{1, 2}, netip.MustParseAddr("10.0.0.1"), []byte{1, 2}, Interval{0, 0, 90_000_000}})
	if !when.V.Equal(at) {
		t.Error(when.V)
	}
	var price float64
	var text, uuidText string
	var js json.RawMessage
	check(t, db.QueryRowContext(ctx, "SELECT n, n, u, doc FROM "+n).Scan(&price, &text, &uuidText, &js))
	same(t, []any{price, text, uuidText, json.Valid(js)}, []any{12.5, "12.50", u.String(), true})
	run(t, db, ctx, "INSERT INTO "+n+" (id, s) VALUES ($1, $2)", 2, sql.NullString{})
	check(t, db.QueryRowContext(ctx, "SELECT s FROM "+n+" WHERE id = 2").Scan(&s))
	same(t, s.Valid, false)
	if err := db.QueryRowContext(ctx, "SELECT id FROM "+n+" WHERE false").Scan(&id); err != sql.ErrNoRows {
		t.Error(err)
	}
	// What the columns are.
	rows, err := db.QueryContext(ctx, "SELECT id, n, tags FROM "+n)
	check(t, err)
	cols, err := rows.ColumnTypes()
	check(t, err)
	same(t, []any{cols[0].DatabaseTypeName(), cols[1].DatabaseTypeName(), cols[2].DatabaseTypeName(), cols[0].ScanType().String()},
		[]any{"BIGINT", "NUMERIC", "TEXT[]", "int64"})
	check(t, rows.Close())
	_, err = db.ExecContext(ctx, "SELECT $1", sql.Named("a", 1))
	fails(t, err, "0A000")
	_, err = db.ExecContext(ctx, "INSERT INTO "+n+" (id) VALUES (1)")
	fails(t, err, "23505")
}

func TestSQLStatementsAndTransactions(t *testing.T) {
	db, ctx := pool(t)
	n := table()
	run(t, db, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY)")
	st, err := db.PrepareContext(ctx, "INSERT INTO "+n+" VALUES ($1)")
	check(t, err)
	defer st.Close()
	for i := range 5 {
		_, err := st.ExecContext(ctx, i)
		check(t, err)
	}
	tx, err := db.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelSerializable, ReadOnly: true})
	check(t, err)
	var level string
	check(t, tx.QueryRowContext(ctx, "SHOW transaction_isolation").Scan(&level))
	same(t, level, "serializable")
	_, err = tx.ExecContext(ctx, "DELETE FROM "+n)
	fails(t, err, "25006")
	fails(t, tx.Commit(), "25P02")
	if _, err := db.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelLinearizable}); ErrorCode(err) != "0A000" {
		t.Error(err)
	}
	// Rows left open while another statement of the transaction runs: all
	// of them are still there.
	tx, err = db.BeginTx(ctx, nil)
	check(t, err)
	rows, err := tx.QueryContext(ctx, "SELECT i FROM generate_series(1, 5000) i")
	check(t, err)
	sum, i := 0, 0
	for rows.Next() {
		check(t, rows.Scan(&i))
		if sum += i; i == 3 {
			run(t, tx, ctx, "DELETE FROM "+n+" WHERE id = 0")
		}
	}
	check(t, rows.Err())
	same(t, sum, 5000*5001/2)
	check(t, tx.Rollback())
	count := func() (k int) {
		t.Helper()
		check(t, db.QueryRowContext(ctx, "SELECT count(*) FROM "+n).Scan(&k))
		return k
	}
	same(t, count(), 5)
	tx, err = db.BeginTx(ctx, nil)
	check(t, err)
	run(t, tx, ctx, "DELETE FROM "+n+" WHERE id = 4")
	check(t, tx.Commit())
	same(t, count(), 4)
	// A transaction whose context ends is rolled back.
	short, stop := context.WithCancel(ctx)
	defer stop()
	tx, err = db.BeginTx(short, nil)
	check(t, err)
	run(t, tx, ctx, "DELETE FROM "+n)
	stop()
	if err := tx.Commit(); err == nil {
		t.Error("committed after its context ended")
	}
	same(t, count(), 4)
}

func TestSQLSessionsAreReset(t *testing.T) {
	db, ctx := pool(t)
	db.SetMaxOpenConns(1)
	c, err := db.Conn(ctx)
	check(t, err)
	var id uint32
	raw(t, c, func(c *Conn) { id = c.SessionID() })
	run(t, c, ctx, "SET timezone = 'Europe/Budapest'")
	run(t, c, ctx, "SET nucleus.tenant = 'one'")
	run(t, c, ctx, "BEGIN")
	check(t, c.Close())
	c, err = db.Conn(ctx)
	check(t, err)
	defer c.Close()
	raw(t, c, func(c *Conn) { same(t, []any{c.SessionID(), c.Status()}, []any{id, StatusIdle}) })
	var zone string
	var tenant sql.NullString
	check(t, c.QueryRowContext(ctx, "SELECT current_setting('timezone'), current_setting('nucleus.tenant', true)").Scan(&zone, &tenant))
	if zone != "UTC" || tenant.String != "" {
		t.Error(zone, tenant)
	}
}

func TestSQLCancellation(t *testing.T) {
	canCancel(t)
	db, ctx := pool(t)
	db.SetMaxOpenConns(1)
	id := func() (id uint32) {
		c, err := db.Conn(ctx)
		check(t, err)
		defer c.Close()
		raw(t, c, func(c *Conn) { id = c.SessionID() })
		return id
	}
	was := id()
	var got int
	for range 5 {
		short, stop := context.WithTimeout(ctx, 60*time.Millisecond)
		if _, err := db.ExecContext(short, longQuery); !errors.Is(err, context.DeadlineExceeded) {
			t.Error(err)
		}
		stop()
		short, stop = context.WithTimeout(ctx, 60*time.Millisecond)
		if err := db.QueryRowContext(short, longQuery).Scan(&got); !errors.Is(err, context.DeadlineExceeded) {
			t.Error(err)
		}
		stop()
		check(t, db.QueryRowContext(ctx, "SELECT 7").Scan(&got))
		same(t, got, 7)
	}
	same(t, id(), was) // the same session through it all
	// A result whose context ends while it is read is an error.
	short, stop := context.WithCancel(ctx)
	defer stop()
	rows, err := db.QueryContext(short, "SELECT a FROM generate_series(1, 100000000) a")
	check(t, err)
	defer rows.Close()
	k := 0
	for rows.Next() {
		if k++; k == 10 {
			stop()
		}
	}
	if !errors.Is(rows.Err(), context.Canceled) {
		t.Error(k, rows.Err())
	}
}

func TestSQLDeadConnections(t *testing.T) {
	// A connection that died idle is seen before it is lent.
	for _, skip := range []bool{false, true} {
		db, ctx := pool(t, func(c *Config) { c.SkipReset = skip })
		db.SetMaxOpenConns(1)
		for range 3 {
			c, err := db.Conn(ctx)
			check(t, err)
			raw(t, c, func(c *Conn) { c.nc.Close() })
			c.Close()
			var got int
			check(t, db.QueryRowContext(ctx, "SELECT 1").Scan(&got))
		}
		if older() {
			continue
		}
		// Ended by the server, not by this side.
		c, err := db.Conn(ctx)
		check(t, err)
		var id int64
		check(t, c.QueryRowContext(ctx, "SELECT nc_session_id()").Scan(&id))
		check(t, c.Close())
		other, _ := open(t)
		exec(t, other, ctx, "SELECT nc_end_session($1)", id)
		time.Sleep(200 * time.Millisecond)
		var got int
		check(t, db.QueryRowContext(ctx, "SELECT 1").Scan(&got))
	}
}

func TestSQLManyGoroutines(t *testing.T) {
	db, ctx := pool(t)
	db.SetMaxOpenConns(4)
	n := table()
	run(t, db, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY)")
	var wg sync.WaitGroup
	for g := range 16 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := range 25 {
				id := g*100 + i
				if i%5 == 0 {
					short, stop := context.WithCancel(ctx)
					time.AfterFunc(time.Duration(i*20)*time.Microsecond, stop)
					db.QueryRowContext(short, "SELECT count(*) FROM generate_series(1, 1000)").Scan(new(int))
					stop()
				}
				if _, err := db.ExecContext(ctx, "INSERT INTO "+n+" VALUES ($1)", id); err != nil {
					t.Error(err)
					return
				}
				var back int
				if err := db.QueryRowContext(ctx, "SELECT id FROM "+n+" WHERE id = $1", id).Scan(&back); err != nil || back != id {
					t.Error(back, err)
					return
				}
			}
		}()
	}
	wg.Wait()
	var count int
	check(t, db.QueryRowContext(ctx, "SELECT count(*) FROM "+n).Scan(&count))
	same(t, count, 400)
}
