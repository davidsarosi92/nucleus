// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Package nucleus is the Go driver for nucleus: the nucleus protocol (ncp,
// nucleus DOCS.md section 10) with nothing but the standard library.
//
// It has an API of its own:
//
//	db, err := nucleus.Connect(ctx, "nucleus://app:secret@db.internal/shop?tls=true")
//	defer db.Close()
//	_, err = db.Exec(ctx, "INSERT INTO t VALUES ($1, $2)", 1, "one")
//	rows, err := db.Query(ctx, "SELECT id, name FROM t") // read as they arrive
//	defer rows.Close()
//	for rows.Next() {
//		var id int64
//		var name string
//		err = rows.Scan(&id, &name)
//	}
//	err = rows.Err()
//
// and is a database/sql driver, named "nucleus":
//
//	pool, err := sql.Open("nucleus", "nucleus://app:secret@db.internal/shop")
//
// A [Conn] is one session and is used by one goroutine at a time; for many
// goroutines use database/sql, which pools.  Every call takes a context:
// when it ends while a statement runs, the server is asked to stop that
// statement — that one and no other — and the session goes on.
package nucleus

import (
	"context"
	"crypto/tls"
	"math"
	"net"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"time"
)

// Version is this driver's version.
const Version = "0.1.0"

// ProtocolVersion is the newest version of the protocol the driver speaks;
// with an older server it speaks the server's.
const ProtocolVersion = 17

const (
	// DefaultPort is the server's port.
	DefaultPort = 20035
	// DefaultFetch is how many rows a streamed result is asked for at a time.
	DefaultFetch = 1000
	// DefaultBatch is how many rows a columnar batch holds when none is given.
	DefaultBatch = 65536
	// PipelineWindow is how many bytes of statements a pipeline sends before
	// it reads their replies: less than the sockets' buffers hold (DOCS.md
	// section 10, Pipelining).
	PipelineWindow = 32 << 10
)

// A server's role, as its welcome says it (protocol version 12).
const (
	RolePrimary  = 0
	RoleReplica  = 1
	RoleReadOnly = 2 // a primary taking no writes (no lease, stepped down; a witness)
)

// Status is a session's transaction status.
type Status uint8

const (
	StatusIdle          Status = 0 // outside a transaction block
	StatusInTransaction Status = 1
	StatusFailed        Status = 2 // in a block an error ended: ROLLBACK is next
)

// Config says where and how to connect.  Its zero value reaches a local
// server as it starts; ParseConfig makes one from a connection string.
type Config struct {
	Host string // a name, an address, or the path of a Unix socket (from "/"); "": 127.0.0.1
	Port int    // 0: DefaultPort

	// User, Password and Database are "nucleus" each when User is empty (and
	// there is no Token); with a User given, an empty Password is empty.
	User     string
	Password string
	Database string // or a branch's name; "": nucleus
	Token    string // an OpenID Connect identity token, instead of the password

	// Hosts are a cluster's further servers ("host:port"), Target which of
	// them to settle on: "primary" (the default), "any", "replica" or
	// "prefer-replica".  LoadBalance shuffles them first.
	Hosts       []string
	Target      string
	LoadBalance bool

	Timeout         time.Duration // to connect and log in to one server; 0: 10 s
	FailoverTimeout time.Duration // looking for a server again after a failover; 0: 30 s
	// CancelTimeout is how long after its context ended a call waits for the
	// server to stop the statement; then the connection is given up.  0: 5 s.
	CancelTimeout time.Duration

	TLS           bool   // encrypt, the server's certificate checked
	TLSCA         string // a PEM file of CAs instead of the system's (implies TLS)
	TLSSkipVerify bool   // do not check the certificate: anyone can pose as the server
	TLSCert       string // a client certificate and its key (PEM files): one
	TLSKey        string // naming the user logs it in without a password
	// TLSConfig, when set, is the base of the TLS settings (implies TLS);
	// the fields above are applied to a copy of it.
	TLSConfig *tls.Config

	ClientName string // as the server's logs show it; "": nucleus-go
	FetchSize  int    // rows a streamed result is asked for at a time; 0: DefaultFetch

	// SkipReset (database/sql only) keeps a pooled connection's session as
	// its last user left it, saving the round trip of DISCARD ALL: settings,
	// SET ROLE, live queries and subjects' keys then reach the next user.
	SkipReset bool
}

