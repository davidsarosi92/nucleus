// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// TLS by the system's own library (Network framework): nothing to link,
// TLS 1.3 or 1.2.  The C driver asks for a transport (nc_config.dial) for
// each connection it makes — the first, each of a cluster's, one made
// anew after a failover, a cancellation's — and Dialer opens it.

import CNucleus
import Foundation
#if canImport(Network)
import CryptoKit
import Network
import Security
#endif

/// How a connection is encrypted.  `TLS()` checks the server's certificate
/// against the CAs the system trusts, and that it names the host.
///
/// On Apple's systems; elsewhere (Linux) connecting with it throws.
public struct TLS: @unchecked Sendable {
    /// The CAs to trust instead of the system's: certificates in PEM text,
    /// one or more.
    public var ca: String?
    /// false: encrypted, the certificate not checked — anyone on the way
    /// can pose as the server.  For trying things out.
    public var verify: Bool

    #if canImport(Network)
    /// A certificate of the client's own (with its key), shown to a server
    /// that asks: one naming the user logs it in without a password, if the
    /// server accepts its CA.
    public var identity: SecIdentity?

    public init(ca: String? = nil, verify: Bool = true, identity: SecIdentity? = nil) {
        self.ca = ca
        self.verify = verify
        self.identity = identity
    }

    /// The identity in a PKCS #12 file's bytes (`.p12`, `.pfx`).  It stays
    /// in memory from macOS 15; an older macOS puts it in the user's
    /// keychain (iOS never does).
    public static func identity(pkcs12: Data, password: String) throws -> SecIdentity {
        var options: [CFString: Any] = [kSecImportExportPassphrase: password]
        #if os(macOS)
        if #available(macOS 15.0, *) { options[kSecImportToMemoryOnly] = true }
        #endif
        var items: CFArray?
        let status = SecPKCS12Import(pkcs12 as CFData, options as CFDictionary, &items)
        guard status == errSecSuccess, let first = (items as? [[CFString: Any]])?.first,
              let found = first[kSecImportItemIdentity]
        else {
            let why = SecCopyErrorMessageString(status, nil) as String? ?? "status \(status)"
            throw NucleusError(message: "TLS: cannot read the PKCS #12 identity: \(why)")
        }
        return found as! SecIdentity // (the key's documented type)
    }
    #else
    public init(ca: String? = nil, verify: Bool = true) {
        self.ca = ca
        self.verify = verify
    }
    #endif
}

/// Fills a C driver error.
func fill(_ err: UnsafeMutablePointer<nc_error>?, code: String = "", _ message: String) {
    guard let err else { return }
    func put<T>(_ s: String, _ field: inout T) {
        withUnsafeMutableBytes(of: &field) { to in
            // (Cut between characters, NUL-ended.)
            var bytes = Array(s.utf8.prefix(to.count - 1))
            while !bytes.isEmpty, String(validatingUTF8: bytes.map { CChar(bitPattern: $0) } + [0]) == nil {
                bytes.removeLast()
            }
            to.copyBytes(from: bytes + [0])
        }
    }
    err.pointee = nc_error()
    put(code, &err.pointee.code)
    put(message, &err.pointee.message)
}

#if canImport(Network)

/// Opens the C driver's transports over TLS.  Held by the connection and
/// its cancellation tokens.
final class Dialer: @unchecked Sendable {
    private let identity: SecIdentity?
    private let verify: Bool
    private let anchors: [SecCertificate]?

    init(_ tls: TLS) throws {
        identity = tls.identity
        verify = tls.verify
        anchors = try tls.ca.map { pem in
            let certificates = Dialer.certificates(pem)
            guard !certificates.isEmpty else { throw NucleusError(message: "TLS: no certificate in ca (PEM text)") }
            return certificates
        }
    }

    /// Sets `cfg` to open its transports here; `self` must outlive what is
    /// made with it.
    func use(in cfg: inout nc_config) {
        cfg.dial_context = Unmanaged.passUnretained(self).toOpaque()
        cfg.dial = { context, host, port, address, out, err in
            let dialer = Unmanaged<Dialer>.fromOpaque(context!).takeUnretainedValue()
            return dialer.dial(host: String(cString: host!), port: port, address: address.map { String(cString: $0) },
                               out!, err)
        }
    }

