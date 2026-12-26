// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bufio"
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"math/rand/v2"
	"net"
	"os"
	"regexp"
	"slices"
	"strings"
	"time"
)

// Conn is a connection: one session, used by one goroutine at a time (only
// a CancelToken may be used from another).  With a cluster's servers it
// finds a server anew when its own is lost.
type Conn struct {
	session
	cfg    *Config
	active *Rows // a result the server is still sending
	closed bool
	// broken: the connection failed; the next statement connects anew, with
	// a cluster, and is refused without one.  lost: it failed inside a
	// transaction block, so that statement must not run alone.
	broken, lost bool
	cause        error // what broke it
	lastCommit   uint64
}

// session is a connection to one server.
type session struct {
	nc            net.Conn
	br            *bufio.Reader
	at            dialed
	version       uint16
	serverVersion string
	id            uint32
	role          uint8
	secret        []byte // for a cancellation (protocol version 17)
	requests      uint64 // Q, O, w and k messages sent, as the server counts them
	status        Status
}

// dialed is a server's address: as given, and as reached.
type dialed struct {
	server
	network, addr string
}

// dial opens a connection to at, over TLS when cfg says so.
func dial(ctx context.Context, cfg *Config, at dialed) (net.Conn, error) {
	d := net.Dialer{}
	nc, err := d.DialContext(ctx, at.network, at.addr)
	if err != nil {
		return nil, err
	}
	if !cfg.TLS {
		return nc, nil
	}
	tc, err := cfg.tlsConfig(at.host)
	if err != nil {
		nc.Close()
		return nil, err
	}
	// The handshake starts at once: the server sees it by its first byte.
	t := tls.Client(nc, tc)
	if err := t.HandshakeContext(ctx); err != nil {
		nc.Close()
		return nil, err
	}
	return t, nil
}

func (c *Config) tlsConfig(host string) (*tls.Config, error) {
	tc := &tls.Config{}
	if c.TLSConfig != nil {
		tc = c.TLSConfig.Clone()
	}
	if tc.ServerName == "" {
		tc.ServerName = host
	}
	if tc.MinVersion == 0 {
		tc.MinVersion = tls.VersionTLS12
	}
	if c.TLSSkipVerify {
		tc.InsecureSkipVerify = true
	}
	if c.TLSCA != "" {
		pem, err := os.ReadFile(c.TLSCA)
		if err != nil {
			return nil, err
		}
		tc.RootCAs = x509.NewCertPool()
		if !tc.RootCAs.AppendCertsFromPEM(pem) {
			return nil, fmt.Errorf("no certificate in %s", c.TLSCA)
		}
	}
	if c.TLSCert != "" {
		cert, err := tls.LoadX509KeyPair(c.TLSCert, c.TLSKey)
		if err != nil {
			return nil, err
		}
		tc.Certificates = []tls.Certificate{cert}
	}
	return tc, nil
}

// connect settles on the first server that is what the target asks for.
func connect(ctx context.Context, cfg *Config) (*Conn, error) {
	s, err := settle(ctx, cfg)
	if err != nil {
		return nil, err
	}
	c := &Conn{session: s.session, cfg: cfg, lastCommit: s.lastCommit}
	return c, nil
}

type loggedIn struct {
	session
	lastCommit uint64
}

func settle(ctx context.Context, cfg *Config) (*loggedIn, error) {
	servers := []server{{cfg.Host, cfg.Port}}
	for _, h := range cfg.Hosts {
		at, err := parseServer(h)
		if err != nil {
			return nil, err
		}
		servers = append(servers, at)
	}
	if cfg.LoadBalance {
		rand.Shuffle(len(servers), func(i, j int) { servers[i], servers[j] = servers[j], servers[i] })
	}
	var last error
	var fallback *loggedIn
	for _, at := range servers {
		s, err := login(ctx, cfg, at)
		if err != nil {
			last = err
			if ctx.Err() != nil {
				break
			}
			continue
		}
		var fits bool
		switch cfg.Target {
		case "any":
			fits = true
		case "primary":
			// A single server is taken as it is: nothing better to find.
			fits = s.role == RolePrimary || !cfg.clustered()
		default:
			fits = s.role == RoleReplica
		}
		if fits {
			if fallback != nil {
				fallback.bye()
			}
			return s, nil
		}
		if cfg.Target == "prefer-replica" && s.role == RolePrimary && fallback == nil {
			fallback = s
			continue
		}
		what := "a primary taking no writes"
		switch s.role {
		case RolePrimary:
			what = "a primary"
		case RoleReplica:
			what = "a replica"
		}
		last = failure("08006", "%s is %s", at, what)
		s.bye()
	}
	if fallback != nil {
		return fallback, nil
	}
	return nil, last
}

