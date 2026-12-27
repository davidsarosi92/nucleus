# nucleus-announce

A [nucleus](https://github.com/davidsarosi92/nucleus) server found on the
local network, when its administrator asks for it (`nucleus server
--announce`): DNS-SD ([RFC 6763](https://www.rfc-editor.org/rfc/rfc6763))
over multicast DNS ([RFC 6762](https://www.rfc-editor.org/rfc/rfc6762)),
what Bonjour and Avahi speak.

```rust
let heard = nucleus_announce::announce(&listening, Box::new(|| said()))?;
// …
heard.stop(); // says goodbye
```

What anyone on the network is told: that a nucleus server is at this
address and port, the protocol versions it speaks, whether it speaks TLS,
and its release where the server says it.  Not the machine's name, nor
anything of its databases, roles or cluster; the name it goes by is random,
another at each start.

- Service `_nucleus._tcp.local`; TXT `protocol=1-18`, `tls=1` or `tls=0`,
  `release=…`.
- IPv4 multicast on the interface listened on (listening everywhere: the
  system's own choice for multicast).  Routers do not pass it on, nor do
  containers' networks.
- Questions from public addresses are not answered.

Seen from a Mac: `dns-sd -B _nucleus._tcp`; from Linux: `avahi-browse -r
_nucleus._tcp`.

Its place in nucleus: `DOCS.md` §9.  License: AGPL-3.0-only.
