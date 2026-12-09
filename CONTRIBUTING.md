# Contributing

## Checks

Run these before sending a change; CI runs the same set with the toolchain
pinned in `rust-toolchain.toml`:

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

## Tests

- Unit and integration tests must not need root, rfkill hardware, iwd, a
  running networkd or any VPN. Use the existing seams: `RfkillOps` fakes and
  temporary state paths for airplane mode, and the fake backends in
  `crates/nettray-daemon/src/integration_tests.rs` for daemon behaviour.
- Test-only constructors and hooks are `#[cfg(test)]`; nothing used only by
  tests ships in the release binaries.
- Anything that needs real hardware goes in
  [`docs/live-testing.md`](docs/live-testing.md): run the sections for the
  features you touched, and add steps for new features.

## Architecture rules

- The tray and the CLI never talk to iwd, networkd, netlink, rfkill or VPN
  tools directly. Every backend lives in the daemon; clients only speak the
  IPC protocol.
- Clients reach the daemon through the shared client in
  `crates/nettray-core/src/client.rs` (socket lookup, timeouts, version and
  request-ID checks, daemon errors). Do not open the socket or check
  responses by hand in the CLI or the tray.
- The IPC contract is documented in [`docs/ipc.md`](docs/ipc.md). Keep it in
  sync with `crates/nettray-core/src/ipc.rs` and the daemon's request
  dispatch whenever a method, parameter, error code or state field changes.

## Commits

- Each commit touches one crate and its subject is prefixed with it:
  `core:`, `daemon:`, `cli:` or `tray:`. Documentation, packaging and CI use
  `docs:`, `packaging:` and `ci:`.
- Changes to the root `Cargo.toml` / `Cargo.lock` go in their own `build:`
  commit, right after the code that needs them.
- Explain the why in the commit body for anything that is not obvious from
  the diff.
