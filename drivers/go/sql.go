// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/json"
	"errors"
	"io"
	"reflect"
	"strings"
	"time"
)

// The database/sql driver: "nucleus", its data source a connection string
// (ParseConfig).  Pooling is database/sql's; a connection used again is
// first left as its login left it (DISCARD ALL), unless Config.SkipReset.

func init() { sql.Register("nucleus", sqlDriver{}) }

type sqlDriver struct{}

var (
	_ driver.DriverContext      = sqlDriver{}
	_ driver.Connector          = (*Connector)(nil)
	_ driver.QueryerContext     = (*DriverConn)(nil)
	_ driver.ExecerContext      = (*DriverConn)(nil)
	_ driver.ConnBeginTx        = (*DriverConn)(nil)
	_ driver.ConnPrepareContext = (*DriverConn)(nil)
	_ driver.Pinger             = (*DriverConn)(nil)
	_ driver.NamedValueChecker  = (*DriverConn)(nil)
	_ driver.SessionResetter    = (*DriverConn)(nil)
	_ driver.Validator          = (*DriverConn)(nil)
	_ driver.StmtQueryContext   = (*sqlStmt)(nil)
	_ driver.StmtExecContext    = (*sqlStmt)(nil)

	_ driver.RowsColumnTypeDatabaseTypeName = (*sqlRows)(nil)
	_ driver.RowsColumnTypeScanType         = (*sqlRows)(nil)
)

func (sqlDriver) Open(name string) (driver.Conn, error) {
	c, err := sqlDriver{}.OpenConnector(name)
	if err != nil {
		return nil, err
	}
	return c.Connect(context.Background())
}

func (sqlDriver) OpenConnector(name string) (driver.Connector, error) {
	cfg, err := ParseConfig(name)
	if err != nil {
		return nil, err
	}
	return NewConnector(cfg)
}

// Connector opens a database/sql pool's connections: sql.OpenDB(connector),
// for a Config rather than a connection string.
type Connector struct{ cfg *Config }

// NewConnector makes one; cfg is not kept.
func NewConnector(cfg *Config) (*Connector, error) {
	full, err := cfg.withDefaults()
	if err != nil {
		return nil, err
	}
	return &Connector{full}, nil
}

func (c *Connector) Connect(ctx context.Context) (driver.Conn, error) {
	conn, err := connect(ctx, c.cfg)
	if err != nil {
		return nil, err
	}
	return &DriverConn{c: conn}, nil
}

func (c *Connector) Driver() driver.Driver { return sqlDriver{} }

// DriverConn is database/sql's connection: what (*sql.Conn).Raw gives.
type DriverConn struct{ c *Conn }

// Conn is the connection itself, for what database/sql has no call for
// (Load, CopyIn, Pipeline, Subscribe, …), within Raw's function only.
func (d *DriverConn) Conn() *Conn { return d.c }

// bad turns an error that says nothing was run into the one database/sql
// takes for "try another connection".
func bad(ctx context.Context, err error) error {
	var e *Error
	if errors.As(err, &e) && e.unsent && ctx.Err() == nil {
		return driver.ErrBadConn
	}
	return err
}

func (d *DriverConn) Prepare(query string) (driver.Stmt, error) { return &sqlStmt{d, query}, nil }

func (d *DriverConn) PrepareContext(_ context.Context, query string) (driver.Stmt, error) {
	return d.Prepare(query)
}

func (d *DriverConn) Close() error { return d.c.Close() }

// Begin is deprecated in database/sql/driver, and still part of its Conn.
func (d *DriverConn) Begin() (driver.Tx, error) {
	return d.BeginTx(context.Background(), driver.TxOptions{})
}

func (d *DriverConn) BeginTx(ctx context.Context, opts driver.TxOptions) (driver.Tx, error) {
	o := TxOptions{ReadOnly: opts.ReadOnly}
	switch level := sql.IsolationLevel(opts.Isolation); level {
	case sql.LevelDefault:
	case sql.LevelReadUncommitted, sql.LevelReadCommitted, sql.LevelRepeatableRead, sql.LevelSerializable:
		o.Isolation = strings.ToUpper(level.String())
	case sql.LevelSnapshot:
		o.Isolation = "REPEATABLE READ" // which is snapshot isolation here
	default:
		return nil, failure("0A000", "isolation level %s", level)
	}
	begin, err := o.begin()
	if err != nil {
		return nil, err
	}
	if _, err := d.c.Exec(ctx, begin); err != nil {
		return nil, bad(ctx, err)
	}
	return &sqlTx{d.c, ctx}, nil
}

type sqlTx struct {
	c   *Conn
	ctx context.Context
}

func (t *sqlTx) Commit() error { return t.c.commit(t.ctx) }

func (t *sqlTx) Rollback() error {
	if !t.c.broken && t.c.status == StatusIdle {
		return nil
	}
	return t.c.undo(t.ctx)
}

func (d *DriverConn) Ping(ctx context.Context) error { return bad(ctx, d.c.Ping(ctx)) }

// CheckNamedValue takes every type the driver's own API does.
func (d *DriverConn) CheckNamedValue(v *driver.NamedValue) error {
	if v.Name != "" {
		return failure("0A000", "named parameters are not supported: $1, $2, …")
	}
	if _, ok := v.Value.(sql.Out); ok {
		return failure("0A000", "output parameters are not supported")
	}
	b, err := appendValue(nil, v.Value)
	v.Value = encoded(b)
	return err
}

