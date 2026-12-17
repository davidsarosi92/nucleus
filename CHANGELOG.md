# Changelog — nucleus

The server, the CLI (`nucleus`, `ncsql`), the Rust crates (the Rust
driver, `nucleus-client`, among them) and the embedded library share one
version (`Cargo.toml`, PLAN.md D15).  The modules keep their own
(`modules/*/CHANGELOG.md`), and so do the drivers
(`drivers/*/CHANGELOG.md`).  Which versions work together, and each
format's and the protocol's version: `docs/compatibility.md`; each
release's notes list what changed in them (`scripts/compat.py release`).

## Unreleased

## 0.1.1 — 2026-12-17 (preview)

- Windows: the programs and the embedded library carry the C runtime
  (`+crt-static`), so nothing need be installed beside them.  0.1.0's
  were built against the Visual C++ runtime's DLL (VCRUNTIME140.dll),
  which a fresh Windows does not have: its `.msi` failed there, the
  service unable to start.  Packaging now refuses a Windows program or
  library that imports that runtime.

## 0.1.0 — 2026-12-16 (preview)

- The first release: what `DOCS.md` describes.
