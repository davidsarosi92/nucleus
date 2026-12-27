// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"io"
	"math/big"
	"net"
	"strconv"
	"strings"
	"testing"
	"time"
)

// Logging in, and where to.

func refused(t *testing.T, code string, change func(*Config)) {
	t.Helper()
	cfg := serverConfig(t)
	change(cfg)
	c, err := ConnectConfig(timed(t), cfg)
	if err == nil {
		c.Close()
	}
	fails(t, err, code)
}

func TestAnotherDatabase(t *testing.T) {
	here, ctx := open(t)
	shop := table()
	if _, err := here.Exec(ctx, "CREATE DATABASE "+shop); err != nil {
		fails(t, err, "42601")
		t.Skip("a server from before 0.5.0 has one database")
	}
	defer exec(t, here, ctx, "DROP DATABASE "+shop+" WITH (FORCE)")
	there, _ := open(t, func(c *Config) { c.Database = shop })
	same(t, exec(t, there, ctx, "SELECT current_database()").Rows, [][]any{{shop}})
	exec(t, there, ctx, "CREATE TABLE sold (name TEXT)")
	exec(t, there, ctx, "INSERT INTO sold VALUES ('Tihany')")
	_, err := here.Exec(ctx, "SELECT * FROM sold")
	fails(t, err, "42P01")
	same(t, exec(t, here, ctx, "SELECT name FROM "+shop+".public.sold").Rows, [][]any{{"Tihany"}})
}

func TestPasswords(t *testing.T) {
	refused(t, "28P01", func(c *Config) { c.User, c.Password = "nucleus", "wrong" })
	refused(t, "28P01", func(c *Config) { c.User, c.Password = "go_nobody", "x" })
	cfg := serverConfig(t)
	c, err := Connect(timed(t), fmt.Sprintf("nucleus://nucleus:nucleus@%s:%d/nucleus", cfg.Host, cfg.Port))
	check(t, err)
	check(t, c.Close())
	if _, err := c.Exec(timed(t), "SELECT 1"); !errors.Is(err, ErrClosed) {
		t.Error(err)
	}
}

func TestTLS(t *testing.T) {
	ca := env(t, "NUCLEUS_TLS_CA")
	c, ctx := open(t, func(c *Config) { c.TLSCA = ca })
	same(t, one(t, c, ctx, "SELECT 'over tls'"), "over tls")
	c, ctx = open(t, func(c *Config) { c.TLS, c.TLSSkipVerify = true, true })
	same(t, one(t, c, ctx, "SELECT 1"), "1")
	// The test CA is not among the system's.
	refused(t, "08001", func(c *Config) { c.TLS = true })
	refused(t, "28P01", func(c *Config) { c.TLSCA, c.User, c.Password = ca, "nucleus", "wrong" })
	// A client certificate naming the user stands in for its password.
	cert, key := env(t, "NUCLEUS_TLS_CERT"), env(t, "NUCLEUS_TLS_KEY")
	c, ctx = open(t, func(c *Config) {
		c.TLSCA, c.TLSCert, c.TLSKey, c.User, c.Password = ca, cert, key, "nucleus", "wrong"
	})
	same(t, one(t, c, ctx, "SELECT current_user"), "nucleus")
}

func TestChannelBinding(t *testing.T) {
	ca := env(t, "NUCLEUS_TLS_CA")
	defer func() { tamper = nil }()
	// Untouched, the login is bound: offered, and with a value to bind to.
	bound := false
	tamper = func(b []byte, offered bool) ([]byte, bool) { bound = offered && len(b) > 0; return b, offered }
	c, ctx := open(t, func(c *Config) { c.TLSCA = ca })
	same(t, one(t, c, ctx, "SELECT 1"), "1")
	if !bound {
		t.Error("the login over TLS was not bound to it")
	}
	// Someone in between has a TLS session of its own with each side: the
	// certificate the client saw is not the server's.
	tamper = func(b []byte, offered bool) ([]byte, bool) {
		b = bytes.Clone(b)
		b[0] ^= 1
		return b, offered
	}
	// (The server calls the message malformed; the password was right.)
	refused(t, "08P01", func(c *Config) { c.TLSCA = ca })
	// Or takes the offer of a binding away.
	tamper = func(b []byte, _ bool) ([]byte, bool) { return b, false }
	refused(t, "28P01", func(c *Config) { c.TLSCA = ca })
}