// bye ends a session in good order.
func (s *session) bye() {
	s.nc.SetDeadline(time.Now().Add(time.Second))
	s.nc.Write(message('X', nil))
	s.nc.Close()
}

// login connects to one server and logs in, within cfg.Timeout.
func login(ctx context.Context, cfg *Config, at server) (_ *loggedIn, err error) {
	ctx, cancel := context.WithTimeout(ctx, cfg.Timeout)
	defer cancel()
	to := dialed{at, "tcp", at.String()}
	if at.unix() {
		if cfg.TLS {
			return nil, failure("0A000", "TLS is not offered on a Unix socket")
		}
		to.network = "unix"
	}
	nc, err := dial(ctx, cfg, to)
	if err != nil {
		return nil, &Error{Code: "08001", Message: fmt.Sprintf("cannot connect to %s: %v", at, err), cause: err, unsent: true}
	}
	if !at.unix() {
		// For a cancellation: the address reached, not its name.
		to.addr = nc.RemoteAddr().String()
	}
	s := &loggedIn{session: session{nc: nc, br: bufio.NewReaderSize(nc, 1<<16), at: to, version: ProtocolVersion}}
	stop := context.AfterFunc(ctx, func() { nc.SetDeadline(time.Unix(1, 0)) })
	err = s.logIn(cfg)
	if !stop() && err == nil {
		err = ctx.Err()
	}
	if err != nil {
		nc.Close()
		var e *Error
		if !errors.As(err, &e) || ctx.Err() != nil {
			if ctx.Err() != nil {
				err = ctx.Err()
			}
			err = &Error{Code: "08001", Message: fmt.Sprintf("cannot log in to %s: %v", at, err), cause: err, unsent: true}
		}
		return nil, err
	}
	return s, nil
}

func (s *loggedIn) logIn(cfg *Config) error {
	hello := le.AppendUint16(nil, ProtocolVersion)
	// (The password stays empty: it is proved, not sent.)
	for _, x := range []string{cfg.User, cfg.Database, "", cfg.ClientName} {
		hello = putStr(hello, x)
	}
	if _, err := s.nc.Write(message('H', hello)); err != nil {
		return err
	}
	answer := func(text string) error {
		_, err := s.nc.Write(message('a', putStr(nil, text)))
		return err
	}
	var proof *scram
	asked := false
	for {
		kind, body, err := readMessage(s.br)
		if err != nil {
			return err
		}
		r := reader{b: body}
		switch kind {
		case 'A':
			msg := r.str()
			if r.err != nil {
				return r.err
			}
			switch {
			case !asked:
				asked = true
				if proof, err = s.authenticate(cfg, strings.Fields(msg), answer); err != nil {
					return err
				}
			case proof == nil:
				return failure("08P01", "an authentication message out of turn")
			case strings.HasPrefix(msg, "v="):
				if err := proof.verify(msg); err != nil {
					return err
				}
			default:
				reply, err := proof.respond(msg)
				if err != nil {
					return err
				}
				if err := answer(reply); err != nil {
					return err
				}
			}
		case 'W':
			if proof != nil && !proof.verified {
				// It asked for the password's proof and gave none of its own.
				return failure("28000", "the server could not prove it knows the password")
			}
			s.version, s.serverVersion, s.id = r.u16(), r.str(), r.u32()
			if s.version >= 12 {
				s.role = r.u8()
			}
			if s.version >= 17 {
				s.secret = r.take(16)
			}
			if r.err == nil && (s.version < 7 || s.version > ProtocolVersion) {
				return failure("08P01", "the server speaks version %d of the protocol; this driver 7 to %d", s.version, ProtocolVersion)
			}
		case 'R':
			s.lastCommit = s.ready(&r)
			if r.err == nil && s.serverVersion == "" {
				return failure("08P01", "a session ready with no welcome")
			}
			return r.err
		case 'E':
			return serverError(body)
		default:
			return unexpected(kind)
		}
		if r.err != nil {
			return r.err
		}
	}
}

