# nucleus-service

[nucleus](https://github.com/davidsarosi92/nucleus) as a Windows service
(PLAN.md §M14.35 SV3): the server run under the Service Control Manager,
and services installed, queried, started, stopped and removed — what
`nucleus service` and `nucleus server --service` do on Windows.

```rust
nucleus_service::run("nucleus", stop, Box::new(|status| {
    // … serve; status.running() once listening …
    0 // the exit code, if the server returns
}))?;
```

- **`run(name, stop, body)`**: the SCM's dispatcher on this thread; `body`
  on the service's; `stop` called when the SCM asks the service to stop
  or the system shuts down.  `Status::running`, `stopping` and
  `stopped(code)` say where it is: a service that reports itself
  stopped with an error is not restarted (the failure actions are for
  crashes only), so a port taken does not loop.
- **`install(definition)`** creates the service or, installed already,
  changes it: its command line, its account (a virtual account
  `NT SERVICE\<name>` by default — no password, the least rights), its
  start type, its description; restarted after a crash (5 s, 10 s,
  30 s; the count reset after a day).
- **`query`, `start`, `stop`, `uninstall`**.

The SCM's calls need `unsafe`, which nucleus's modules forbid: they go
through the [`windows-service`](https://crates.io/crates/windows-service)
crate (Mullvad's), whose unsafe code is its own.  On other systems every
call answers that there is no Service Control Manager.

License: AGPL-3.0-only.
