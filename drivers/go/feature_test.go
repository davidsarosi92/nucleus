// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bytes"
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"
)

// Documents, streams, queues, live queries, encrypted columns.

func TestDocuments(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE COLLECTION "+n)
	exec(t, c, ctx, "CREATE TABLE "+n+"_audit (n INT)")
	p := c.Collection(n)
	type m = map[string]any
	id, err := p.InsertOne(ctx, m{"_id": 1, "name": "ann", "age": 34})
	check(t, err)
	same(t, id, int64(1))
	ids, err := p.InsertMany(ctx, []any{m{"_id": 2, "name": "bob", "age": 25, "tags": []string{"x"}}, m{"_id": 3, "name": "cy", "age": 40}})
	check(t, err)
	same(t, ids, []any{int64(2), int64(3)})
	docs, err := p.Find(ctx, m{"age": m{"$gte": 25}}, FindOptions{Projection: m{"name": 1, "_id": 0}, Sort: D{{"age", -1}, {"name", 1}}, Skip: 1, Limit: 1})
	check(t, err)
	same(t, len(docs), 1)
	same(t, strings.ReplaceAll(string(docs[0]), " ", ""), `{"name":"ann"}`)
	count := func(filter any) int64 {
		t.Helper()
		k, err := p.CountDocuments(ctx, filter)
		check(t, err)
		return k
	}
	same(t, count(m{"age": m{"$gt": 30}}), int64(2))
	u, err := p.UpdateMany(ctx, m{}, m{"$max": m{"age": 30}}, false)
	check(t, err)
	same(t, u, UpdateResult{3, 1, nil})
	u, err = p.UpdateOne(ctx, m{"name": "dan"}, m{"$set": m{"age": 5}}, true)
	check(t, err)
	if u.Matched != 0 || u.UpsertedID == nil {
		t.Error(u)
	}
	u, err = p.ReplaceOne(ctx, m{"_id": 3}, m{"name": "cyrus"}, false)
	check(t, err)
	same(t, u, UpdateResult{1, 1, nil})
	var doc struct {
		ID   int `json:"_id"`
		Name string
	}
	check(t, p.FindOne(ctx, m{"_id": 3}, &doc))
	same(t, []any{doc.ID, doc.Name}, []any{3, "cyrus"})
	if err := p.FindOne(ctx, m{"_id": 99}, &doc); err != ErrNoRows {
		t.Error(err)
	}
	_, err = p.UpdateOne(ctx, m{}, m{"name": "x"}, false)
	fails(t, err, "22023")
	_, err = p.ReplaceOne(ctx, m{}, m{"$set": m{"a": 1}}, false)
	fails(t, err, "22023")
	k, err := p.DeleteOne(ctx, m{"age": m{"$gte": 30}})
	check(t, err)
	same(t, k, int64(1))
	k, err = p.DeleteMany(ctx, nil)
	check(t, err)
	same(t, k, int64(3))
	// In a transaction with a table: rolled back, then committed.
	for i, end := range []string{"ROLLBACK", "COMMIT"} {
		exec(t, c, ctx, "BEGIN")
		exec(t, c, ctx, "INSERT INTO "+n+"_audit VALUES (1)")
		_, err = p.InsertOne(ctx, m{"_id": 9})
		check(t, err)
		exec(t, c, ctx, end)
		same(t, count(nil), int64(i))
		same(t, one(t, c, ctx, "SELECT count(*) FROM "+n+"_audit"), fmt.Sprint(i))
	}
	_, err = c.Collection("go_nosuch").CountDocuments(ctx, nil)
	fails(t, err, "42P01")
}