// authenticate answers the mechanisms offered with the one that fits.
func (s *session) authenticate(cfg *Config, offered []string, answer func(string) error) (*scram, error) {
	tc, overTLS := s.nc.(*tls.Conn)
	switch {
	case cfg.Token != "":
		if !slices.Contains(offered, "OAUTHBEARER") {
			return nil, failure("28000", "the server does not take bearer tokens")
		}
		// RFC 7628's initial response.
		return nil, answer("n,,\x01auth=Bearer " + cfg.Token + "\x01\x01")
	case slices.Contains(offered, "SCRAM-SHA-256"):
		var binding []byte
		if overTLS {
			if certs := tc.ConnectionState().PeerCertificates; len(certs) > 0 {
				binding = serverEndPoint(certs[0])
			}
		}
		plus := slices.Contains(offered, "SCRAM-SHA-256-PLUS")
		if tamper != nil {
			binding, plus = tamper(binding, plus)
		}
		p := newScram(cfg.Password, binding, plus)
		return p, answer(p.first())
	case slices.Contains(offered, "PLAIN"):
		// A directory checks this user's password: the password itself (RFC
		// 4616), never without TLS.
		if !overTLS {
			return nil, failure("28000", "the server asks for the password itself, which needs TLS")
		}
		return nil, answer("\x00" + cfg.User + "\x00" + cfg.Password)
	}
	return nil, failure("28000", "none of the server's ways to log in is known: %s", strings.Join(offered, " "))
}

// tamper is the tests': what someone between the client and the server
// would make of the binding and of the offer of it.
var tamper func(binding []byte, offered bool) ([]byte, bool)

func unexpected(kind byte) error { return failure("08P01", "unexpected message %q", rune(kind)) }

// ready reads a Ready: the transaction status and, from version 12, the
// session's last commit.
func (s *session) ready(r *reader) uint64 {
	s.status = Status(r.u8())
	if len(r.b) >= 8 {
		return r.u64()
	}
	return 0
}

// Status is the session's transaction status.
func (c *Conn) Status() Status { return c.status }

// Role is the server's (RolePrimary, RoleReplica, RoleReadOnly), as it was
// at the login.
func (c *Conn) Role() int { return int(c.role) }

// ServerVersion is the server's name and version ("nucleus 0.5.0").
func (c *Conn) ServerVersion() string { return c.serverVersion }

// SessionID is the session's number on the server.
func (c *Conn) SessionID() uint32 { return c.id }

// Server is the address of the server the connection is on.
func (c *Conn) Server() string { return c.at.server.String() }

// LastCommit is the newest commit the session knows of, its commit token: a
// replica that WaitCommit says has it shows what this session wrote.
func (c *Conn) LastCommit() uint64 { return c.lastCommit }

// Broken reports whether the connection has failed or was closed.
func (c *Conn) Broken() bool { return c.broken || c.closed }

// Close ends the session and the connection.
func (c *Conn) Close() error {
	if c.closed {
		return nil
	}
	c.closed = true
	if c.active != nil {
		c.active.stopped = true
		c.active.end()
	}
	if !c.broken {
		c.bye()
	}
	return nil
}

var rollback = regexp.MustCompile(`(?is)^\s*(rollback|abort)(\s+(work|transaction))?\s*(;|$)`)

// isRollback reports whether sql ends a transaction block by undoing it:
// what a lost block's next statement may be.  (Not ROLLBACK TO a savepoint:
// the block would go on.)
func isRollback(sql string) bool { return rollback.MatchString(sql) }

