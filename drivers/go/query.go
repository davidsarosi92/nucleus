// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"errors"
	"io"
	"math"
	"time"
)

// The result formats of a Q.
const (
	formatTyped    = 0
	formatText     = 1
	formatColumnar = 2
)

// queryMessage appends a Q to b.
func queryMessage(b []byte, sql string, params []any, format byte, fetch int) ([]byte, error) {
	if len(params) > math.MaxUint16 {
		return nil, failure("54023", "%d parameters: a statement takes at most 65535", len(params))
	}
	start := len(b)
	b = append(putStr(frame(b, 'Q'), sql), format)
	b = le.AppendUint32(b, uint32(fetch))
	b = le.AppendUint16(b, uint16(len(params)))
	var err error
	for i, p := range params {
		if b, err = appendValue(b, p); err != nil {
			var e *Error
			if errors.As(err, &e) {
				e = &Error{Code: e.Code, Message: failure("", "parameter $%d: %s", i+1, e.Message).Message, Hint: e.Hint, cause: err}
				return nil, e
			}
			return nil, err
		}
	}
	return endFrame(b, start)
}

// run sends one Q and has read take its answers.  read says whether an
// error it returns came before any result.  With a cluster, outside a
// transaction block, a statement that was not sent, or that a former
// primary refused (25006), runs again on the server found anew: nothing of
// it had run.
func (c *Conn) run(ctx context.Context, sql string, params []any, format byte, fetch int,
	read func(q *request) (first bool, err error)) error {
	if err := c.enter(ctx, sql); err != nil {
		return err
	}
	msg, err := queryMessage(nil, sql, params, format, fetch)
	if err != nil {
		return err
	}
	for again := false; ; again = true {
		idle := c.status == StatusIdle
		retry := idle && !again && c.cfg.clustered()
		q, err := c.send(ctx, msg, 1)
		if err != nil {
			if retry && ctx.Err() == nil && c.Reconnect(ctx) == nil {
				continue
			}
			return err
		}
		first, err := read(q)
		if err != nil && first && retry && ErrorCode(err) == "25006" && c.cfg.Target == "primary" && !c.broken {
			if err := c.Reconnect(ctx); err != nil {
				return err
			}
			continue
		}
		return err
	}
}

// Result is a statement's whole result.
type Result struct {
	Columns []Column
	Rows    [][]any
	Command string // "SELECT", "INSERT", "CREATE TABLE", …
	Count   int64  // rows returned or affected
}

// Records gives the rows as maps by column name.
func (r *Result) Records() []map[string]any {
	out := make([]map[string]any, len(r.Rows))
	for i, row := range r.Rows {
		out[i] = record(r.Columns, row)
	}
	return out
}

func record(columns []Column, row []any) map[string]any {
	m := make(map[string]any, len(row))
	for i, v := range row {
		m[columns[i].Name] = v
	}
	return m
}

// replies reads one request's answers up to its Ready: the statements'
// results, and the error that ended them.  discard leaves the rows unread.
func (q *request) replies(discard bool) (results []*Result, err error) {
	return q.repliesTo(func(r *Result, body []byte) error {
		if discard {
			return nil
		}
		row, err := decodeRow(r.Columns, body)
		if err == nil {
			r.Rows = append(r.Rows, row)
		}
		return err
	})
}

func (q *request) repliesTo(row func(r *Result, body []byte) error) (results []*Result, err error) {
	cur := &Result{}
	for {
		kind, body, fatal := q.read()
		if fatal != nil {
			return results, fatal
		}
		r := reader{b: body}
		switch kind {
		case 'C':
			cur.Columns = r.columns()
		case 'D':
			if e := row(cur, body); e != nil {
				return results, q.broke(e)
			}
		case 'K':
			cur.Command, cur.Count = r.str(), int64(r.u64())
			results = append(results, cur)
			cur = &Result{}
		case 'E':
			if err == nil {
				err = q.serverError(body)
			}
		case 'I':
			if e := q.refuseCopy(); e != nil {
				return results, e
			}
		case 'R':
			if e := q.ready(body); e != nil {
				return results, e
			}
			return results, err
		default:
			return results, q.broke(unexpected(kind))
		}
		if r.err != nil {
			return results, q.broke(r.err)
		}
	}
}