func TestStreams(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE STREAM "+n+" (name TEXT NOT NULL, n INT)")
	exec(t, c, ctx, "CREATE TABLE "+n+"_done (seq BIGINT PRIMARY KEY, name TEXT)")
	s := c.StreamOf(n)
	at, err := s.Wait(ctx, 0, 20*time.Millisecond)
	check(t, err)
	same(t, at, int64(0))
	for i := range 5 {
		check(t, s.Append(ctx, Entry{"name": fmt.Sprintf("job%d", i), "n": i}))
	}
	at, err = s.Wait(ctx, 0, 20*time.Millisecond)
	check(t, err)
	same(t, at, int64(5))
	var done []any
	work := func(entries []Entry) error {
		for _, e := range entries {
			if _, err := c.Exec(ctx, "INSERT INTO "+n+"_done VALUES ($1, $2)", e["seq"], e["name"]); err != nil {
				return err
			}
			done = append(done, e["seq"])
		}
		return nil
	}
	for _, want := range []int{3, 2, 0} {
		k, err := s.Process(ctx, "workers", 3, 20*time.Millisecond, work)
		check(t, err)
		same(t, k, want)
	}
	same(t, done, []any{int64(1), int64(2), int64(3), int64(4), int64(5)})
	position := func(group string) int64 {
		t.Helper()
		at, err := s.Position(ctx, group)
		check(t, err)
		return at
	}
	same(t, position("workers"), int64(5))
	// The work failing: all rolled back, its error returned.
	check(t, s.Append(ctx, Entry{"name": "bad"}))
	why := errors.New("the work failed")
	_, err = s.Process(ctx, "workers", 100, 0, func([]Entry) error {
		exec(t, c, ctx, "INSERT INTO "+n+"_done VALUES (99, 'x')")
		return why
	})
	same(t, []any{err, c.Status(), position("workers")}, []any{why, StatusIdle, int64(5)})
	same(t, one(t, c, ctx, "SELECT count(*) FROM "+n+"_done"), "5")
	// In the caller's transaction; another group apart.
	exec(t, c, ctx, "BEGIN")
	entries, err := s.Consume(ctx, "audit", 2)
	check(t, err)
	same(t, []any{entries[0]["n"], entries[1]["n"]}, []any{int32(0), int32(1)})
	exec(t, c, ctx, "ROLLBACK")
	same(t, position("audit"), int64(0))
	_, err = c.StreamOf("go_nosuch").Wait(ctx, 0, 0)
	fails(t, err, "42P01")
	// A wait woken by another session's entry; one its context ends.
	other, _ := open(t)
	time.AfterFunc(50*time.Millisecond, func() { other.StreamOf(n).Append(ctx, Entry{"name": "wake"}) })
	began := time.Now()
	at, err = s.Wait(ctx, 6, 20*time.Second)
	check(t, err)
	if at != 7 || time.Since(began) > 10*time.Second {
		t.Error(at, time.Since(began))
	}
	canCancel(t)
	short, stop := context.WithTimeout(ctx, 50*time.Millisecond)
	defer stop()
	_, err = s.Wait(short, 7, 20*time.Second)
	if !errors.Is(err, context.DeadlineExceeded) || c.Broken() {
		t.Error(err)
	}
}

func TestQueues(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE QUEUE "+n+" (kind TEXT NOT NULL) WITH (max_attempts = 2, backoff = '1 millisecond')")
	exec(t, c, ctx, "CREATE TABLE "+n+"_worked (id BIGINT PRIMARY KEY, kind TEXT)")
	q := c.QueueOf(n)
	add := func(values Entry) int64 {
		t.Helper()
		id, err := q.Add(ctx, values)
		check(t, err)
		return id
	}
	take := func(limit int, lease time.Duration) Entry {
		t.Helper()
		tasks, err := q.Take(ctx, limit, lease)
		check(t, err)
		same(t, len(tasks), 1)
		return tasks[0]
	}
	first := add(Entry{"kind": "one"})
	urgent := add(Entry{"kind": "urgent", "priority": -1})
	task := take(1, time.Minute)
	same(t, []any{task["id"], fmt.Sprint(task["attempt"]), task["kind"]}, []any{urgent, "1", "urgent"})
	check(t, q.Finish(ctx, task))
	task = take(5, 0)
	same(t, task["id"], first)
	what, err := q.FailFor(ctx, task, errors.New("try later"), 0)
	check(t, err)
	same(t, what, "retry")
	again := take(1, 0)
	same(t, fmt.Sprint(again["attempt"]), "2")
	fails(t, q.Finish(ctx, task), "55000")
	what, err = q.Fail(ctx, again, nil)
	check(t, err)
	same(t, what, "dead")
	for i := range 6 {
		kind := fmt.Sprintf("t%d", i)
		if i == 2 {
			kind = "bad"
		}
		add(Entry{"kind": kind})
	}
	finished := 0
	for range 200 {
		if one(t, c, ctx, "SELECT count(*) FROM "+n) == "0" {
			break
		}
		k, err := q.Process(ctx, 4, 0, func(task Entry) error {
			exec(t, c, ctx, "INSERT INTO "+n+"_worked VALUES ($1, $2)", task["id"], task["kind"])
			if task["kind"] == "bad" {
				return errors.New("bad work")
			}
			return nil
		})
		check(t, err)
		finished += k
		time.Sleep(2 * time.Millisecond)
	}
	same(t, finished, 5)
	same(t, one(t, c, ctx, "SELECT count(*) FROM "+n+"_worked"), "5")
	same(t, exec(t, c, ctx, "SELECT kind, attempts::int, error FROM "+n+"_dead ORDER BY seq").Rows,
		rowsOf([]any{"one", int32(2), "failed on attempt 2"}, []any{"bad", int32(2), "bad work"}))
	_, err = c.QueueOf("go_nosuch").Take(ctx, 1, 0)
	fails(t, err, "42P01")
	// A conflict at the commit runs the work again, the first try's writes gone.
	other, _ := open(t)
	exec(t, c, ctx, "CREATE TABLE "+n+"_count (id INT PRIMARY KEY, n INT)")
	exec(t, c, ctx, "INSERT INTO "+n+"_count VALUES (1, 0)")
	add(Entry{"kind": "counted"})
	tries := 0
	k, err := q.Process(ctx, 1, 0, func(Entry) error {
		if tries++; tries == 1 {
			// Read, then changed by another: this one's write conflicts.
			one(t, c, ctx, "SELECT n FROM "+n+"_count")
			exec(t, other, ctx, "UPDATE "+n+"_count SET n = n + 100 WHERE id = 1")
		}
		_, err := c.Exec(ctx, "UPDATE "+n+"_count SET n = n + 1 WHERE id = 1")
		return err
	})
	check(t, err)
	same(t, []any{k, tries, one(t, c, ctx, "SELECT n FROM "+n+"_count")}, []any{1, 2, "101"})
}

