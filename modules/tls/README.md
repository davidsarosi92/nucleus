# nucleus-tls

TLS for [nucleus](https://github.com/davidsarosi92/nucleus), over
[rustls](https://github.com/rustls/rustls): a module, so nucleus's core
carries no TLS library (nucleus PLAN.md §M14.25).

- **`ServerTls`** — a certificate chain and its key (PEM), for
  `nucleus_server::Config::with_tls`.  The front ends offer TLS to clients
  that ask: `ncp` clients by starting a TLS handshake as soon as they are
  connected (nucleus DOCS.md §10), PostgreSQL clients by `SSLRequest`.
  Clients that do not ask still connect in plain text (access rules that
  require TLS are a later step).  `accepting_client_certificates(ca)`
  asks clients for a certificate of that CA (mutual TLS): a verified one's
  subject common name is `TlsInfo::client_name`, and the server logs that
  user in without a password.  `TlsInfo::channel_binding` is the
  certificate's `tls-server-end-point` value (RFC 5929), which binds SCRAM
  to the session (SCRAM-SHA-256-PLUS).
- **`ClientTls`** — for the Rust client (`nucleus_client::Config::tls`),
  re-exported from [`nucleus-tls-client`](../tls-client): a program that
  only reaches a server needs that crate alone, under MIT (this one is
  AGPL-3.0-only, as the server is).

  > **Changed in 0.4.4.** `ClientTls` lives in `nucleus-tls-client`;
  > `nucleus_tls::ClientTls` still names it.

TLS 1.2 and 1.3, rustls's safe defaults, AWS-LC's cryptography (no OpenSSL;
a C compiler for the target): keys agreed on by X25519MLKEM768, safe from a
quantum computer too, with whoever has it.

> **Changed in 0.5.0.** Post-quantum key agreement; the cryptography was ring's.

```rust
use std::sync::Arc;
let tls = nucleus_tls::ServerTls::from_pem_files("cert.pem".as_ref(), "key.pem".as_ref())?;
let config = nucleus_server::Config::default().with_tls(Arc::new(tls));

let client = nucleus_client::Client::connect(nucleus_client::Config {
    host: "db.example.com".into(),
    tls: Some(Arc::new(nucleus_tls::ClientTls::new())),
    ..Default::default()
})?;
```

The nucleus binary includes it: `nucleus server <dir> --tls-cert cert.pem
--tls-key key.pem [--tls-client-ca ca.pem]`, and `ncsql --tls`,
`--tls-ca <file>`, `--tls-no-verify`, `--tls-cert <file> --tls-key
<file>`.

## Built on the public API only

This folder is a module in nucleus's repository, built to leave it: it
depends on nucleus's public API crates (`nucleus-server`,
`nucleus-client`) by version, reads no files outside this folder, and CI
checks both — the boundary check and the detachability test.

## Tests

`tests/tls.rs` — a server with a certificate of a test CA (made with
`rcgen`): a verified client, a client checking the wrong name or the
wrong roots, an unverified one, a plain one, a server without TLS, and
client certificates — of the right CA, naming the user or someone else,
of another CA.

## Licence

AGPL-3.0-only — see [LICENSE](LICENSE) and the repository's [COPYRIGHT](../../COPYRIGHT).