func decodeRow(columns []Column, body []byte) ([]any, error) {
	r := reader{b: body}
	row := make([]any, len(columns))
	for i := range row {
		row[i] = r.value()
	}
	return row, r.err
}

// Exec runs sql — one statement, its parameters $1, $2, … given by params,
// or several without any — and returns the last one's whole result, its
// rows too.
func (c *Conn) Exec(ctx context.Context, sql string, params ...any) (*Result, error) {
	rs, err := c.queryAll(ctx, sql, params, formatTyped, false)
	return last(rs, err)
}

func last(rs []*Result, err error) (*Result, error) {
	if err != nil {
		return nil, err
	}
	if len(rs) == 0 {
		return &Result{}, nil
	}
	return rs[len(rs)-1], nil
}

// QueryAll runs sql's statements and returns each one's result; with an
// error, those before it.
func (c *Conn) QueryAll(ctx context.Context, sql string, params ...any) ([]*Result, error) {
	return c.queryAll(ctx, sql, params, formatTyped, false)
}

// QueryText is QueryAll with every value as the text the server prints it
// as (a string, or nil).
func (c *Conn) QueryText(ctx context.Context, sql string, params ...any) ([]*Result, error) {
	return c.queryAll(ctx, sql, params, formatText, false)
}

func (c *Conn) queryAll(ctx context.Context, sql string, params []any, format byte, discard bool) (rs []*Result, err error) {
	err = c.run(ctx, sql, params, format, 0, func(q *request) (bool, error) {
		defer q.end()
		var err error
		rs, err = q.replies(discard)
		return len(rs) == 0, err
	})
	return rs, err
}

// Ping makes a round trip to the server.
func (c *Conn) Ping(ctx context.Context) error {
	_, err := c.Exec(ctx, "")
	return err
}

// Query runs one statement and returns its rows as they arrive: the server
// sends Config.FetchSize of them, then waits until they are read, so a
// result of any size takes a batch of memory.  ctx holds until the rows are
// closed or read to their end.
//
// Another statement on the connection stops the rows: reading them after
// that is ErrStopped, never an end that looks like the last row.
func (c *Conn) Query(ctx context.Context, sql string, params ...any) (*Rows, error) {
	return c.open(ctx, sql, params, formatTyped, c.cfg.FetchSize, false)
}

// QueryFetch is Query asking for fetch rows at a time.
func (c *Conn) QueryFetch(ctx context.Context, fetch int, sql string, params ...any) (*Rows, error) {
	if fetch <= 0 {
		fetch = c.cfg.FetchSize
	}
	return c.open(ctx, sql, params, formatTyped, fetch, false)
}

// Rows is a result read as it arrives: Next, then Scan or Values; after the
// loop Err says whether every row came.
type Rows struct {
	c       *Conn
	q       *request
	columns []Column
	fetch   int
	data    byte // 'D' rows, 'B' batches

	body    []byte   // the current row
	held    [][]byte // rows read in for another statement
	late    error    // and what ended them
	keep    bool     // read in, not stopped, when another statement runs
	ended   bool     // the statement's Ready is read (or the connection gone)
	stopped bool
	closed  bool
	err     error
	command string
	count   int64
}

func (c *Conn) open(ctx context.Context, sql string, params []any, format byte, fetch int, keep bool) (*Rows, error) {
	var out *Rows
	err := c.run(ctx, sql, params, format, fetch, func(q *request) (bool, error) {
		rows := &Rows{c: c, q: q, fetch: fetch, data: 'D', keep: keep}
		if format == formatColumnar {
			rows.data = 'B'
		}
		out = rows
		return true, rows.begin()
	})
	if err != nil {
		return nil, err
	}
	return out, nil
}