func TestLiveQueries(t *testing.T) {
	c, ctx := open(t)
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY, title TEXT, done BOOLEAN)")
	exec(t, c, ctx, "INSERT INTO "+n+" VALUES (1, 'a', false), (2, 'b', true)")
	s, err := c.Subscribe(ctx, "SELECT id, title FROM "+n+" WHERE done = $1 ORDER BY id", false)
	check(t, err)
	same(t, s.Records(), []map[string]any{{"id": int32(1), "title": "a"}})
	first := s.At()
	got, err := s.Changes(ctx, 0)
	check(t, err)
	same(t, len(got), 0)
	exec(t, c, ctx, "INSERT INTO "+n+" VALUES (3, 'c', false)")
	exec(t, c, ctx, "UPDATE "+n+" SET title = 'A' WHERE id = 1")
	got, err = s.Changes(ctx, time.Second)
	check(t, err)
	seen := map[string]bool{}
	for _, ch := range got {
		seen[fmt.Sprint(ch.Diff, ch.Row)] = true
	}
	if !seen["-1 [1 a]"] || !seen["1 [1 A]"] || !seen["1 [3 c]"] || len(s.Rows()) != 2 || s.At() <= first {
		t.Error(got, s.Rows(), s.At())
	}
	// Woken by another session's commit.
	other, _ := open(t)
	time.AfterFunc(50*time.Millisecond, func() { other.Exec(ctx, "INSERT INTO "+n+" VALUES (4, 'd', false)") })
	began := time.Now()
	got, err = s.Changes(ctx, 10*time.Second)
	check(t, err)
	same(t, got, []Change{{1, []any{int32(4), "d"}}})
	if time.Since(began) > 9*time.Second {
		t.Error(time.Since(began))
	}
	check(t, s.Close(ctx))
	_, err = c.Exec(ctx, "CHANGES "+s.Name())
	fails(t, err, "42704")
	_, err = c.Subscribe(ctx, "SELECT * FROM go_nosuch")
	fails(t, err, "42P01")
}

func TestEncryptedColumns(t *testing.T) {
	c, ctx := open(t)
	n := table()
	master := bytes.Repeat([]byte{0x5a}, 32)
	email, err := NewColumnKey(master, "users.email")
	check(t, err)
	balance, err := NewColumnKey(master, "users.balance")
	check(t, err)
	seal := func(k *ColumnKey, v any) []byte {
		b, err := k.Encrypt(v)
		check(t, err)
		return b
	}
	index := func(v any) []byte {
		b, err := email.BlindIndex(v)
		check(t, err)
		return b
	}
	if _, err := balance.Decrypt(seal(email, "x")); err == nil {
		t.Error("another column's key opened it")
	}
	exec(t, c, ctx, "CREATE TABLE "+n+" (id BIGINT PRIMARY KEY, email BYTEA, email_index BYTEA, balance BYTEA)")
	for i, who := range []string{"ann@example.com", "bob@example.com", "ann@example.com"} {
		exec(t, c, ctx, "INSERT INTO "+n+" VALUES ($1, $2, $3, $4)", i, seal(email, who), index(who), seal(balance, 100-i))
	}
	r := exec(t, c, ctx, "SELECT id, email, balance FROM "+n+" WHERE email_index = $1 ORDER BY id", index("ann@example.com"))
	same(t, len(r.Rows), 2)
	who, err := email.Decrypt(r.Rows[1][1].([]byte))
	check(t, err)
	money, err := balance.Decrypt(r.Rows[1][2].([]byte))
	check(t, err)
	same(t, []any{who, money}, []any{"ann@example.com", int64(98)})
}

func TestSubjectKey(t *testing.T) {
	admin, ctx := open(t)
	other, _ := open(t)
	n := table()
	secret := make([]byte, 32)
	rand.Read(secret)
	exec(t, admin, ctx, "CREATE TABLE "+n+" (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)")
	exec(t, admin, ctx, "ALTER TABLE "+n+" SET SUBJECT (owner)")
	exec(t, admin, ctx, "INSERT INTO "+n+" VALUES (1, $1, 'held')", n)
	err := admin.HoldSubjectKey(ctx, n, secret)
	if ErrorCode(err) == "55000" {
		t.Skip("no store of subject keys here")
	}
	check(t, err)
	_, err = other.Exec(ctx, "SELECT body FROM "+n)
	fails(t, err, "28000")
	fails(t, other.PresentSubjectKey(ctx, n, make([]byte, 32)), "28000")
	fails(t, other.PresentSubjectKey(ctx, n, nil), "22023")
	check(t, other.PresentSubjectKey(ctx, n, secret))
	same(t, one(t, other, ctx, "SELECT body FROM "+n), "held")
}
