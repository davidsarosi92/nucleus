// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The Swift driver against a running nucleus server (NUCLEUS_HOST,
// NUCLEUS_PORT; scripts/driver-tests.sh starts one).  Without
// NUCLEUS_PORT the tests are skipped.

import Foundation
import Nucleus
import XCTest

final class NucleusTests: XCTestCase {
    func connect(database: String = "nucleus") throws -> Connection {
        let env = ProcessInfo.processInfo.environment
        guard let port = env["NUCLEUS_PORT"].flatMap(UInt16.init) else {
            throw XCTSkip("no server: NUCLEUS_PORT is not set")
        }
        return try Connection.connect(host: env["NUCLEUS_HOST"] ?? "127.0.0.1", port: port, database: database)
    }

    /// Another database of the server (from 0.5.0): entered by its name.
    func testAnotherDatabase() throws {
        let here = try connect(), shop = table()
        do {
            try here.query("CREATE DATABASE \(shop)")
        } catch let e as NucleusError where e.code == "42601" {
            throw XCTSkip("a server from before 0.5.0 has one database")
        }
        defer { _ = try? here.query("DROP DATABASE \(shop) WITH (FORCE)") }
        let there = try connect(database: shop)
        XCTAssertEqual(try there.query("SELECT current_database()").rows[0][0], .text(shop))
        try there.query("CREATE TABLE sold (name TEXT)")
        try there.query("INSERT INTO sold VALUES ('Tihany')")
        assertFails("42P01") { try here.query("SELECT * FROM sold") }
        XCTAssertEqual(try here.query("SELECT name FROM \(shop).public.sold").rows[0][0], .text("Tihany"))
    }

    func testTypesBothWays() throws { try Conformance.typesBothWays(connect()) }
    func testCoreTypes() throws { try Conformance.coreTypes(connect()) }
    func testUuid() throws { try Conformance.uuid(connect()) }
    func testVectors() throws { try Conformance.vectors(connect()) }
    func testJson() throws { try Conformance.json(connect()) }
    func testErrors() throws { try Conformance.errors(connect()) }
    func testTransactions() throws { try Conformance.transactions(connect()) }
    func testDocuments() throws { try Conformance.documents(connect()) }
    func testStreams() throws { try Conformance.streams(connect()) }
    func testQueues() throws { try Conformance.queues(connect()) }
    func testLiveQueries() throws { try Conformance.liveQueries(connect()) }
    func testCursors() throws { try Conformance.cursors(connect()) }
    func testCopyAndPipelines() throws { try Conformance.copyAndPipelines(connect()) }

    func testEncryptedColumns() throws { try Conformance.encryptedColumns(connect()) }

    /// The format's vectors, shared by every driver (NUCLEUS_VECTORS).
    func testEncryptedColumnVectors() throws {
        guard let path = ProcessInfo.processInfo.environment["NUCLEUS_VECTORS"] else {
            throw XCTSkip("NUCLEUS_VECTORS is not set")
        }
        func unhex(_ s: Substring) -> [UInt8] {
            s == "-" ? [] : stride(from: 0, to: s.count, by: 2).map {
                UInt8(s.dropFirst($0).prefix(2), radix: 16)!
            }
        }
        func hex(_ d: Data) -> String { d.map { String(format: "%02x", $0) }.joined() }
        var master: [UInt8] = []
        var cases = 0
        for line in try String(contentsOfFile: path, encoding: .utf8).split(separator: "\n") where !line.hasPrefix("#") {
            let f = line.split(separator: " ", omittingEmptySubsequences: false)
            if f[0] == "master" {
                master = unhex(f[1])
                continue
            }
            let value: ColumnKey.Plain = f[1] == "bytes" ? .bytes(Data(unhex(f[2])))
                : f[1] == "text" ? .text(String(decoding: unhex(f[2]), as: UTF8.self)) : .int(Int64(f[2])!)
            let key = ColumnKey(master: master, name: String(f[0]))
            XCTAssertEqual(hex(try key.encrypt(value, nonce: unhex(f[3]))), String(f[4]))
            XCTAssertEqual(hex(key.blindIndex(value)), String(f[5]))
            XCTAssertEqual(try key.decrypt(Data(unhex(f[4]))), value)
            cases += 1
        }
        XCTAssertEqual(cases, 11)
    }

    /// A subject's key its user holds (the k message, protocol 8).
    func testSubjectKey() throws {
        let admin = try connect(), other = try connect()
        let t = table(), who = t + "-who"
        let secret = (0..<32).map { UInt8($0) }
        try admin.query("CREATE TABLE \(t) (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)")
        try admin.query("ALTER TABLE \(t) SET SUBJECT (owner)")
        try admin.query("INSERT INTO \(t) VALUES (1, $1, 'held')", [.text(who)])
        try admin.holdSubjectKey(who, secret: secret)
        assertFails("28000") { try other.query("SELECT body FROM \(t)") }
        assertFails("28000") { try other.presentSubjectKey(who, secret: [UInt8](repeating: 1, count: 32)) }
        try other.presentSubjectKey(who, secret: secret)
        XCTAssertEqual(try other.query("SELECT body FROM \(t)").rows[0][0], .text("held"))
    }

    /// A server before protocol 17 (`scripts/driver-tests.sh` says so).
    static let noCancel = ProcessInfo.processInfo.environment["NUCLEUS_NO_CANCEL"] != nil

