// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Sync between a device and a server (nucleus PLAN.md §M16.7, DOCS.md
// §8.48): the state and the rules are in the two databases; this only
// carries one's answer to the other.

extension Connection {
    /// One round of sync, this connection the device — usually a database
    /// in the app (`NucleusEmbedded`) — and `server` the server: the
    /// device's request (`SYNC REQUEST`), the server's answer (`SYNC $1`),
    /// the answer applied here (`SYNC APPLY $1`).  With `waitMs`, a server
    /// with nothing to send waits up to that long for a change to the
    /// device's shapes.  A failure on the way loses nothing: run the round
    /// again.
    ///
    /// A large shape's first copy comes in parts: then this is as many
    /// exchanges as it takes, each part kept as it comes.
    public func sync(with server: Connection, waitMs: UInt32? = nil) throws {
        var ask = waitMs.map { "SYNC REQUEST WAIT \($0)" } ?? "SYNC REQUEST"
        while true {
            let request = try jsonText(query(ask))
            let answer = try jsonText(server.query("SYNC $1", [.text(request)]))
            let done = try query("SYNC APPLY $1", [.text(answer)])
            if done.command != "SYNC APPLY MORE" { return }
            ask = "SYNC REQUEST"
        }
    }

    /// Rounds of `sync(with:)` until this device has nothing left to send
    /// (at most `rounds`); whether it got there.
    @discardableResult
    public func syncSettle(with server: Connection, rounds: Int = 10) throws -> Bool {
        for _ in 0..<rounds {
            try sync(with: server)
            if try syncPending() == 0 { return true }
        }
        return false
    }

    /// This device's writes not yet answered by the server.
    public func syncPending() throws -> Int64 {
        try query("SELECT count(*) FROM nc_catalog.sync_outbox").rows[0][0].intValue ?? 0
    }

    private func jsonText(_ r: QueryResult) throws -> String {
        switch r.rows.first?.values.first {
        case .json(let s)?, .text(let s)?: return s
        default: throw NucleusError(message: "sync: no json in the reply")
        }
    }
}