// begin reads up to the first row, or the end of a statement without any.
func (r *Rows) begin() error {
	var failed error
	for {
		kind, body, err := r.q.read()
		if err != nil {
			r.end()
			return err
		}
		m := reader{b: body}
		switch kind {
		case 'C':
			if r.columns = m.columns(); m.err == nil {
				r.c.active = r
				return nil
			}
		case 'K':
			r.command, r.count = m.str(), int64(m.u64())
		case 'E':
			failed = r.q.serverError(body)
		case 'I':
			m.err = r.q.refuseCopy()
		case 'R':
			err := r.q.ready(body)
			r.end()
			if err != nil {
				return err
			}
			return failed
		default:
			m.err = unexpected(kind)
		}
		if m.err != nil {
			r.end()
			return r.q.broke(m.err)
		}
	}
}

// end is the statement's: nothing more of it comes.
func (r *Rows) end() {
	r.ended = true
	r.q.end()
	if r.c.active == r {
		r.c.active = nil
	}
}

// next is the next row's or batch's body; io.EOF after the last.
func (r *Rows) next() ([]byte, error) {
	if len(r.held) > 0 {
		body := r.held[0]
		r.held = r.held[1:]
		return body, nil
	}
	if r.late != nil {
		return nil, r.late
	}
	if r.stopped {
		return nil, ErrStopped
	}
	return r.receive()
}

func (r *Rows) receive() ([]byte, error) {
	var failed error
	for !r.ended {
		kind, body, err := r.q.read()
		if err != nil {
			r.end()
			return nil, err
		}
		m := reader{b: body}
		switch kind {
		case r.data:
			return body, nil
		case 'S':
			// The batch is read: the next.
			m.err = r.q.write(message('F', le.AppendUint32(nil, uint32(r.fetch))))
		case 'K':
			r.command, r.count = m.str(), int64(m.u64())
		case 'E':
			failed = r.q.serverError(body)
		case 'R':
			err := r.q.ready(body)
			r.end()
			if err != nil {
				return nil, err
			}
			if failed != nil {
				return nil, failed
			}
		default:
			m.err = unexpected(kind)
		}
		if m.err != nil {
			r.end()
			return nil, r.q.broke(m.err)
		}
	}
	return nil, io.EOF
}

// yield makes way for another statement: rows that are kept are read in,
// others are stopped.
func (r *Rows) yield() {
	if r.ended {
		return
	}
	if !r.keep {
		r.stopped = true
		r.stop()
		return
	}
	for {
		body, err := r.receive()
		if err != nil {
			r.late = err
			return
		}
		r.held = append(r.held, body)
	}
}

// stop has the server send no more, and skips what it had sent.
func (r *Rows) stop() error {
	for !r.ended {
		kind, body, err := r.q.read()
		if err == nil {
			switch kind {
			case 'S':
				err = r.q.write(message('c', nil))
			case 'K':
				m := reader{b: body}
				r.command, r.count = m.str(), int64(m.u64())
			case 'R':
				err = r.q.ready(body)
				r.end()
			}
		}
		if err != nil {
			r.end()
			return err
		}
	}
	return nil
}

// Next goes on to the next row; false at the end, or at an error (Err).
func (r *Rows) Next() bool {
	r.body = nil
	if r.closed || r.err != nil {
		return false
	}
	body, err := r.next()
	if err != nil {
		if err != io.EOF {
			r.err = err
		}
		r.closed = true
		return false
	}
	r.body = body
	return true
}

// Err is what ended the rows before their end, nil when all were read.
func (r *Rows) Err() error { return r.err }

// Columns are the result's; none for a statement that returns no rows.
func (r *Rows) Columns() []Column { return r.columns }