    /// A running statement cancelled, and that one alone.
    func testCancel() throws {
        try XCTSkipIf(Self.noCancel, "the server does not know cancellation")
        let db = try connect()
        let token = try XCTUnwrap(db.cancelToken())
        let done = expectation(description: "cancelled")
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) {
            XCTAssertEqual(try? token.cancel(), true)
            done.fulfill()
        }
        assertFails("57014") {
            try db.query("SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b "
                + "WHERE a.a + b.b = -1")
        }
        wait(for: [done], timeout: 10)
        try db.query("SELECT 1")
        XCTAssertFalse(try token.cancel())
        try db.query("SELECT 1")
    }

    #if canImport(Network)
    /// TLS by the system's library: the certificate checked, the login
    /// bound to the session, several servers, a cancellation, a client's
    /// own certificate (scripts/driver-tests.sh makes them).
    func testTLS() throws {
        let env = ProcessInfo.processInfo.environment
        guard let caFile = env["NUCLEUS_TLS_CA"], let port = env["NUCLEUS_PORT"].flatMap(UInt16.init) else {
            throw XCTSkip("no TLS server: NUCLEUS_TLS_CA is not set")
        }
        let ca = try String(contentsOfFile: caFile, encoding: .utf8)
        for host in ["localhost", "127.0.0.1"] {
            let db = try Connection.connect(host: host, port: port, tls: TLS(ca: ca))
            XCTAssertEqual(try db.query("SELECT 'over tls'").rows[0][0], .text("over tls"))
        }
        let db = try Connection.connect(host: "localhost", port: port, tls: TLS(ca: ca))
        // More than a record, both ways, and a pipeline.
        let long = String(repeating: "árvíztűrő ", count: 200_000)
        XCTAssertEqual(try db.query("SELECT $1::text", [.text(long)]).rows[0][0], .text(long))
        XCTAssertEqual(try db.query("SELECT count(*) FROM (SELECT g FROM generate_series(1, 200000) g) x").rows[0][0],
                       .int(200_000))
        XCTAssertEqual(try db.query("SELECT g FROM generate_series(1, 200000) g").rows.count, 200_000)

        // The CA is not the system's; the certificate unchecked works; a
        // name it does not hold is refused; so is a file with none in it.
        assertFails("") { try Connection.connect(host: "localhost", port: port, tls: TLS()) }
        _ = try Connection.connect(host: "localhost", port: port, tls: TLS(verify: false))
        assertFails("") { try Connection.connect(host: "foo.localhost", port: port, tls: TLS(ca: ca)) } // (RFC 6761)
        assertFails("") { try Connection.connect(host: "localhost", port: port, tls: TLS(ca: "no certificate")) }
        // The password is still asked for, and nobody listens on port 1.
        assertFails("28P01") {
            try Connection.connect(host: "localhost", port: port, password: "wrong", tls: TLS(ca: ca))
        }
        assertFails("08001") { try Connection.connect(host: "127.0.0.1", port: 1, tls: TLS(ca: ca)) }

        // The next server when the first does not answer.
        let cluster = try Connection.connect(host: "127.0.0.1", port: 1, hosts: "localhost:\(port)", target: "any",
                                             tls: TLS(ca: ca))
        XCTAssertEqual(try cluster.query("SELECT 1").rows.count, 1)

        // A cancellation goes over TLS too, and stops that statement alone.
        if Self.noCancel { return }
        let token = try XCTUnwrap(db.cancelToken())
        let done = expectation(description: "cancelled")
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) {
            XCTAssertEqual(try? token.cancel(), true)
            done.fulfill()
        }
        assertFails("57014") {
            try db.query("SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b "
                + "WHERE a.a + b.b = -1")
        }
        wait(for: [done], timeout: 10)
        try db.query("SELECT 1")
        XCTAssertFalse(try token.cancel())

        // A directory checks this role's password: sent itself, over TLS.
        if let user = env["NUCLEUS_LDAP_USER"], let password = env["NUCLEUS_LDAP_PASSWORD"] {
            let ldap = try Connection.connect(host: "localhost", port: port, user: user, password: password,
                                              tls: TLS(ca: ca))
            XCTAssertEqual(try ldap.query("SELECT current_user").rows[0][0], .text(user))
            assertFails("28000") {
                try Connection.connect(host: "127.0.0.1", port: port, user: user, password: password)
            }
        }
        // The user's certificate instead of a password.
        if let file = env["NUCLEUS_TLS_P12"] {
            let identity = try TLS.identity(pkcs12: Data(contentsOf: URL(fileURLWithPath: file)), password: "nucleus")
            let mine = try Connection.connect(host: "localhost", port: port, password: "wrong",
                                              tls: TLS(ca: ca, identity: identity))
            XCTAssertEqual(try mine.query("SELECT current_user").rows[0][0], .text("nucleus"))
        }
    }
    #endif

    func testPassword() throws {
        _ = try connect()
        let env = ProcessInfo.processInfo.environment
        XCTAssertThrowsError(try Connection.connect(host: env["NUCLEUS_HOST"] ?? "127.0.0.1",
                                                    port: UInt16(env["NUCLEUS_PORT"]!)!, password: "wrong")) {
            XCTAssertEqual(($0 as? NucleusError)?.code, "28P01")
        }
    }
}