    private static func certificates(_ pem: String) -> [SecCertificate] {
        pem.components(separatedBy: "-----BEGIN CERTIFICATE-----").dropFirst().compactMap { part in
            guard let end = part.range(of: "-----END CERTIFICATE-----"),
                  let der = Data(base64Encoded: String(part[..<end.lowerBound]), options: .ignoreUnknownCharacters)
            else { return nil }
            return SecCertificateCreateWithData(nil, der as CFData)
        }
    }

    /// What the handshake's check saw.
    private final class Seen: @unchecked Sendable {
        let lock = NSLock()
        var leaf: SecCertificate?
        var refused: String?
    }

    private func dial(host: String, port: UInt16, address: String?, _ out: UnsafeMutablePointer<nc_dialed>,
                      _ err: UnsafeMutablePointer<nc_error>?) -> Int32
    {
        if host.hasPrefix("/") {
            fill(err, "TLS is not offered on a Unix socket")
            return -1
        }
        let seen = Seen()
        let options = NWProtocolTLS.Options()
        let sec = options.securityProtocolOptions
        sec_protocol_options_set_min_tls_protocol_version(sec, .TLSv12)
        let isAddress = IPv4Address(host) != nil || IPv6Address(host) != nil
        if !isAddress { sec_protocol_options_set_tls_server_name(sec, host) }
        if let identity, let mine = sec_identity_create(identity) {
            sec_protocol_options_set_local_identity(sec, mine)
        }
        let (verify, anchors) = (self.verify, self.anchors)
        sec_protocol_options_set_verify_block(sec, { _, trust, done in
            let trust = sec_trust_copy_ref(trust).takeRetainedValue()
            var refused: String?
            if verify {
                SecTrustSetPolicies(trust, SecPolicyCreateSSL(true, host as CFString))
                if let anchors {
                    SecTrustSetAnchorCertificates(trust, anchors as CFArray)
                    SecTrustSetAnchorCertificatesOnly(trust, true)
                }
                var error: CFError?
                if !SecTrustEvaluateWithError(trust, &error) {
                    refused = error.map { ($0 as Error).localizedDescription } ?? "the certificate is not trusted"
                }
            }
            seen.lock.lock()
            seen.leaf = (SecTrustCopyCertificateChain(trust) as? [SecCertificate])?.first
            seen.refused = refused
            seen.lock.unlock()
            done(refused == nil)
        }, DispatchQueue.global(qos: .userInitiated))

        let tcp = NWProtocolTCP.Options()
        tcp.noDelay = true
        tcp.connectionTimeout = address == nil ? 30 : 10
        // A cancellation goes where its connection went, not to the name's
        // next address.
        let to = address.flatMap { $0.isEmpty ? nil : $0 } ?? host
        let connection = NWConnection(host: NWEndpoint.Host(to), port: NWEndpoint.Port(rawValue: port)!,
                                      using: NWParameters(tls: options, tcp: tcp))
        let stream = Stream(connection, timeout: address == nil ? nil : 10)
        if let failed = stream.start(within: address == nil ? 30 : 10) {
            seen.lock.lock()
            defer { seen.lock.unlock() }
            if let refused = seen.refused {
                fill(err, "TLS: \(refused)")
            } else {
                fill(err, code: "08001", "cannot connect to \(host):\(port) over TLS: \(failed)")
            }
            return -1
        }
        seen.lock.lock()
        let leaf = seen.leaf
        seen.lock.unlock()

        out.pointee.secure = 1
        if let leaf, let binding = Dialer.endPoint(SecCertificateCopyData(leaf) as Data), binding.count <= 64 {
            withUnsafeMutableBytes(of: &out.pointee.binding) { $0.copyBytes(from: binding) }
            out.pointee.binding_len = UInt32(binding.count)
        }
        if case let .hostPort(reached, _)? = connection.currentPath?.remoteEndpoint {
            let text = Array("\(reached)".utf8)
            if text.count < 64 {
                withUnsafeMutableBytes(of: &out.pointee.address) { $0.copyBytes(from: text + [0]) }
            }
        }
        out.pointee.io.context = Unmanaged.passRetained(stream).toOpaque()
        out.pointee.io.send = { context, p, n in
            Unmanaged<Stream>.fromOpaque(context!).takeUnretainedValue().send(Data(bytes: p!, count: n)) ? 0 : -1
        }
        out.pointee.io.recv = { context, p, n in
            Unmanaged<Stream>.fromOpaque(context!).takeUnretainedValue().receive(into: p!, n)
        }
        out.pointee.io.close = { context in
            Unmanaged<Stream>.fromOpaque(context!).takeRetainedValue().close()
        }
        return 0
    }