// Command and Count are the statement's, once every row is read (or the
// rows are closed: then Count is how many the server had sent).
func (r *Rows) Command() string { return r.command }
func (r *Rows) Count() int64    { return r.count }

// Values is the current row, each value as its Go type.
func (r *Rows) Values() ([]any, error) {
	if r.body == nil {
		return nil, failure("24000", "no row is current: call Next first")
	}
	return decodeRow(r.columns, r.body)
}

// Scan puts the current row's values where dest points, a pointer for each
// column (nil: not wanted), converted where nothing is lost: any integer
// into any it fits, a numeric into a float64 or a string, a date or a
// timestamp into a time.Time, an array into a slice, json into a struct, a
// NULL into a pointer, a slice or an sql.Null…
func (r *Rows) Scan(dest ...any) error {
	if len(dest) != len(r.columns) {
		return failure("42601", "Scan of %d values from a row of %d", len(dest), len(r.columns))
	}
	row, err := r.Values()
	if err != nil {
		return err
	}
	for i, v := range row {
		if err := assign(dest[i], v); err != nil {
			var e *Error
			if errors.As(err, &e) {
				return &Error{Code: e.Code, Message: failure("", "column %q: %s", r.columns[i].Name, e.Message).Message,
					Hint: e.Hint, cause: err}
			}
			return err
		}
	}
	return nil
}

// Close ends the rows; the server is told to send no more.  Closing them
// again does nothing.
func (r *Rows) Close() error {
	r.closed, r.body, r.held = true, nil, nil
	return r.stop()
}

// Row is QueryRow's: Scan gives its error.
type Row struct {
	rows *Rows
	err  error
}

// QueryRow runs a statement for its first row.
func (c *Conn) QueryRow(ctx context.Context, sql string, params ...any) *Row {
	rows, err := c.QueryFetch(ctx, 2, sql, params...)
	return &Row{rows, err}
}

// Scan is Rows.Scan on the row; ErrNoRows when there was none.
func (r *Row) Scan(dest ...any) error {
	if r.err != nil {
		return r.err
	}
	defer r.rows.Close()
	if !r.rows.Next() {
		if err := r.rows.Err(); err != nil {
			return err
		}
		return ErrNoRows
	}
	if err := r.rows.Scan(dest...); err != nil {
		return err
	}
	return r.rows.Close()
}

// Statement is one of a pipeline's.
type Statement struct {
	SQL    string
	Params []any
}

// Reply is a pipelined statement's result, or its error.
type Reply struct {
	Result *Result
	Err    error
}

// Pipeline runs statements sent without waiting for the answers of those
// before: a round trip for many.  Each has its result (a text of several
// statements: its last one's) or its error in its place, and runs as if
// sent alone: one that fails does not stop the rest (inside a transaction
// block the rest fail as the block has).  No COPY FROM STDIN.
//
// The error returned is one of the pipeline itself: a parameter that cannot
// be sent, before anything was; the connection lost or the context ended on
// the way, the statements not reached having it as theirs.
func (c *Conn) Pipeline(ctx context.Context, statements []Statement) ([]Reply, error) {
	var p pipe
	for _, s := range statements {
		if err := p.add(s.SQL, s.Params); err != nil {
			return nil, err
		}
	}
	out := make([]Reply, 0, len(statements))
	err := c.pipeline(ctx, &p, func(rs []*Result, err error) {
		res, err := last(rs, err)
		out = append(out, Reply{res, err})
	})
	for err != nil && len(out) < len(statements) {
		out = append(out, Reply{Err: err})
	}
	return out, err
}

// pipe is statements encoded, in windows of PipelineWindow bytes.
type pipe struct{ windows []window }

type window struct {
	bytes []byte
	count int
}