func (c Config) withDefaults() (*Config, error) {
	if c.Host == "" {
		c.Host = "127.0.0.1"
	}
	if c.Port == 0 {
		c.Port = DefaultPort
	}
	if c.User == "" && c.Token == "" {
		c.User = "nucleus"
		if c.Password == "" {
			c.Password = "nucleus"
		}
	}
	if c.Database == "" {
		c.Database = "nucleus"
	}
	if c.Target == "" {
		c.Target = "primary"
	}
	switch c.Target {
	case "primary", "any", "replica", "prefer-replica":
	default:
		return nil, failure("22023", "target %q: primary, any, replica or prefer-replica", c.Target)
	}
	if c.Timeout <= 0 {
		c.Timeout = 10 * time.Second
	}
	if c.FailoverTimeout <= 0 {
		c.FailoverTimeout = 30 * time.Second
	}
	if c.CancelTimeout <= 0 {
		c.CancelTimeout = 5 * time.Second
	}
	if c.ClientName == "" {
		c.ClientName = "nucleus-go"
	}
	if c.FetchSize <= 0 {
		c.FetchSize = DefaultFetch
	}
	if c.TLSCA != "" || c.TLSConfig != nil {
		c.TLS = true
	}
	if (c.TLSCert == "") != (c.TLSKey == "") {
		return nil, failure("22023", "a client certificate needs both its certificate and its key")
	}
	c.Hosts = slices.Clone(c.Hosts)
	return &c, nil
}

// clustered reports whether connections are looked for among servers, and
// found anew when one is lost.
func (c *Config) clustered() bool { return len(c.Hosts) > 0 || c.Target != "primary" }

type server struct {
	host string
	port int
}

func (s server) String() string {
	if s.unix() {
		return s.host
	}
	return net.JoinHostPort(s.host, strconv.Itoa(s.port))
}

func (s server) unix() bool { return strings.HasPrefix(s.host, "/") }

// parseServer reads "host", "host:port", "[v6]", "[v6]:port", or a Unix
// socket's path, its slashes written %2F in a URL.
func parseServer(s string) (server, error) {
	bad := func() (server, error) { return server{}, failure("22023", "malformed server address %q", s) }
	if u, err := url.PathUnescape(s); err == nil && strings.HasPrefix(u, "/") {
		return server{u, DefaultPort}, nil
	}
	host, port := s, ""
	if strings.HasPrefix(s, "[") {
		end := strings.IndexByte(s, ']')
		if end < 0 {
			return bad()
		}
		rest := s[end+1:]
		host = s[1:end]
		if rest != "" {
			if rest[0] != ':' {
				return bad()
			}
			port = rest[1:]
		}
	} else if strings.Count(s, ":") == 1 {
		host, port, _ = strings.Cut(s, ":")
	}
	if host == "" {
		return bad()
	}
	n := DefaultPort
	if port != "" {
		p, err := strconv.ParseUint(port, 10, 16)
		if err != nil || p == 0 {
			return bad()
		}
		n = int(p)
	}
	return server{host, n}, nil
}

