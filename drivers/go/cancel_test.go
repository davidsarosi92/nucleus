// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"errors"
	"os"
	"testing"
	"time"
)

const longQuery = "SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b WHERE a.a + b.b = -1"

// older says that the server is from before 0.4.8: it cancels nothing, so a
// request given up takes its connection along; no session is ended either.
func older() bool { return os.Getenv("NUCLEUS_NO_CANCEL") != "" }

func canCancel(t *testing.T) {
	if older() {
		t.Skip("a server from before protocol 17")
	}
}

func checkCancellation(t *testing.T, change ...func(*Config)) {
	canCancel(t)
	c, ctx := open(t, change...)
	for _, run := range []func(context.Context) error{
		func(ctx context.Context) error { _, err := c.Exec(ctx, longQuery); return err },
		func(ctx context.Context) error { return c.QueryRow(ctx, longQuery).Scan(new(int64)) },
	} {
		// By a token, from another goroutine.
		token, err := c.CancelToken()
		check(t, err)
		said := make(chan bool, 1)
		time.AfterFunc(200*time.Millisecond, func() {
			ok, _ := token.Cancel(ctx)
			said <- ok
		})
		err = run(ctx)
		if e := fails(t, err, "57014"); errors.Is(e, context.Canceled) {
			t.Error("a token is no context", err)
		}
		if !<-said {
			t.Error("the cancellation said there was nothing to stop")
		}
		// The session goes on, and the token is spent.
		same(t, one(t, c, ctx, "SELECT 1"), "1")
		if ok, err := token.Cancel(ctx); ok || err != nil {
			t.Error(ok, err)
		}
		// By a context's end.
		id := c.SessionID()
		short, stop := context.WithTimeout(ctx, 200*time.Millisecond)
		began := time.Now()
		err = run(short)
		stop()
		fails(t, err, "57014")
		if !errors.Is(err, context.DeadlineExceeded) || time.Since(began) > 3*time.Second {
			t.Error(err, time.Since(began))
		}
		same(t, one(t, c, ctx, "SELECT 1"), "1")
		same(t, c.SessionID(), id)
	}
	// Early: the next statement, not the one after it.
	token, err := c.CancelToken()
	check(t, err)
	if ok, err := token.Cancel(ctx); !ok || err != nil {
		t.Error(ok, err)
	}
	_, err = c.Exec(ctx, "SELECT 1")
	fails(t, err, "57014")
	same(t, one(t, c, ctx, "SELECT 1"), "1")
	// Counted right past a pipeline.
	_, err = c.Pipeline(ctx, []Statement{{SQL: "SELECT 1"}, {SQL: "SELECT 2"}})
	check(t, err)
	token, err = c.CancelToken()
	check(t, err)
	exec(t, c, ctx, "SELECT 1")
	if ok, _ := token.Cancel(ctx); ok {
		t.Error("a spent token stopped something")
	}
	// A context ended before: nothing is sent.
	over, stop := context.WithCancel(ctx)
	stop()
	if _, err := c.Exec(over, "SELECT 1"); !errors.Is(err, context.Canceled) {
		t.Error(err)
	}
}

func TestCancellation(t *testing.T) { checkCancellation(t) }

func TestCancellationOverTLS(t *testing.T) {
	ca := env(t, "NUCLEUS_TLS_CA")
	checkCancellation(t, func(c *Config) { c.TLSCA = ca })
}

func TestCancellationOverAUnixSocket(t *testing.T) {
	path := env(t, "NUCLEUS_SOCKET")
	checkCancellation(t, func(c *Config) { c.Host = path })
}