func (p *pipe) add(sql string, params []any) error {
	if len(p.windows) == 0 {
		p.windows = append(p.windows, window{})
	}
	w := &p.windows[len(p.windows)-1]
	was := len(w.bytes)
	b, err := queryMessage(w.bytes, sql, params, formatTyped, 0)
	if err != nil {
		return err
	}
	if w.count > 0 && len(b) > PipelineWindow {
		w.bytes = b[:was:was]
		p.windows = append(p.windows, window{append([]byte(nil), b[was:]...), 1})
		return nil
	}
	w.bytes, w.count = b, w.count+1
	return nil
}

// pipeline sends p a window at a time, the replies read before more is
// sent, so neither side waits on the other's writes.
func (c *Conn) pipeline(ctx context.Context, p *pipe, each func([]*Result, error)) error {
	if err := c.enter(ctx, ""); err != nil {
		return err
	}
	for _, w := range p.windows {
		if err := ctx.Err(); err != nil {
			return err
		}
		first := c.requests + 1
		q, err := c.send(ctx, w.bytes, w.count)
		if err != nil {
			return err
		}
		for i := range w.count {
			if i > 0 {
				q.watch.next(first + uint64(i))
			}
			rs, err := q.replies(false)
			if c.broken {
				q.end()
				return err
			}
			each(rs, err)
		}
		q.end()
	}
	return nil
}

// ExecMany runs sql once for each of rows (its parameters), pipelined, all
// or none: outside a transaction block in one of their own, so one commit
// for all; inside one in it.  It returns how many rows were affected or
// returned, all told.  The first failure is returned — nothing it ran
// outside a block stays, and a block it ran in has failed.
func (c *Conn) ExecMany(ctx context.Context, sql string, rows [][]any) (int64, error) {
	if len(rows) == 0 {
		return 0, nil
	}
	// (A result still open is stopped first: the status is then the
	// session's.)
	if err := c.enter(ctx, sql); err != nil {
		return 0, err
	}
	own := c.status == StatusIdle
	var p pipe
	if own {
		p.add("BEGIN", nil)
	}
	// Encoded before anything is sent: a value that cannot be leaves nothing
	// half done.
	for i, row := range rows {
		if err := p.add(sql, row); err != nil {
			var e *Error
			if errors.As(err, &e) {
				return 0, &Error{Code: e.Code, Message: failure("", "row %d: %s", i, e.Message).Message, Hint: e.Hint, cause: err}
			}
			return 0, err
		}
	}
	if own {
		p.add("COMMIT", nil)
	}
	var count int64
	var failed error
	err := c.pipeline(ctx, &p, func(rs []*Result, err error) {
		if err != nil && failed == nil {
			failed = err
		}
		for _, r := range rs {
			count += r.Count
		}
	})
	if failed == nil {
		failed = err
	}
	if failed != nil {
		if own && c.status != StatusIdle {
			c.undo(ctx)
		}
		return 0, failed
	}
	return count, nil
}

// undo rolls the block back, whatever became of ctx.
func (c *Conn) undo(ctx context.Context) error {
	if c.broken {
		// The server did, and the caller is told: the next statement is not
		// one of the block's.
		c.lost = false
		return nil
	}
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 10*time.Second)
	defer cancel()
	_, err := c.Exec(ctx, "ROLLBACK")
	return err
}

// TxOptions are a transaction's: its isolation level as SQL names it
// ("SERIALIZABLE", …; "" the session's default), and whether it only reads.
type TxOptions struct {
	Isolation string
	ReadOnly  bool
}

func (o TxOptions) begin() (string, error) {
	sql := "BEGIN"
	switch o.Isolation {
	case "":
	case "READ UNCOMMITTED", "READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE":
		sql += " ISOLATION LEVEL " + o.Isolation
	default:
		return "", failure("22023", "isolation level %q", o.Isolation)
	}
	if o.ReadOnly {
		if o.Isolation != "" {
			sql += ","
		}
		sql += " READ ONLY"
	}
	return sql, nil
}

