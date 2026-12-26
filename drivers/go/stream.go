// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"fmt"
	"maps"
	"math"
	"slices"
	"strings"
	"time"
)

// Stream is a stream's entries (CREATE STREAM; nucleus DOCS.md section
// 8.43): appended, consumed by a group, waited for.
type Stream struct {
	c    *Conn
	name string
}

// StreamOf names a stream; no message is sent.
func (c *Conn) StreamOf(name string) *Stream { return &Stream{c, name} }

// Entry is a stream's entry or a queue's task: its columns by name.
type Entry = map[string]any

// Append appends an entry, in the connection's transaction; its seq and its
// time are the commit's.
func (s *Stream) Append(ctx context.Context, values map[string]any) error {
	sql, params := insert(s.name, values)
	_, err := s.c.Exec(ctx, sql, params...)
	return err
}

func insert(table string, values map[string]any) (string, []any) {
	if len(values) == 0 {
		return "INSERT INTO " + quoteIdent(table) + " DEFAULT VALUES", nil
	}
	names := slices.Sorted(maps.Keys(values))
	marks := make([]string, len(names))
	params := make([]any, len(names))
	for i, n := range names {
		params[i] = values[n]
		marks[i] = fmt.Sprintf("$%d", i+1)
		names[i] = quoteIdent(n)
	}
	return fmt.Sprintf("INSERT INTO %s (%s) VALUES (%s)", quoteIdent(table),
		strings.Join(names, ", "), strings.Join(marks, ", ")), params
}

// Consume is group's next entries, at most limit, "seq" among their
// columns; the group's position moves past them in the connection's
// transaction: committed with the work done on them, or not at all.
func (s *Stream) Consume(ctx context.Context, group string, limit int) ([]Entry, error) {
	r, err := s.c.Exec(ctx, "CONSUME FROM "+quoteIdent(s.name)+" GROUP "+quoteIdent(group)+" LIMIT $1", limit)
	if err != nil {
		return nil, err
	}
	return r.Records(), nil
}

// Position is the last seq group consumed.
func (s *Stream) Position(ctx context.Context, group string) (int64, error) {
	var at int64
	err := s.c.QueryRow(ctx, "SELECT stream_position($1, $2)", s.name, group).Scan(&at)
	return at, err
}

// Wait waits until the stream has an entry after seq after, or timeout has
// passed, the server holding no transaction for it; the stream's newest seq.
func (s *Stream) Wait(ctx context.Context, after int64, timeout time.Duration) (int64, error) {
	body := le.AppendUint64(putStr(nil, s.name), uint64(after))
	ms := min(max(timeout.Milliseconds(), 0), math.MaxUint32)
	r, err := s.c.ask(ctx, 'w', 10, le.AppendUint32(body, uint32(ms)))
	if err != nil {
		return 0, err
	}
	var seq int64
	err = r.one(&seq)
	return seq, err
}

// Process handles group's next batch exactly once: in a transaction, work
// is given its next entries, at most limit — one waited for up to wait when
// there is none — and does its writes on this connection; the commit takes
// them and the group's position together.  A conflict (another consumer of
// the group took the entries) runs it again; an error of work's rolls all
// back and is returned.  It returns how many entries were processed (0: none
// came in time).  Not inside a transaction of the caller's.
func (s *Stream) Process(ctx context.Context, group string, limit int, wait time.Duration, work func([]Entry) error) (int, error) {
	waited := false
	for try := 0; ; try++ {
		n, at := 0, int64(0)
		err := s.c.Transaction(ctx, func() error {
			entries, err := s.Consume(ctx, group, limit)
			if err != nil {
				return err
			}
			if n = len(entries); n == 0 {
				at, err = s.Position(ctx, group)
				return err
			}
			return work(entries)
		})
		switch {
		case ErrorCode(err) == "40001" && !s.c.Broken():
			if err := backOff(ctx, try); err != nil {
				return 0, err
			}
			continue
		case err != nil:
			return 0, err
		case n > 0 || waited || wait <= 0:
			return n, nil
		}
		if _, err := s.Wait(ctx, at, wait); err != nil {
			return 0, err
		}
		waited = true
	}
}

// backOff pauses before a conflict's try is run again: up to 64 ms.
func backOff(ctx context.Context, try int) error {
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-time.After(time.Millisecond << min(try, 6)):
		return nil
	}
}