// ParseConfig reads a connection string:
//
//	nucleus://user:password@host:port/database?tls=true
//	nucleus://user:password@a:1,b:2,[::1]:3/database?target=replica
//	nucleus://user:password@%2Ftmp%2Fnucleus.sock/database
//	/tmp/nucleus.sock     the server's Unix socket
//	db.internal:20035     a server, with the defaults
//
// The parameters are every driver's: tls, tls_ca, tls_verify, tls_cert,
// tls_key, token, timeout and failover_timeout (seconds), target,
// load_balance.  What is not given has the defaults of a local server
// (user, password and database "nucleus").
func ParseConfig(s string) (*Config, error) {
	c := &Config{Host: "127.0.0.1", Port: DefaultPort, User: "nucleus", Password: "nucleus", Database: "nucleus"}
	if s == "" {
		return c, nil
	}
	rest, isURL := strings.CutPrefix(s, "nucleus://")
	if !isURL {
		if s == ":memory:" || strings.HasPrefix(s, "file:") || strings.Contains(s, "://") {
			return nil, failure("0A000", "the Go driver connects to a server: nucleus://user:password@host:port/database")
		}
		at, err := parseServer(s)
		if err != nil {
			return nil, err
		}
		c.Host, c.Port = at.host, at.port
		return c, nil
	}
	// Split by hand: net/url refuses an authority of several servers.
	rest, _, _ = strings.Cut(rest, "#")
	rest, query, _ := strings.Cut(rest, "?")
	netloc, path, _ := strings.Cut(rest, "/")
	unescape := func(what, s string) (string, error) {
		u, err := url.PathUnescape(s)
		if err != nil {
			// (Without the text: it may be a password.)
			return "", failure("22023", "the connection string's %s is badly escaped", what)
		}
		return u, nil
	}
	var err error
	if at := strings.LastIndexByte(netloc, '@'); at >= 0 {
		user, password, given := strings.Cut(netloc[:at], ":")
		if c.User, err = unescape("user", user); err != nil {
			return nil, err
		}
		if given {
			if c.Password, err = unescape("password", password); err != nil {
				return nil, err
			}
		}
		netloc = netloc[at+1:]
	}
	first := true
	for _, one := range strings.Split(netloc, ",") {
		if one == "" {
			continue
		}
		at, err := parseServer(one)
		if err != nil {
			return nil, err
		}
		if first {
			c.Host, c.Port, first = at.host, at.port, false
		} else {
			c.Hosts = append(c.Hosts, one)
		}
	}
	if path = strings.Trim(path, "/"); path != "" {
		if c.Database, err = unescape("database", path); err != nil {
			return nil, err
		}
	}
	params, err := url.ParseQuery(query)
	if err != nil {
		return nil, failure("22023", "the connection string's parameters are malformed")
	}
	for k, vs := range params {
		v := vs[len(vs)-1]
		switch k {
		case "tls":
			c.TLS, err = parseBool(k, v)
		case "tls_verify":
			var verify bool
			verify, err = parseBool(k, v)
			c.TLSSkipVerify = !verify
		case "tls_ca":
			c.TLSCA = v
		case "tls_cert":
			c.TLSCert = v
		case "tls_key":
			c.TLSKey = v
		case "token":
			c.Token = v
		case "timeout":
			c.Timeout, err = parseSeconds(k, v)
		case "failover_timeout":
			c.FailoverTimeout, err = parseSeconds(k, v)
		case "target":
			c.Target = v
		case "load_balance":
			if v == "random" {
				v = "true"
			}
			c.LoadBalance, err = parseBool(k, v)
		default:
			return nil, failure("22023", "unknown connection option %q", k)
		}
		if err != nil {
			return nil, err
		}
	}
	return c, nil
}

func parseBool(name, v string) (bool, error) {
	switch strings.ToLower(v) {
	case "1", "true", "yes", "on":
		return true, nil
	case "0", "false", "no", "off":
		return false, nil
	}
	// Refused rather than taken for false: a misspelt tls=ture must not
	// connect in the clear.
	return false, failure("22023", "connection option %s=%q: true or false", name, v)
}

func parseSeconds(name, v string) (time.Duration, error) {
	f, err := strconv.ParseFloat(v, 64)
	if err != nil || math.IsNaN(f) || f <= 0 || f > 1e9 {
		return 0, failure("22023", "connection option %s=%q: seconds", name, v)
	}
	return time.Duration(f * float64(time.Second)), nil
}

// Connect opens a connection by a connection string (ParseConfig; "" is a
// local server as it starts).  ctx bounds the connecting, not what follows.
func Connect(ctx context.Context, connString string) (*Conn, error) {
	c, err := ParseConfig(connString)
	if err != nil {
		return nil, err
	}
	return ConnectConfig(ctx, c)
}

// ConnectConfig opens a connection as cfg says; cfg is not kept.
func ConnectConfig(ctx context.Context, cfg *Config) (*Conn, error) {
	full, err := cfg.withDefaults()
	if err != nil {
		return nil, err
	}
	return connect(ctx, full)
}