func TestALateCancellationStopsNothing(t *testing.T) {
	canCancel(t)
	c, ctx := open(t)
	// Tokens of statements that ended, used while the next one runs.
	busy := "SELECT count(*) FROM generate_series(1, 3000000) a WHERE a.a % 7 = 3"
	for range 5 {
		token, err := c.CancelToken()
		check(t, err)
		exec(t, c, ctx, "SELECT 1")
		said := make(chan bool, 20)
		go func() {
			for range cap(said) {
				ok, err := token.Cancel(ctx)
				said <- ok || err != nil
				time.Sleep(2 * time.Millisecond)
			}
			close(said)
		}()
		same(t, one(t, c, ctx, busy), "428572")
		for bad := range said {
			if bad {
				t.Error("a late cancellation said it stopped something, or failed")
			}
		}
	}
	// Contexts that end around when their statement does: whatever the race
	// gives that one, the statement after is never touched.
	// (A limit of their own: what came before may have taken most of the
	// test's on a busy machine, and its end would stop a statement too.)
	ctx, done := context.WithTimeout(context.Background(), 60*time.Second)
	defer done()
	about := "SELECT count(*) FROM generate_series(1, 40000) a WHERE a.a % 7 = 3"
	began := time.Now()
	for range 20 {
		exec(t, c, ctx, about)
	}
	takes := time.Since(began) / 20
	cut, late, ran := 0, 0, 0
	for i := range 600 {
		// (Enough by then on a slow machine.)
		if time.Since(began) > 12*time.Second && i >= 60 && cut+late > 0 {
			break
		}
		ran++
		short, stop := context.WithTimeout(ctx, takes*time.Duration(i%60)/40)
		_, err := c.Exec(short, about)
		switch {
		case err == nil && short.Err() != nil:
			late++
		case err != nil && !errors.Is(err, context.DeadlineExceeded):
			t.Fatal(err)
		case ErrorCode(err) == "57014":
			cut++
		}
		stop()
		r, err := c.Exec(ctx, about+" OR a.a = $1", 7*i+7)
		if ctx.Err() != nil {
			t.Fatalf("too slow a machine: %d statements in %v", ran, time.Since(began))
		}
		if err != nil {
			t.Fatalf("the statement after was stopped: %v", err)
		}
		same(t, r.Rows, rowsOf([]any{int64(5715)}))
	}
	t.Logf("of %d statements of %v, %d were stopped, %d finished though their context had ended; none of the %d after them was touched", ran, takes, cut, late, ran)
	if cut+late == 0 {
		t.Error("the race was not met")
	}
}

func TestCancelledInTheMiddle(t *testing.T) {
	canCancel(t)
	c, ctx := open(t)
	many := "SELECT a FROM generate_series(1, 100000000) a"
	// Rows being read: the error is the context's, not an end.
	short, stop := context.WithCancel(ctx)
	rows, err := c.QueryFetch(short, 10, many)
	check(t, err)
	n := 0
	for n <= 1000 && rows.Next() {
		if n++; n == 25 {
			stop()
			time.Sleep(50 * time.Millisecond)
		}
	}
	if n > 1000 || !errors.Is(rows.Err(), context.Canceled) {
		t.Error(n, rows.Err())
	}
	rows.Close()
	same(t, one(t, c, ctx, "SELECT 1"), "1")
	// Rows closed after their context ended, none read since.
	short, stop = context.WithCancel(ctx)
	rows, err = c.QueryFetch(short, 10, many)
	check(t, err)
	stop()
	time.Sleep(50 * time.Millisecond)
	rows.Close()
	same(t, one(t, c, ctx, "SELECT 2"), "2")
	// A pipeline: its long statements stopped one after another.
	short, stop = context.WithTimeout(ctx, 200*time.Millisecond)
	defer stop()
	began := time.Now()
	replies, _ := c.Pipeline(short, []Statement{{SQL: "SELECT 1"}, {SQL: longQuery}, {SQL: longQuery}, {SQL: longQuery}})
	if len(replies) != 4 || time.Since(began) > 5*time.Second {
		t.Fatal(len(replies), time.Since(began))
	}
	same(t, replies[0].Err, nil)
	for _, r := range replies[1:] {
		if !errors.Is(r.Err, context.DeadlineExceeded) {
			t.Error(r.Err)
		}
	}
	same(t, one(t, c, ctx, "SELECT 3"), "3")
	// More of them than the cancellations a server keeps for later ones.
	long := make([]Statement, 200)
	for i := range long {
		long[i].SQL = longQuery
	}
	short, stop = context.WithTimeout(ctx, 200*time.Millisecond)
	defer stop()
	began = time.Now()
	replies, _ = c.Pipeline(short, long)
	for _, r := range replies {
		if !errors.Is(r.Err, context.DeadlineExceeded) {
			t.Fatal(r.Err)
		}
	}
	if c.Broken() || time.Since(began) > 4*time.Second {
		t.Error(c.Broken(), time.Since(began))
	}
	same(t, one(t, c, ctx, "SELECT 4"), "4")
	// A transaction of the driver's own: rolled back, the session idle.
	name := table()
	exec(t, c, ctx, "CREATE TABLE "+name+" (id INT PRIMARY KEY)")
	big := make([][]any, 200_000)
	for i := range big {
		big[i] = []any{i}
	}
	short, stop = context.WithTimeout(ctx, 100*time.Millisecond)
	defer stop()
	_, err = c.ExecMany(short, "INSERT INTO "+name+" VALUES ($1)", big)
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Error(err)
	}
	same(t, c.Status(), StatusIdle)
	same(t, one(t, c, ctx, "SELECT count(*) FROM "+name), "0")
}
