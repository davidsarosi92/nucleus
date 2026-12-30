// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The same cases on a database inside the process (the embedded edition),
// and what is its own: a directory kept across opens.

import Foundation
import NucleusEmbedded
import XCTest

final class NucleusEmbeddedTests: XCTestCase {
    static var db: Database!

    override class func setUp() {
        db = try! Database.open(":memory:")
    }

    override class func tearDown() {
        try! db.close()
    }

    func connect() throws -> Connection { try Self.db.connect() }

    func testTypesBothWays() throws { try Conformance.typesBothWays(connect()) }
    func testCoreTypes() throws { try Conformance.coreTypes(connect()) }
    func testUuid() throws { try Conformance.uuid(connect()) }
    func testVectors() throws { try Conformance.vectors(connect()) }
    func testJson() throws { try Conformance.json(connect()) }
    func testErrors() throws { try Conformance.errors(connect()) }

    /// A running statement cancelled, and that one alone.
    func testCancel() throws {
        let db = try connect()
        let token = try XCTUnwrap(db.cancelToken())
        let done = expectation(description: "cancelled")
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) {
            XCTAssertEqual(try? token.cancel(), true)
            done.fulfill()
        }
        XCTAssertThrowsError(try db.query("SELECT count(*) FROM generate_series(1, 100000) a, "
                + "generate_series(1, 100000) b WHERE a.a + b.b = -1")) {
            XCTAssertEqual(($0 as? NucleusError)?.code, "57014")
        }
        wait(for: [done], timeout: 10)
        try db.query("SELECT 1")
        XCTAssertFalse(try token.cancel())
        // On a database closed since: refused, nothing touched.
        let other = try Database.open(":memory:")
        let session = try other.connect()
        let late = try XCTUnwrap(session.cancelToken())
        session.close()
        try other.close()
        XCTAssertThrowsError(try late.cancel())
    }

    func testTransactions() throws { try Conformance.transactions(connect()) }
    func testDocuments() throws { try Conformance.documents(connect()) }
    func testStreams() throws { try Conformance.streams(connect()) }
    func testQueues() throws { try Conformance.queues(connect()) }
    func testLiveQueries() throws { try Conformance.liveQueries(connect()) }
    func testCursors() throws { try Conformance.cursors(connect()) }
    func testCopyAndPipelines() throws { try Conformance.copyAndPipelines(connect()) }

    /// A device in the app syncs with a server (here another database in
    /// the process, with the history that sends only the changes).
    func testSync() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("nucleus-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let serverDb = try Database.open(dir.path, options: "history=1h")
        let server = try serverDb.connect()
        let device = try connect()
        try server.query("CREATE TABLE todos (id INT PRIMARY KEY, title TEXT, done BOOLEAN)")
        try server.query("INSERT INTO todos VALUES (1, 'milk', false), (2, 'eggs', false)")
        try device.query("SYNC SHAPE todos AS SELECT * FROM todos")
        try device.sync(with: server)
        XCTAssertEqual(try device.query("SELECT title FROM todos ORDER BY id").rows.map { $0[0] }, ["milk", "eggs"])
        // Offline on both sides: the server's write wins the row both changed.
        try device.query("UPDATE todos SET done = true WHERE id = 1")
        try device.query("UPDATE todos SET title = 'mine' WHERE id = 2")
        try server.query("UPDATE todos SET title = 'theirs' WHERE id = 2")
        XCTAssertEqual(try device.syncPending(), 2)
        XCTAssertTrue(try device.syncSettle(with: server))
        let sql = "SELECT id, title, done FROM todos ORDER BY id"
        XCTAssertEqual(try device.query(sql).rows.map(\.values), try server.query(sql).rows.map(\.values))
        XCTAssertEqual(try device.query("SELECT code FROM nc_sync_refused").rows[0][0], "23N01")
        // One round takes a copy in parts (of a few rows, for tests).
        try server.query("CREATE TABLE many (id INT PRIMARY KEY)")
        try server.query("INSERT INTO many SELECT g FROM generate_series(1, 20) g")
        try server.query("SET sync_changes = 'parts'")
        try device.query("SYNC SHAPE many AS SELECT * FROM many")
        try device.sync(with: server)
        XCTAssertEqual(try device.query("SELECT max(id) FROM many").rows[0][0].intValue, 20)
        device.close()
        server.close()
        try serverDb.close()
    }

    /// A directory keeps what was committed: closed, opened again.
    func testDirectoryKeepsData() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("nucleus-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        do {
            let db = try Database.open(dir.path, options: "cache=16MB")
            let c = try db.connect()
            try c.query("CREATE TABLE notes (id INT PRIMARY KEY, body TEXT)")
            try c.executeMany("INSERT INTO notes VALUES ($1, $2)", (1...1000).map { [.int32(Int32($0)), .text("note \($0)")] })
            c.close()
            try db.close()
        }
        let db = try Database.open(dir.path)
        let c = try db.connect()
        XCTAssertEqual(try c.query("SELECT count(*), max(body) FROM notes").rows[0].values, [.int(1000), "note 999"])
        // Two sessions, one database: the second sees the first's commit.
        let other = try db.connect(user: "nucleus")
        try c.query("INSERT INTO notes VALUES (1001, 'from c')")
        XCTAssertEqual(try other.query("SELECT body FROM notes WHERE id = 1001").rows[0][0], "from c")
        other.close()
        c.close()
        try db.close()
    }

    /// Under a key: opened with it alone, nothing in the clear on disk.
    func testEncrypted() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("nucleus-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let sealed = dir.appendingPathComponent("sealed").path, plain = dir.appendingPathComponent("plain").path
        let key = Data(0..<32), other = Data(repeating: 7, count: 32)
        func refused(_ code: String, _ path: String, _ key: Data?, line: UInt = #line) {
            XCTAssertThrowsError(try Database.open(path, encryptionKey: key), line: line) {
                XCTAssertEqual(($0 as? NucleusError)?.code, code, "\($0)", line: line)
            }
        }
        refused("", sealed, Data())
        let db = try Database.open(sealed, encryptionKey: key)
        let c = try db.connect()
        try c.query("CREATE TABLE t AS SELECT 'SECRETWORD' AS v")
        refused("28000", sealed, nil)
        refused("28P01", sealed, other)
        let backup = "BACKUP TO '\(dir.path)/backup'"
        XCTAssertThrowsError(try c.query(backup)) { XCTAssertEqual(($0 as? NucleusError)?.code, "55000") }
        XCTAssertThrowsError(try Database.setBackupKey(Data(count: 5)))
        try Database.setBackupKey(other)
        try c.query(backup)
        try Database.setBackupKey(nil)
        c.close()
        try db.close()
        for name in try FileManager.default.subpathsOfDirectory(atPath: dir.path) {
            let bytes = FileManager.default.contents(atPath: dir.appendingPathComponent(name).path)
            XCTAssertNil(bytes?.range(of: Data("SECRETWORD".utf8)), name)
        }
        refused("28000", sealed, nil)
        refused("28P01", sealed, other)
        let again = try Database.open(sealed, encryptionKey: key)
        let session = try again.connect()
        XCTAssertEqual(try session.query("SELECT v FROM t").rows[0][0], "SECRETWORD")
        session.close()
        try again.close()
        try Database.open(plain).close()
        refused("55000", plain, key)
    }

    /// The app's own directory (Application Support), as an app opens it.
    func testOpenNamed() throws {
        let name = "nucleus-test-\(UUID().uuidString)"
        let db = try Database.open(named: name)
        defer {
            try? db.close()
            try? FileManager.default.removeItem(atPath: db.path)
        }
        XCTAssertTrue(db.path.hasSuffix(name))
        XCTAssertEqual(try db.connect().query("SELECT 1 + 1").rows[0][0].intValue, 2)
    }
}
