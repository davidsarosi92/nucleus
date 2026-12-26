// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bytes"
	"context"
	"fmt"
	"slices"
	"sync/atomic"
	"time"
)

// Subscription is a live query (SUBSCRIBE; nucleus DOCS.md section 8.47):
// its result, kept on this side as commits change it.
type Subscription struct {
	c       *Conn
	name    string
	columns []Column
	rows    [][]any
	raw     [][]byte // each row as it came: what tells equal ones
	at      int64
}

// Change is a row of a batch: Diff copies of Row came (+n) or went (-n); an
// update is a -1 and a +1.
type Change struct {
	Diff int64
	Row  []any
}

var subscriptions atomic.Uint64

// Subscribe subscribes to a query, its parameters bound now.  Not inside a
// transaction.
func (c *Conn) Subscribe(ctx context.Context, sql string, params ...any) (*Subscription, error) {
	s := &Subscription{c: c, name: fmt.Sprintf("nc_live_%d", subscriptions.Add(1))}
	if _, err := s.batch(ctx, "SUBSCRIBE "+s.name+" AS "+sql, params...); err != nil {
		return nil, err
	}
	return s, nil
}

// batch runs a statement whose rows are changes, and applies them.
func (s *Subscription) batch(ctx context.Context, sql string, params ...any) ([]Change, error) {
	out := []Change{}
	var raw [][]byte
	var at []int64
	err := s.c.run(ctx, sql, params, formatTyped, 0, func(q *request) (bool, error) {
		defer q.end()
		rs, err := q.repliesTo(func(r *Result, body []byte) error {
			if len(r.Columns) < 2 {
				return errAnswer
			}
			m := reader{b: body}
			when, _ := m.value().(int64)
			diff, _ := m.value().(int64)
			row, err := decodeRow(r.Columns[2:], m.b)
			if err != nil {
				return err
			}
			at, raw = append(at, when), append(raw, m.b)
			out = append(out, Change{diff, row})
			return nil
		})
		if len(rs) > 0 && s.columns == nil && len(rs[0].Columns) >= 2 {
			s.columns = rs[0].Columns[2:]
		}
		return len(rs) == 0, err
	})
	if err != nil {
		return nil, err
	}
	for i, ch := range out {
		s.at = max(s.at, at[i])
		for range ch.Diff {
			s.rows, s.raw = append(s.rows, ch.Row), append(s.raw, raw[i])
		}
		for range -ch.Diff {
			k := slices.IndexFunc(s.raw, func(b []byte) bool { return bytes.Equal(b, raw[i]) })
			if k < 0 {
				return nil, failure("", "a row left the live query that was not in it")
			}
			s.rows, s.raw = slices.Delete(s.rows, k, k+1), slices.Delete(s.raw, k, k+1)
		}
	}
	return out, nil
}

// Changes is the next batch, applied to Rows: waited for up to wait for a
// commit that changes the result; empty when none came.  An error of the
// server's ends the subscription there (its table dropped, a privilege taken
// back).
func (s *Subscription) Changes(ctx context.Context, wait time.Duration) ([]Change, error) {
	return s.batch(ctx, "CHANGES "+s.name+" WAIT $1", max(wait.Milliseconds(), 0))
}

// Rows is the result as of the last batch: the first in the query's order,
// rows that came after appended.  It is the subscription's own, changed by
// Changes.
func (s *Subscription) Rows() [][]any { return s.rows }

// Records gives Rows as maps by column name.
func (s *Subscription) Records() []map[string]any {
	return (&Result{Columns: s.columns, Rows: s.rows}).Records()
}

// Columns are the query's.
func (s *Subscription) Columns() []Column { return s.columns }

// Name is the subscription's in the session: CHANGES and UNSUBSCRIBE take it.
func (s *Subscription) Name() string { return s.name }

// At is the commit of the last batch.
func (s *Subscription) At() int64 { return s.at }

// Close ends it (UNSUBSCRIBE).
func (s *Subscription) Close(ctx context.Context) error {
	_, err := s.c.Exec(ctx, "UNSUBSCRIBE "+s.name)
	return err
}
