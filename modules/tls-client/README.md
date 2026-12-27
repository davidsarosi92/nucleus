# nucleus-tls-client

> **New in 0.4.4.** TLS for the Rust client in a crate of its own, under
> MIT as the client is; `nucleus-tls` keeps the server's side and
> re-exports `ClientTls` from here.

TLS for [nucleus](https://github.com/davidsarosi92/nucleus)'s Rust client
(`nucleus-client`), over [rustls](https://github.com/rustls/rustls).  A
program reaching a nucleus server over TLS needs this crate alone: none of
the database's code (AGPL-3.0-only) comes with it.

```rust
use std::sync::Arc;
use nucleus_tls_client::ClientTls;

let tls = ClientTls::with_ca_file("ca.pem".as_ref())?               // one's own CA
    .with_client_certificate_files("client.pem".as_ref(), "client.key".as_ref())?;  // optional
let db = nucleus_client::Client::connect(nucleus_client::Config {
    host: "db.example.com".into(),
    tls: Some(Arc::new(tls)),
    ..Default::default()
})?;
```

- `ClientTls::new()` checks the server's certificate against Mozilla's
  root certificates, and that it names the host connected to;
  `with_ca_pem` / `with_ca_file` against a CA of one's own;
  `without_verification()` encrypts but checks nothing (anyone can pose
  as the server — for tests).
- `with_client_certificate` / `_files` show the server a certificate
  (mutual TLS): a server that accepts its CA logs its common name in
  without a password.
- The session is bound to the server's certificate for SCRAM
  (SCRAM-SHA-256-PLUS, RFC 5929's `tls-server-end-point`).

TLS 1.2 and 1.3, rustls's safe defaults, AWS-LC's cryptography (no OpenSSL;
a C compiler for the target): keys agreed on by X25519MLKEM768, safe from a
quantum computer too, with whoever has it.  An application using it:
`examples/axum`.

> **Changed in 0.5.0.** Post-quantum key agreement; the cryptography was ring's.

## Licence

MIT — see [LICENSE](LICENSE).
