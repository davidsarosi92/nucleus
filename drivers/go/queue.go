// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"errors"
	"fmt"
	"time"
)

// Queue is a task queue's tasks (CREATE QUEUE; nucleus DOCS.md section
// 8.45): added, taken under a lease, finished with their work, failed.  A
// task is its columns by name: "id", "attempt", then the queue's.
type Queue struct {
	c    *Conn
	name string
}

// QueueOf names a queue; no message is sent.
func (c *Conn) QueueOf(name string) *Queue { return &Queue{c, name} }

// Add adds a task, in the connection's transaction, and returns its id.
// values are its columns, the queue's own "priority" (lower first) and
// "available_at" (a delay) among them if given.
func (q *Queue) Add(ctx context.Context, values map[string]any) (int64, error) {
	sql, params := insert(q.name, values)
	r, err := q.c.Exec(ctx, sql+" RETURNING id", params...)
	if err != nil {
		return 0, err
	}
	var id int64
	err = r.one(&id)
	return id, err
}

func milliseconds(d time.Duration) string {
	return fmt.Sprintf("interval '%d milliseconds'", d.Milliseconds())
}

// Take is the next tasks available, at most limit, leased for lease (0: the
// queue's own): a transaction of its own unless the connection is in one.
func (q *Queue) Take(ctx context.Context, limit int, lease time.Duration) ([]Entry, error) {
	sql := fmt.Sprintf("TAKE FROM %s LIMIT %d", quoteIdent(q.name), max(limit, 1))
	if lease > 0 {
		sql += " LEASE " + milliseconds(lease)
	}
	r, err := q.c.Exec(ctx, sql)
	if err != nil {
		return nil, err
	}
	return r.Records(), nil
}

// Finish ends a task, deleted in the connection's transaction — the one its
// work is in; 55000 when its attempt no longer holds it.
func (q *Queue) Finish(ctx context.Context, task Entry) error {
	_, err := q.c.Exec(ctx, "FINISH TASK $1 OF "+quoteIdent(q.name)+" ATTEMPT $2", task["id"], task["attempt"])
	return err
}

// Fail gives a task up with why (nil: none kept): "retry", available again
// after the queue's backoff, or "dead", a dead letter, its last attempt.
func (q *Queue) Fail(ctx context.Context, task Entry, why error) (string, error) {
	return q.fail(ctx, task, why, "")
}

// FailFor is Fail with the time after which the task is available again.
func (q *Queue) FailFor(ctx context.Context, task Entry, why error, retryAfter time.Duration) (string, error) {
	return q.fail(ctx, task, why, " RETRY AFTER "+milliseconds(max(retryAfter, 0)))
}

func (q *Queue) fail(ctx context.Context, task Entry, why error, retry string) (string, error) {
	sql := "FAIL TASK $1 OF " + quoteIdent(q.name) + " ATTEMPT $2"
	params := []any{task["id"], task["attempt"]}
	if why != nil {
		sql += " ERROR $3"
		params = append(params, why.Error())
	}
	r, err := q.c.Exec(ctx, sql+retry, params...)
	if err != nil {
		return "", err
	}
	var what string
	err = r.one(&what)
	return what, err
}

// conflictRetries is how often a task's work runs again after conflicts
// before the task is left to its lease.
const conflictRetries = 10

// Process takes up to limit tasks (their lease: 0 the queue's) and does
// each exactly once: in a transaction, work on this connection, then Finish,
// then the commit, the work and the task's end together.  A task whose work
// returns an error is rolled back and failed with the error's text; a
// conflict (40001) runs its work again, until its finish says that the lease
// ran out and another took it: then it is left to that one.  It returns how
// many were finished; the error is one of the connection's, the context's or
// the queue's.  Not inside a transaction of the caller's.
func (q *Queue) Process(ctx context.Context, limit int, lease time.Duration, work func(Entry) error) (int, error) {
	tasks, err := q.Take(ctx, limit, lease)
	if err != nil {
		return 0, err
	}
	finished := 0
tasks:
	for _, task := range tasks {
		for try := range conflictRetries {
			err := q.c.Transaction(ctx, func() error {
				if err := work(task); err != nil {
					return err
				}
				return q.Finish(ctx, task)
			})
			if err == nil {
				finished++
				continue tasks
			}
			if ctx.Err() != nil {
				// Not the task's fault: its lease gives it back.
				return finished, err
			}
			if q.c.Broken() {
				return finished, err
			}
			switch ErrorCode(err) {
			case "40001":
				if err := backOff(ctx, try); err != nil {
					return finished, err
				}
				continue
			case "55000":
				continue tasks
			}
			_, failed := q.Fail(ctx, task, bare(err))
			if code := ErrorCode(failed); failed != nil && code != "40001" && code != "55000" {
				return finished, failed
			}
			continue tasks
		}
	}
	return finished, nil
}

// bare is an error as a dead letter keeps it: the server's message
// without this driver's prefix.
func bare(err error) error {
	if e, ok := err.(*Error); ok {
		return errors.New(e.Message)
	}
	return err
}