// Transaction runs work in a transaction: committed when it returns nil,
// rolled back when it returns an error (which is returned) or panics.  A
// conflict (40001) is an error like any other: run it again.
func (c *Conn) Transaction(ctx context.Context, work func() error) error {
	return c.TransactionWith(ctx, TxOptions{}, work)
}

// TransactionWith is Transaction with options.
func (c *Conn) TransactionWith(ctx context.Context, options TxOptions, work func() error) error {
	begin, err := options.begin()
	if err != nil {
		return err
	}
	if err := c.enter(ctx, begin); err != nil {
		return err
	}
	if c.status != StatusIdle {
		return failure("25001", "there is already a transaction in progress")
	}
	if _, err := c.Exec(ctx, begin); err != nil {
		return err
	}
	done := false
	defer func() {
		if !done && c.status != StatusIdle {
			c.undo(ctx)
		}
	}()
	if err := work(); err != nil {
		return err
	}
	err = c.commit(ctx)
	done = err == nil
	return err
}

// commit commits the block; one an error had ended is rolled back, which is
// an error here: what the caller takes for stored is not.
func (c *Conn) commit(ctx context.Context) error {
	if !c.broken && c.status == StatusFailed {
		if err := c.undo(ctx); err != nil {
			return err
		}
		return failure("25P02", "the transaction had failed: it was rolled back, not committed")
	}
	if !c.broken && c.status == StatusIdle {
		// Lost with its connection, or ended by a statement of the work's.
		return failure("25P01", "there is no transaction in progress: it ended before its commit")
	}
	_, err := c.Exec(ctx, "COMMIT")
	return err
}

// WaitCommit waits until the server's snapshot has commit token (another
// connection's LastCommit), at most timeout; whether it does.
func (c *Conn) WaitCommit(ctx context.Context, token uint64, timeout time.Duration) (bool, error) {
	var has bool
	err := c.QueryRow(ctx, "SELECT nc_wait_commit($1, $2)", token, timeout.Milliseconds()).Scan(&has)
	return has, err
}

// PresentSubjectKey presents secret — 32 bytes only the user has (a
// passkey's PRF output, a device's key) — for subject: the session then
// reads and writes the subject's sealed rows whose key its user holds
// (nucleus DOCS.md section 8.40).  It goes as a message of its own, never
// in a statement; the server keeps it in the session's memory only.
func (c *Conn) PresentSubjectKey(ctx context.Context, subject string, secret []byte) error {
	return c.subjectKey(ctx, 0, subject, secret)
}

// HoldSubjectKey gives subject's key into its user's keeping, wrapped under
// secret (32 bytes; an administrator's call): from then on only a session
// that presents it opens the subject's sealed rows.
func (c *Conn) HoldSubjectKey(ctx context.Context, subject string, secret []byte) error {
	return c.subjectKey(ctx, 1, subject, secret)
}

func (c *Conn) subjectKey(ctx context.Context, action byte, subject string, secret []byte) error {
	if len(secret) != 32 {
		return failure("22023", "a subject's secret is 32 bytes")
	}
	_, err := c.ask(ctx, 'k', 8, putBytes(putStr([]byte{action}, subject), secret))
	return err
}

// ask sends a message that is no Q and reads its answer, as a Q's.
func (c *Conn) ask(ctx context.Context, kind byte, needs uint16, body []byte) (*Result, error) {
	if err := c.enter(ctx, ""); err != nil {
		return nil, err
	}
	if c.version < needs {
		return nil, failure("0A000", "the server speaks version %d of the protocol; this needs %d", c.version, needs)
	}
	msg, err := endFrame(append(frame(nil, kind), body...), 0)
	if err != nil {
		return nil, err
	}
	q, err := c.send(ctx, msg, 1)
	if err != nil {
		return nil, err
	}
	defer q.end()
	return last(q.replies(false))
}