// enter readies the connection for a request: a result still open is
// stopped, a lost connection made anew.
func (c *Conn) enter(ctx context.Context, sql string) error {
	if c.closed {
		return ErrClosed
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if c.active != nil {
		c.active.yield()
	}
	if !c.broken {
		return nil
	}
	if !c.cfg.clustered() {
		return &Error{Code: "08003", Message: "the connection is broken: " + c.cause.Error(), cause: c.cause, unsent: true}
	}
	lost := c.lost
	if err := c.Reconnect(ctx); err != nil {
		return err
	}
	if lost && !isRollback(sql) {
		return failure("08007", "the connection was lost inside a transaction block: its work is gone")
	}
	return nil
}

// Reconnect connects anew to a server the target asks for, looking for up
// to FailoverTimeout (a replica being elected).  What the session set does
// not come along; its commit token does.  For a connection to a cluster
// (Hosts or a Target).
func (c *Conn) Reconnect(ctx context.Context) error {
	if c.closed {
		return ErrClosed
	}
	if !c.cfg.clustered() {
		return failure("55000", "reconnect: the connection was made with one server")
	}
	if c.active != nil {
		c.active.yield()
	}
	until := time.Now().Add(c.cfg.FailoverTimeout)
	wait := 50 * time.Millisecond
	for {
		s, err := settle(ctx, c.cfg)
		if err == nil {
			c.nc.Close()
			c.session = s.session
			c.lastCommit = max(c.lastCommit, s.lastCommit)
			c.broken, c.lost, c.cause = false, false, nil
			return nil
		}
		if ctx.Err() != nil || time.Now().Add(wait).After(until) {
			return err
		}
		select {
		case <-ctx.Done():
		case <-time.After(wait):
		}
		wait = min(wait*2, time.Second)
	}
}

// fail marks the connection failed by err; idle says whether no transaction
// block was open.
func (c *Conn) fail(err error, idle bool) error {
	c.broken, c.lost, c.cause = true, !idle, err
	c.nc.Close()
	return err
}

// request is one or more messages sent, and the reading of their answers.
type request struct {
	c     *Conn
	watch *watch
	idle  bool // no transaction block was open when it began
}

// send writes msgs — count requests — and begins to read their answers.
func (c *Conn) send(ctx context.Context, msgs []byte, count int) (*request, error) {
	q := &request{c: c, idle: c.status == StatusIdle}
	q.watch = newWatch(ctx, c, c.requests+1, c.requests+uint64(count))
	if err := q.write(msgs); err != nil {
		q.end()
		// Cut off on the way: the server never had a whole message.
		var e *Error
		if count == 1 && errors.As(err, &e) {
			e.unsent = true
		}
		return nil, err
	}
	c.requests += uint64(count)
	return q, nil
}

func (q *request) write(b []byte) error {
	q.watch.block()
	_, err := q.c.nc.Write(b)
	q.watch.unblock()
	if err != nil {
		return q.broke(err)
	}
	return nil
}

// read reads the next message.
func (q *request) read() (byte, []byte, error) {
	br := q.c.br
	if q.watch != nil {
		waits := true
		if br.Buffered() >= 5 {
			head, _ := br.Peek(5)
			waits = uint64(br.Buffered()) < 5+uint64(le.Uint32(head[1:]))
		}
		if waits {
			q.watch.block()
			defer q.watch.unblock()
		}
	}
	kind, body, err := readMessage(br)
	if err != nil {
		return 0, nil, q.broke(err)
	}
	return kind, body, nil
}

// broke marks the connection failed while the request ran: what came of it
// is unknown.
func (q *request) broke(err error) error {
	var e *Error
	if !errors.As(err, &e) {
		cause := err
		if q.watch.gaveUp() {
			cause = q.watch.ctx.Err()
		}
		e = &Error{Code: "08006", Message: "connection lost: " + err.Error(), cause: cause}
	}
	return q.c.fail(e, q.idle)
}

// ready reads the Ready that ends a request.
func (q *request) ready(body []byte) error {
	r := reader{b: body}
	token := q.c.session.ready(&r)
	if r.err != nil {
		return q.broke(r.err)
	}
	q.c.lastCommit = max(q.c.lastCommit, token)
	return nil
}

// refuseCopy tells a COPY … FROM STDIN there is no data to come.
func (q *request) refuseCopy() error {
	return q.write(message('f', putStr(nil, "this call sends no data: use CopyIn or Load for COPY FROM STDIN")))
}

// serverError is an E message's error; one the context's end brought is
// also the context's.
func (q *request) serverError(body []byte) error {
	err := serverError(body)
	var e *Error
	if errors.As(err, &e) && e.Code == "57014" && q.watch.gaveUp() {
		e.cause = q.watch.ctx.Err()
	}
	return err
}

func (q *request) end() { q.watch.end() }
