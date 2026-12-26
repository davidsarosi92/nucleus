// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//go:build !unix

package nucleus

import "net"

// hungUp cannot be told here without a round trip.
func hungUp(net.Conn) bool { return false }
