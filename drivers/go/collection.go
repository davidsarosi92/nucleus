// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"encoding/json"
	"errors"
)

// Collection is a collection's documents (CREATE COLLECTION; nucleus
// DOCS.md section 10, Documents): MongoDB's requests, each one message the
// server runs as one statement, in the connection's transaction beside its
// SQL.
//
// A filter, a document, an update, a projection or a sort is a JSON text
// (a string, a []byte or a json.RawMessage) or anything json.Marshal takes;
// nil is none.  A map has no order of keys: a sort of several fields is a D.
type Collection struct {
	c    *Conn
	name string
}

// Collection names one; no message is sent.
func (c *Conn) Collection(name string) *Collection { return &Collection{c, name} }

// FindOptions are Find's: which fields, in what order, how many.
type FindOptions struct {
	Projection any
	Sort       any
	Skip       uint64
	Limit      uint64 // 0: all
}

// UpdateResult is what an update or a replacement did: the documents it
// matched and those it changed, and the _id of the one an upsert inserted
// (nil: none).
type UpdateResult struct {
	Matched, Modified int64
	UpsertedID        any
}

const (
	docFind    = 1
	docCount   = 2
	docInsert  = 3
	docUpdate  = 4
	docReplace = 5
	docDelete  = 6

	docMany   = 1
	docUpsert = 2
)

func jsonText(v any) (string, error) {
	switch v := v.(type) {
	case nil:
		return "", nil
	case string:
		return v, nil
	case []byte:
		return string(v), nil
	}
	b, err := json.Marshal(v)
	if err != nil {
		return "", &Error{Code: "22P02", Message: "a document json cannot hold: " + err.Error(), cause: err}
	}
	return string(b), nil
}

func (k *Collection) request(ctx context.Context, op, flags byte, filter, body, sort any, skip, limit uint64) (*Result, error) {
	m := putStr([]byte{op, flags}, k.name)
	for _, part := range []any{filter, body, sort} {
		text, err := jsonText(part)
		if err != nil {
			return nil, err
		}
		m = putStr(m, text)
	}
	return k.c.ask(ctx, 'O', 9, le.AppendUint64(le.AppendUint64(m, skip), limit))
}

// Find is the documents filter matches (nil: all).
func (k *Collection) Find(ctx context.Context, filter any, options FindOptions) ([]json.RawMessage, error) {
	r, err := k.request(ctx, docFind, 0, filter, options.Projection, options.Sort, options.Skip, options.Limit)
	if err != nil {
		return nil, err
	}
	out := make([]json.RawMessage, 0, len(r.Rows))
	for _, row := range r.Rows {
		var doc json.RawMessage
		if len(row) > 0 {
			doc, _ = row[0].(json.RawMessage)
		}
		out = append(out, doc)
	}
	return out, nil
}

// FindOne decodes the first document filter matches into dst (a pointer, as
// json.Unmarshal takes); ErrNoRows when there is none.
func (k *Collection) FindOne(ctx context.Context, filter any, dst any) error {
	docs, err := k.Find(ctx, filter, FindOptions{Limit: 1})
	if err != nil {
		return err
	}
	if len(docs) == 0 {
		return ErrNoRows
	}
	return json.Unmarshal(docs[0], dst)
}

// CountDocuments is how many documents filter matches.
func (k *Collection) CountDocuments(ctx context.Context, filter any) (int64, error) {
	r, err := k.request(ctx, docCount, 0, filter, nil, nil, 0, 0)
	if err != nil {
		return 0, err
	}
	var n int64
	err = r.one(&n)
	return n, err
}

var errAnswer = errors.New("nucleus: the server's answer is not the one expected")

// one puts the columns of the one row an answer has into dst.
func (r *Result) one(dst ...any) error {
	if len(r.Rows) == 0 || len(r.Rows[0]) < len(dst) {
		return errAnswer
	}
	for i, d := range dst {
		if err := assign(d, r.Rows[0][i]); err != nil {
			return err
		}
	}
	return nil
}

// docID is an _id as Go has it: a number, a string, …
func docID(v any) any {
	if text, ok := v.(json.RawMessage); ok {
		var id any
		if n, err := json.Number(text).Int64(); err == nil {
			return n
		}
		if json.Unmarshal(text, &id) == nil {
			return id
		}
	}
	return v
}

// InsertOne inserts a document and returns its _id, made where it has none.
func (k *Collection) InsertOne(ctx context.Context, document any) (any, error) {
	r, err := k.request(ctx, docInsert, 0, nil, document, nil, 0, 0)
	if err != nil {
		return nil, err
	}
	var id any
	err = r.one(&id)
	return docID(id), err
}

// InsertMany inserts documents in their order and returns their _ids.
func (k *Collection) InsertMany(ctx context.Context, documents []any) ([]any, error) {
	list := make([]json.RawMessage, len(documents))
	for i, d := range documents {
		text, err := jsonText(d)
		if err != nil {
			return nil, err
		}
		list[i] = json.RawMessage(text)
	}
	r, err := k.request(ctx, docInsert, 0, nil, list, nil, 0, 0)
	if err != nil {
		return nil, err
	}
	ids := make([]any, 0, len(r.Rows))
	for _, row := range r.Rows {
		if len(row) == 0 {
			return nil, errAnswer
		}
		ids = append(ids, docID(row[0]))
	}
	return ids, nil
}

func (k *Collection) change(ctx context.Context, op, flags byte, filter, body any, upsert bool) (u UpdateResult, err error) {
	if upsert {
		flags |= docUpsert
	}
	r, err := k.request(ctx, op, flags, filter, body, nil, 0, 0)
	if err != nil {
		return u, err
	}
	err = r.one(&u.Matched, &u.Modified, &u.UpsertedID)
	u.UpsertedID = docID(u.UpsertedID)
	return u, err
}

// UpdateOne changes the first document filter matches by update's operators
// ({"$set": …}); with upsert it inserts one where none matches.
func (k *Collection) UpdateOne(ctx context.Context, filter, update any, upsert bool) (UpdateResult, error) {
	return k.change(ctx, docUpdate, 0, filter, update, upsert)
}

// UpdateMany changes every document filter matches.
func (k *Collection) UpdateMany(ctx context.Context, filter, update any, upsert bool) (UpdateResult, error) {
	return k.change(ctx, docUpdate, docMany, filter, update, upsert)
}

// ReplaceOne puts document in the place of the first one filter matches,
// whose _id stays.
func (k *Collection) ReplaceOne(ctx context.Context, filter, document any, upsert bool) (UpdateResult, error) {
	return k.change(ctx, docReplace, 0, filter, document, upsert)
}

// DeleteOne deletes the first document filter matches, and returns how many
// (0 or 1); DeleteMany deletes every one.
func (k *Collection) DeleteOne(ctx context.Context, filter any) (int64, error) {
	return k.remove(ctx, 0, filter)
}

func (k *Collection) DeleteMany(ctx context.Context, filter any) (int64, error) {
	return k.remove(ctx, docMany, filter)
}

func (k *Collection) remove(ctx context.Context, flags byte, filter any) (int64, error) {
	r, err := k.request(ctx, docDelete, flags, filter, nil, nil, 0, 0)
	if err != nil {
		return 0, err
	}
	return r.Count, nil
}
