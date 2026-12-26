// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bufio"
	"context"
	"sync"
	"time"
)

// CancelToken cancels one statement of a connection, from any goroutine.
// A context does so by itself; a token is for stopping a statement without
// ending the context it runs under.
type CancelToken struct {
	cfg  *Config
	at   dialed
	body []byte
}

// CancelToken makes the token of the next statement sent on this
// connection.  It names that one alone: used late it stops nothing, used
// early the statement ends as it starts.
func (c *Conn) CancelToken() (*CancelToken, error) {
	if c.closed {
		return nil, ErrClosed
	}
	if c.secret == nil {
		return nil, failure("0A000", "the server speaks version %d of the protocol; cancelling a statement needs 17", c.version)
	}
	return c.cancelToken(c.requests + 1), nil
}

func (s *session) token(request uint64) []byte {
	b := le.AppendUint16(nil, ProtocolVersion)
	b = append(le.AppendUint32(b, s.id), s.secret...)
	return le.AppendUint64(b, request)
}

func (c *Conn) cancelToken(request uint64) *CancelToken {
	return &CancelToken{c.cfg, c.at, c.token(request)}
}

// Cancel asks the server to stop the statement, over a connection of its
// own.  True: it was still to be answered, and ends with 57014 unless it
// finishes first; false: it had ended, and nothing is stopped — never the
// statement after it.
func (t *CancelToken) Cancel(ctx context.Context) (bool, error) {
	ctx, cancel := context.WithTimeout(ctx, t.cfg.Timeout)
	defer cancel()
	nc, err := dial(ctx, t.cfg, t.at)
	if err != nil {
		return false, &Error{Code: "08001", Message: "cannot connect to cancel the statement: " + err.Error(), cause: err}
	}
	defer nc.Close()
	if d, ok := ctx.Deadline(); ok {
		nc.SetDeadline(d)
	}
	stop := context.AfterFunc(ctx, func() { nc.SetDeadline(time.Unix(1, 0)) })
	defer stop()
	unanswered := func(err error) (bool, error) {
		return false, &Error{Code: "08006", Message: "the cancellation was not answered: " + err.Error(), cause: err}
	}
	if _, err := nc.Write(message('q', t.body)); err != nil {
		return unanswered(err)
	}
	kind, body, err := readMessage(bufio.NewReader(nc))
	if err != nil {
		return unanswered(err)
	}
	switch kind {
	case 'K':
		r := reader{b: body}
		r.str()
		n := r.u64()
		return n != 0, r.err
	case 'E':
		return false, serverError(body)
	}
	return false, unexpected(kind)
}

// watch follows a request's context.  When it ends, the server is asked to
// stop the statement being answered, by its number; the call goes on
// reading until the server says how the statement ended, so the connection
// stays in step.  Only when that does not come within CancelTimeout is the
// connection given up.  A nil watch — a context that cannot end — costs and
// does nothing.
type watch struct {
	ctx     context.Context
	session session // as the request found it
	cfg     *Config
	stop    func() bool
	last    uint64 // the last request it sent

	mu        sync.Mutex
	number    uint64 // the request being answered
	done      bool
	cancelled bool
	blocked   bool // a read or a write waits
	limit     time.Time
}

func newWatch(ctx context.Context, c *Conn, number, last uint64) *watch {
	if ctx.Done() == nil {
		return nil
	}
	w := &watch{ctx: ctx, session: c.session, cfg: c.cfg, number: number, last: last}
	w.stop = context.AfterFunc(ctx, w.cancel)
	return w
}

// earlyCancels is how many requests past the one it runs a server keeps
// cancellations for.
const earlyCancels = 64

// cancel runs when the context ends, on a goroutine of its own.  It cancels
// every request the call has sent, not only the one whose answer is awaited:
// a server holds a pipeline's answers back while it has more to run, so this
// side cannot see which one it is at.
func (w *watch) cancel() {
	w.mu.Lock()
	if w.done {
		w.mu.Unlock()
		return
	}
	w.cancelled = true
	if w.blocked {
		w.bound()
	}
	low, last := w.number, w.last
	w.mu.Unlock()
	// Requests before low are answered; low to high-1 are cancelled.  Kept
	// less than earlyCancels apart, so "nothing to stop" always means
	// answered, never that the server has no room.
	for high := low; high <= last; {
		n := high
		if high-low >= earlyCancels-1 {
			n = low // how far has it come?
		}
		stopped, err := false, error(errAnswer)
		if w.session.secret != nil {
			ctx, cancel := context.WithTimeout(context.Background(), w.cfg.CancelTimeout)
			t := CancelToken{w.cfg, w.session.at, w.session.token(n)}
			stopped, err = t.Cancel(ctx)
			cancel()
		}
		w.mu.Lock()
		if w.done {
			w.mu.Unlock()
			return
		}
		if err != nil {
			// Nothing will stop it: the connection goes instead.
			w.limit = time.Now()
			if w.blocked {
				w.bound()
			}
			w.mu.Unlock()
			return
		}
		answered := w.number
		w.mu.Unlock()
		switch {
		case n == high:
			high++
		case !stopped:
			low++
		default:
			time.Sleep(time.Millisecond)
		}
		low = max(low, answered)
		high = max(high, low)
	}
}

// bound sets how long the wait under way may still last (w.mu held).
func (w *watch) bound() {
	if w.limit.IsZero() {
		w.limit = time.Now().Add(w.cfg.CancelTimeout)
	}
	w.session.nc.SetDeadline(w.limit)
}

func (w *watch) block() {
	if w == nil {
		return
	}
	w.mu.Lock()
	w.blocked = true
	if w.cancelled {
		w.bound()
	}
	w.mu.Unlock()
}

func (w *watch) unblock() {
	if w == nil {
		return
	}
	w.mu.Lock()
	w.blocked = false
	w.mu.Unlock()
}

// next moves on to a pipeline's next request.
func (w *watch) next(number uint64) {
	if w == nil {
		return
	}
	w.mu.Lock()
	w.number = number
	if w.limit.After(time.Now()) {
		w.limit = time.Time{} // it moves: a fresh wait
	}
	w.mu.Unlock()
}

func (w *watch) gaveUp() bool { return w != nil && w.ctx.Err() != nil }

// end stops watching; after it nothing of this request's context touches
// the connection.
func (w *watch) end() {
	if w == nil {
		return
	}
	w.stop()
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.done {
		return
	}
	w.done = true
	if w.cancelled {
		w.session.nc.SetDeadline(time.Time{})
	}
}
