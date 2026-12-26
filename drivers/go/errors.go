// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"database/sql"
	"errors"
	"fmt"
)

// Error is an error the server reported, or the driver's own about the
// connection or a value.
type Error struct {
	Code    string // the SQLSTATE; "" when there is none
	Message string
	Hint    string // what to do about it (the name meant, the cast that would work), or ""

	cause  error
	unsent bool // nothing of the statement reached the server
}

func (e *Error) Error() string {
	if e.Code == "" {
		return "nucleus: " + e.Message
	}
	return fmt.Sprintf("nucleus: %s (%s)", e.Message, e.Code)
}

// Unwrap gives what caused it: the context's error for a statement the
// context cancelled, the network's for a lost connection.
func (e *Error) Unwrap() error { return e.cause }

// ErrorCode is err's SQLSTATE, or "" when it has none.
func ErrorCode(err error) string {
	var e *Error
	if errors.As(err, &e) {
		return e.Code
	}
	return ""
}

var (
	// ErrNoRows is what a Row's Scan returns when there was none
	// (database/sql's own).
	ErrNoRows = sql.ErrNoRows
	// ErrStopped is the error of a streamed result stopped by another
	// statement on its connection before its end was read.
	ErrStopped = errors.New("nucleus: this result was stopped: another statement ran on its connection " +
		"(read it to its end, or close it, before running another)")
	// ErrClosed is the error of a connection used after its Close.
	ErrClosed = errors.New("nucleus: the connection is closed")
)

func failure(code, format string, args ...any) *Error {
	return &Error{Code: code, Message: fmt.Sprintf(format, args...)}
}

// serverError reads an E message (its hint from protocol version 5).
func serverError(body []byte) error {
	r := reader{b: body}
	e := &Error{Code: r.str(), Message: r.str()}
	if len(r.b) > 0 {
		e.Hint = r.str()
	}
	if r.err != nil {
		return r.err
	}
	return e
}