// A relay in the middle, its certificate its own, to a client that checks
// none: what the binding is for.
func TestSomeoneInTheMiddle(t *testing.T) {
	env(t, "NUCLEUS_TLS_CA")
	cfg := serverConfig(t)
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	check(t, err)
	of := &x509.Certificate{SerialNumber: big.NewInt(1), NotAfter: time.Now().Add(time.Hour)}
	der, err := x509.CreateCertificate(rand.Reader, of, of, key.Public(), key)
	check(t, err)
	l, err := net.Listen("tcp", "127.0.0.1:0")
	check(t, err)
	defer l.Close()
	relayed := make(chan bool, 2)
	go func() {
		for {
			nc, err := l.Accept()
			if err != nil {
				return
			}
			go func() {
				defer nc.Close()
				nc.SetDeadline(time.Now().Add(10 * time.Second))
				up, err := tls.Dial("tcp", net.JoinHostPort(cfg.Host, strconv.Itoa(cfg.Port)), &tls.Config{InsecureSkipVerify: true})
				if err != nil {
					t.Error(err)
					return
				}
				defer up.Close()
				up.SetDeadline(time.Now().Add(10 * time.Second))
				down := tls.Server(nc, &tls.Config{Certificates: []tls.Certificate{{Certificate: [][]byte{der}, PrivateKey: key}}})
				go func() { io.Copy(up, down); up.CloseWrite() }()
				n, _ := io.Copy(down, up)
				relayed <- n > 0
			}()
		}
	}()
	port := l.Addr().(*net.TCPAddr).Port
	refused(t, "08P01", func(c *Config) { c.Port, c.TLS, c.TLSSkipVerify = port, true, true })
	if !<-relayed {
		t.Error("the server was never reached")
	}
}

func TestDirectory(t *testing.T) {
	user, password, ca := env(t, "NUCLEUS_LDAP_USER"), env(t, "NUCLEUS_LDAP_PASSWORD"), env(t, "NUCLEUS_TLS_CA")
	c, ctx := open(t, func(c *Config) { c.User, c.Password, c.TLSCA = user, password, ca })
	same(t, one(t, c, ctx, "SELECT current_user"), user)
	refused(t, "28P01", func(c *Config) { c.User, c.Password, c.TLSCA = user, "wrong", ca })
	refused(t, "28000", func(c *Config) { c.User, c.Password = user, password })
}

func TestToken(t *testing.T) {
	token := env(t, "NUCLEUS_TOKEN")
	c, ctx := open(t, func(c *Config) { c.Token = token })
	same(t, one(t, c, ctx, "SELECT current_user"), "drivers_oidc")
	same(t, one(t, c, ctx, "SELECT current_setting('nucleus.claims.tenant')"), "acme")
	refused(t, "28000", func(c *Config) { c.Token = "not.a.token" })
}

func TestUnixSocket(t *testing.T) {
	path := env(t, "NUCLEUS_SOCKET")
	for _, s := range []string{path, "nucleus://nucleus:nucleus@" + strings.ReplaceAll(path, "/", "%2F") + "/nucleus"} {
		ctx := timed(t)
		c, err := Connect(ctx, s)
		check(t, err)
		same(t, one(t, c, ctx, "SELECT 'by the socket'"), "by the socket")
		check(t, c.Close())
	}
	refused(t, "0A000", func(c *Config) { c.Host, c.TLS = path, true })
}

func TestTargets(t *testing.T) {
	// The one server is a primary.
	refused(t, "08006", func(c *Config) { c.Target, c.FailoverTimeout = "replica", time.Second })
	for _, target := range []string{"any", "prefer-replica", "primary"} {
		c, ctx := open(t, func(c *Config) { c.Target = target })
		same(t, []any{c.Role(), one(t, c, ctx, "SELECT 1")}, []any{RolePrimary, "1"})
	}
	// A member that does not answer is passed by.
	c, ctx := open(t, func(c *Config) {
		c.Hosts = []string{fmt.Sprintf("%s:%d", c.Host, c.Port)}
		c.Port = 1
	})
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (id INT)")
	token := c.LastCommit()
	if token == 0 {
		t.Error("no commit token")
	}
	has, err := c.WaitCommit(ctx, token, time.Second)
	check(t, err)
	same(t, has, true)
}

func TestLostConnections(t *testing.T) {
	c, ctx := open(t, func(c *Config) { c.Hosts = []string{fmt.Sprintf("%s:%d", c.Host, c.Port)} })
	n := table()
	exec(t, c, ctx, "CREATE TABLE "+n+" (id INT)")
	// Cut while idle: a statement that was not sent runs on a connection
	// made anew.
	c.nc.Close()
	same(t, one(t, c, ctx, "SELECT 1"), "1")
	// Cut inside a block: its work is gone, and the caller is told before
	// anything of it runs outside a block.
	exec(t, c, ctx, "BEGIN")
	exec(t, c, ctx, "INSERT INTO "+n+" VALUES (1)")
	c.nc.Close()
	told := 0
	for i := range 4 {
		if _, err := c.Exec(ctx, "INSERT INTO "+n+" VALUES ($1)", 10+i); err != nil {
			if told++; !strings.HasPrefix(ErrorCode(err), "08") {
				t.Error(err)
			}
		} else if told == 0 {
			t.Fatal("a lost block's statement ran alone")
		}
	}
	t.Logf("told %d times", told)
	if got := one(t, c, ctx, "SELECT count(*) FROM "+n+" WHERE id = 1"); got != "0" {
		t.Error("the lost block's row is there")
	}
}
