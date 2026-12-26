// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//go:build unix

package nucleus

import (
	"crypto/tls"
	"net"
	"syscall"
)

// hungUp reports whether the server ended an idle connection: its socket is
// at its end, or holds bytes nobody asked for (an error saying the server
// shuts down).  Seen without a round trip.
func hungUp(nc net.Conn) bool {
	if t, ok := nc.(*tls.Conn); ok {
		nc = t.NetConn()
	}
	sc, ok := nc.(syscall.Conn)
	if !ok {
		return false
	}
	raw, err := sc.SyscallConn()
	if err != nil {
		return true
	}
	gone := false
	err = raw.Read(func(fd uintptr) bool {
		var b [1]byte
		_, _, err := syscall.Recvfrom(int(fd), b[:], syscall.MSG_PEEK)
		// (The socket does not block: nothing there is EAGAIN.)
		gone = err != syscall.EAGAIN && err != syscall.EWOULDBLOCK && err != syscall.EINTR
		return true
	})
	return gone || err != nil
}