    /// The certificate's tls-server-end-point value (RFC 5929): hashed by
    /// its signature's hash, SHA-256 for MD5 and SHA-1; nil for a signature
    /// with no hash of its own (RSA-PSS, Ed25519: the login is not bound,
    /// as in the C driver).
    static func endPoint(_ der: Data) -> Data? {
        let b = [UInt8](der)
        // A DER element at i: its tag, where its content starts and ends.
        func element(_ i: Int) -> (tag: UInt8, start: Int, end: Int)? {
            guard i + 1 < b.count else { return nil }
            var length = Int(b[i + 1]), start = i + 2
            if length >= 0x80 {
                let n = length & 0x7f
                guard n > 0, n <= 4, start + n <= b.count else { return nil }
                length = b[start..<start + n].reduce(0) { $0 << 8 | Int($1) }
                start += n
            }
            return start + length <= b.count ? (b[i], start, start + length) : nil
        }
        // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm
        // SEQUENCE { algorithm OBJECT IDENTIFIER, … }, … }
        guard let certificate = element(0), certificate.tag == 0x30,
              let body = element(certificate.start), let algorithm = element(body.end), algorithm.tag == 0x30,
              let oid = element(algorithm.start), oid.tag == 0x06
        else { return nil }
        let rsa: [UInt8] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01]
        let ecdsa: [UInt8] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04]
        switch Array(b[oid.start..<oid.end]) {
        case rsa + [4], rsa + [5], rsa + [11], ecdsa + [1], ecdsa + [3, 2]: return Data(SHA256.hash(data: der))
        case rsa + [12], ecdsa + [3, 3]: return Data(SHA384.hash(data: der))
        case rsa + [13], ecdsa + [3, 4]: return Data(SHA512.hash(data: der))
        default: return nil
        }
    }
}

/// An NWConnection as the C driver uses a socket: one thread at a time,
/// each call waiting for its answer.
private final class Stream: @unchecked Sendable {
    private let connection: NWConnection
    private let queue = DispatchQueue(label: "nucleus.tls", qos: .userInitiated)
    private let timeout: Double?

    init(_ connection: NWConnection, timeout: Double?) {
        self.connection = connection
        self.timeout = timeout
    }

    /// One answer from the connection's queue to the waiting thread.
    private final class Answer<T>: @unchecked Sendable {
        private let ready = DispatchSemaphore(value: 0)
        private let lock = NSLock()
        private var value: T?

        func give(_ v: T) {
            lock.lock()
            let first = value == nil
            if first { value = v }
            lock.unlock()
            if first { ready.signal() }
        }

        func wait(_ seconds: Double?) -> T? {
            if let seconds {
                if ready.wait(timeout: .now() + seconds) == .timedOut { return nil }
            } else {
                ready.wait()
            }
            lock.lock()
            defer { lock.unlock() }
            return value
        }
    }

    /// Connects and shakes hands: nil, or why it failed.
    func start(within seconds: Double) -> String? {
        let answer = Answer<String?>()
        connection.stateUpdateHandler = { state in
            switch state {
            case .ready: answer.give(nil)
            case let .failed(error): answer.give(error.localizedDescription)
            // No way there now (refused, no network): an error, as a
            // socket's connect, not a wait for the network to come.
            case let .waiting(error): answer.give(error.localizedDescription)
            case .cancelled: answer.give("closed")
            default: break
            }
        }
        connection.start(queue: queue)
        let why: String? = answer.wait(seconds) ?? .some("no answer within \(Int(seconds)) s")
        if why != nil { close() }
        return why
    }

    func send(_ data: Data) -> Bool {
        let answer = Answer<Bool>()
        connection.send(content: data, completion: .contentProcessed { answer.give($0 == nil) })
        return answer.wait(timeout) ?? false
    }

    /// At least one byte, up to n: the count, or -1 once it has ended.
    func receive(into p: UnsafeMutableRawPointer, _ n: Int) -> Int {
        let answer = Answer<Data>()
        connection.receive(minimumIncompleteLength: 1, maximumLength: n) { data, _, _, _ in
            answer.give(data ?? Data())
        }
        guard let data = answer.wait(timeout), !data.isEmpty else { return -1 }
        data.copyBytes(to: p.assumingMemoryBound(to: UInt8.self), count: data.count)
        return data.count
    }

    func close() {
        connection.stateUpdateHandler = nil
        connection.cancel()
    }
}

#endif
