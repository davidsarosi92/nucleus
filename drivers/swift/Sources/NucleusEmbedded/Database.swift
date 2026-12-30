// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// A database inside the app (PLAN.md §M14.23): the embedded edition — the
// engine, linked in from NucleusEmbedded.xcframework — with the driver's
// API.  Each connect() is a session with the API a server's connection has.
//
//   import NucleusEmbedded
//   let db = try Database.open(named: "app")    // Application Support/app
//   let conn = try db.connect()
//   try conn.query("CREATE TABLE IF NOT EXISTS notes (id INT PRIMARY KEY, body TEXT)")
//   try conn.query("INSERT INTO notes VALUES ($1, $2)", [1, "hello"])

import CNucleus
import CNucleusEmbedded
import Foundation
@_exported import Nucleus
import NucleusEmbeddedC

/// A database in the process: in a directory (kept), or in memory.
public final class Database {
    private let open: Handle
    /// Its directory, or ":memory:".
    public let path: String

    private init(_ db: OpaquePointer, path: String) {
        open = Handle(db)
        self.path = path
    }

    deinit { try? close() }

    /// Opens the database in directory `path` (made if missing), or a new
    /// one in memory for ":memory:".  `options`: "cache=64MB; checkpoint=16MB;
    /// sync=ordered|full; wal=minimal|full" (`checkpoint`: the log kept before
    /// it is let go of; 16MB on iOS, 1GB on macOS, unless given).  A directory this process has open already is
    /// shared; another process's is refused.
    ///
    /// `encryptionKey` (32 bytes) keeps everything written to the directory
    /// encrypted: a new database is made under it, an existing one opens
    /// with its own alone.  The error's `code` says what is wrong with it:
    /// `28000` (one is needed), `28P01` (another is), `55000` (the database
    /// is not encrypted).  Keep the key, in the Keychain for one: without it
    /// the data is lost.
    public static func open(_ path: String = ":memory:", options: String = "",
                            encryptionKey: Data? = nil) throws -> Database
    {
        var error: UnsafeMutablePointer<CChar>?
        var problem = Int32(NCE_OTHER)
        let db = withKey(encryptionKey) { key, count in
            nce_open_key(path, options, key, count, &problem, &error)
        }
        guard let db else {
            let message = error.map { String(cString: $0) } ?? "cannot open \(path)"
            nce_free_error(error)
            let code = switch problem {
            case Int32(NCE_KEY_NEEDED): "28000"
            case Int32(NCE_WRONG_KEY): "28P01"
            case Int32(NCE_NOT_ENCRYPTED): "55000"
            default: ""
            }
            throw NucleusError(code: code, message: message)
        }
        return Database(db, path: path)
    }

    /// A key's bytes for the engine; none: no address, 0 bytes.
    private static func withKey<T>(_ key: Data?, _ use: (UnsafePointer<UInt8>?, Int) -> T) -> T {
        guard let key else { return use(nil, 0) }
        // (An empty one may have no address: a key of 0 bytes, not none.)
        guard !key.isEmpty else { return withUnsafePointer(to: 0) { use($0, 0) } }
        return key.withUnsafeBytes { use($0.bindMemory(to: UInt8.self).baseAddress, key.count) }
    }

    /// The key (32 bytes) `BACKUP` seals what it writes under, for the
    /// databases in this process; `nil`: none any more.  An encrypted
    /// database is not backed up without one (`55000`).  `nucleus restore`
    /// takes it as `--backup-key`, a file of its 64 hexadecimal digits.
    public static func setBackupKey(_ key: Data?) throws {
        var error: UnsafeMutablePointer<CChar>?
        guard withKey(key, { nce_set_backup_key($0, $1, &error) }) == 0 else {
            let message = error.map { String(cString: $0) } ?? "the key was not taken"
            nce_free_error(error)
            throw NucleusError(message: message)
        }
    }

    /// Opens (or makes) the database `name` in the app's Application
    /// Support directory: kept with the app's data, backed up with it.
    public static func open(named name: String, options: String = "",
                            encryptionKey: Data? = nil) throws -> Database
    {
        let dir = try FileManager.default.url(for: .applicationSupportDirectory, in: .userDomainMask,
                                              appropriateFor: nil, create: true)
        return try open(dir.appendingPathComponent(name, isDirectory: true).path, options: options,
                        encryptionKey: encryptionKey)
    }

    /// A new session, as `user` (who it runs as: there is no login).
    public func connect(user: String = "nucleus", database: String = "nucleus",
                        clientName: String = "nucleus-swift (embedded)") throws -> Connection
    {
        guard let db = open.with({ $0 }) else { throw NucleusError(message: "the database is closed") }
        var cfg = nc_default_config()
        var err = nc_error()
        let c = user.withCString { u in
            database.withCString { d in
                clientName.withCString { n in
                    cfg.user = u
                    cfg.database = d
                    cfg.client_name = n
                    return nc_connect_embedded(db, &cfg, &err)
                }
            }
        }
        guard let c else { throw NucleusError(err) }
        return Connection(adopting: c, cancelling: { [open] token, err in
            // (Not closed meanwhile; a cancellation is answered at once.)
            open.with { db in
                if let db { return nc_cancel_embedded(db, token, err) }
                err.pointee = nc_error()
                withUnsafeMutableBytes(of: &err.pointee.message) {
                    $0.copyBytes(from: "the database is closed".utf8)
                }
                return -1
            }
        })
    }

    /// Closes it: its sessions end, a directory is checkpointed and free
    /// again.  Close its connections first.
    public func close() throws {
        guard let db = open.take() else { return }
        var error: UnsafeMutablePointer<CChar>?
        if nce_close(db, &error) != 0 {
            let message = error.map { String(cString: $0) } ?? "cannot close \(path)"
            nce_free_error(error)
            throw NucleusError(message: message)
        }
    }

    /// The engine's version.
    public static var engineVersion: String { String(cString: nce_version()) }
}

/// The open database, `nil` once closed: a cancellation from another
/// thread never meets one that closes.
private final class Handle: @unchecked Sendable {
    private let lock = NSLock()
    private var db: OpaquePointer?

    init(_ db: OpaquePointer) { self.db = db }

    func with<T>(_ f: (OpaquePointer?) -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return f(db)
    }

    func take() -> OpaquePointer? {
        lock.lock()
        defer { lock.unlock() }
        defer { db = nil }
        return db
    }
}