func params(args []driver.NamedValue) []any {
	out := make([]any, len(args))
	for i, a := range args {
		out[i] = a.Value
	}
	return out
}

func (d *DriverConn) QueryContext(ctx context.Context, query string, args []driver.NamedValue) (driver.Rows, error) {
	// Kept: in a transaction another statement may run before these rows
	// are read to their end, and database/sql expects them all there after.
	r, err := d.c.open(ctx, query, params(args), formatTyped, d.c.cfg.FetchSize, true)
	if err != nil {
		return nil, bad(ctx, err)
	}
	return &sqlRows{r}, nil
}

func (d *DriverConn) ExecContext(ctx context.Context, query string, args []driver.NamedValue) (driver.Result, error) {
	r, err := last(d.c.queryAll(ctx, query, params(args), formatTyped, true))
	if err != nil {
		return nil, bad(ctx, err)
	}
	return sqlResult(r.Count), nil
}

type sqlResult int64

func (r sqlResult) LastInsertId() (int64, error) {
	return 0, &Error{Code: "0A000", Message: "LastInsertId is not supported", Hint: "INSERT … RETURNING id, by QueryRow."}
}

func (r sqlResult) RowsAffected() (int64, error) { return int64(r), nil }

// ResetSession readies a connection for its next user.  Whatever fails here
// is ErrBadConn, the only error database/sql heeds: nothing of the next
// user's has run.
func (d *DriverConn) ResetSession(ctx context.Context) error {
	c := d.c
	if c.Broken() || hungUp(c.nc) || c.reset(ctx) != nil {
		return driver.ErrBadConn
	}
	return nil
}

func (c *Conn) reset(ctx context.Context) error {
	if c.active != nil {
		c.active.Close()
	}
	if c.status != StatusIdle && !c.broken {
		if _, err := c.Exec(ctx, "ROLLBACK"); err != nil {
			return err
		}
	}
	if c.cfg.SkipReset {
		return nil
	}
	_, err := c.Exec(ctx, "DISCARD ALL")
	if code := ErrorCode(err); code == "42601" || code == "0A000" {
		// A server before 0.4.6 has none.
		_, err = c.Exec(ctx, "RESET ALL; RESET ROLE; UNSUBSCRIBE ALL")
	}
	return err
}

func (d *DriverConn) IsValid() bool { return !d.c.Broken() }

type sqlStmt struct {
	d     *DriverConn
	query string
}

func (s *sqlStmt) Close() error  { return nil }
func (s *sqlStmt) NumInput() int { return -1 }

func (s *sqlStmt) QueryContext(ctx context.Context, args []driver.NamedValue) (driver.Rows, error) {
	return s.d.QueryContext(ctx, s.query, args)
}

func (s *sqlStmt) ExecContext(ctx context.Context, args []driver.NamedValue) (driver.Result, error) {
	return s.d.ExecContext(ctx, s.query, args)
}

func named(args []driver.Value) []driver.NamedValue {
	out := make([]driver.NamedValue, len(args))
	for i, v := range args {
		out[i] = driver.NamedValue{Ordinal: i + 1, Value: v}
	}
	return out
}

func (s *sqlStmt) Query(args []driver.Value) (driver.Rows, error) {
	return s.QueryContext(context.Background(), named(args))
}

func (s *sqlStmt) Exec(args []driver.Value) (driver.Result, error) {
	return s.ExecContext(context.Background(), named(args))
}

type sqlRows struct{ r *Rows }

func (r *sqlRows) Columns() []string {
	out := make([]string, len(r.r.columns))
	for i, c := range r.r.columns {
		out[i] = c.Name
	}
	return out
}

func (r *sqlRows) Close() error { return r.r.Close() }

func (r *sqlRows) Next(dest []driver.Value) error {
	if !r.r.Next() {
		if err := r.r.Err(); err != nil {
			return err
		}
		return io.EOF
	}
	row, err := r.r.Values()
	if err != nil {
		return err
	}
	for i, v := range row {
		dest[i] = driverValue(v)
	}
	return nil
}

func (r *sqlRows) ColumnTypeDatabaseTypeName(i int) string {
	return strings.ToUpper(r.r.columns[i].Type)
}

func (r *sqlRows) ColumnTypeScanType(i int) reflect.Type {
	switch c := r.r.columns[i]; c.tag {
	case tagBool:
		return reflect.TypeFor[bool]()
	case tagSmallint:
		return reflect.TypeFor[int16]()
	case tagInteger:
		return reflect.TypeFor[int32]()
	case tagBigint:
		return reflect.TypeFor[int64]()
	case tagReal:
		return reflect.TypeFor[float32]()
	case tagDouble:
		return reflect.TypeFor[float64]()
	case tagDate, tagTimestamp, tagTimestamptz:
		return reflect.TypeFor[time.Time]()
	case tagBytea:
		return reflect.TypeFor[[]byte]()
	case tagArray:
		return reflect.TypeFor[[]any]()
	case tagExt:
		switch c.Type {
		case "json":
			return reflect.TypeFor[json.RawMessage]()
		case "vector":
			return reflect.TypeFor[[]float32]()
		case "uuid":
		case "sparsevec":
		default:
			return reflect.TypeFor[Ext]()
		}
	}
	return reflect.TypeFor[string]()
}
