<!-- SPDX-License-Identifier: MIT -->

# nettray

A Linux network status system tray — Wi-Fi, wired, VPN, and airplane mode —
built as three small pieces behind one command, `nettray`:

- **The daemon** (`nettray --daemon`, run by systemd as
  `nettray-daemon.service`) — a system service that owns *all* backends:
  iwd (Wi-Fi), systemd-networkd + rtnetlink (wired), WireGuard and OpenVPN
  (VPN), and rfkill (airplane mode).
- **The tray** (`nettray --tray`) — a systray app (StatusNotifierItem) that
  renders the daemon's state and sends actions back.
- **The CLI** (`nettray <command>`) — a scripting-friendly client of the
  same daemon.

Tray and CLI never touch iwd, networkd, netlink, or rfkill directly. They
speak versioned JSON over a Unix socket at `/run/nettray/nettray.sock`
(`0660`, owned by root and the distribution's admin group, `wheel` on
Arch — the socket permissions are the only authentication boundary). The protocol is documented in [`docs/ipc.md`](docs/ipc.md).

```
tray ─┐
      ├─ JSON over UDS ─► daemon ─► iwd / networkd / rtnetlink /
CLI  ─┘                             rfkill / wireguard / openvpn
```

## Features

- **Wi-Fi** — scan, connect (secure prompts, no secrets on the command
  line), autoconnect, radio power, live state and signal strength; list
  and forget saved networks from the CLI.
- **Wired** — per-interface state from networkd, targeted `IFF_UP` toggling
  via rtnetlink; physical interfaces only unless explicitly configured.
- **Prefer wired** — when a wired link stays routable, Wi-Fi disconnects
  (debounced); when the wired link disappears, Wi-Fi autoconnects again.
- **VPN** — WireGuard (wg-quick profiles) and OpenVPN (management-socket
  control) profiles as tray levers and CLI verbs.
- **Captive portals** — after a Wi-Fi connection the daemon asks the
  network's captive portal API when the network announces one (RFC 8908,
  over HTTPS), and otherwise checks for a sign-in page (an HTTP request
  through the Wi-Fi interface); the tray opens the page, the CLI prints it.
- **Airplane mode** — WLAN-only rfkill soft-blocks with per-device
  snapshots, persistence, and daemon-start restore.
- **State events** — revisioned snapshots; clients subscribe and always
  render the daemon's current truth.

## What nettray does *not* do

- **No `.network` files.** nettray never writes networkd configuration. For
  interfaces you manage yourself, set `ActivationPolicy=manual` in your
  `.network` file so networkd keeps its hands off them; nettray only flips
  `IFF_UP` for interfaces you explicitly target.
- **No DNS management.** nettray assumes `systemd-resolved` is doing its
  thing and never touches `resolv.conf`.

## Quick start

```bash
# daemon (root: rfkill, netlink, system D-Bus)
sudo systemctl enable --now nettray-daemon.service

# tray (the package starts it at login; to start it by hand)
nettray --tray &

# cli
nettray state
nettray wifi scan
```

See [`docs/install.md`](docs/install.md) for packages, socket permissions,
and configuration.

## CLI

Output is human-readable by default; `--json` gives scripts the raw daemon
payload.

```console
$ nettray state
Wi-Fi: connected to home ▂▄▆█ (90%)
Wired eth0: online (routable)
VPN office: up
Airplane mode: off

$ nettray wifi scan
▂▄▆█ best  (psk, known)  90%
▂▄▄  guest  (open)        40%

$ nettray wifi known
best  (psk)  last connected 2026-12-16T10:00:00Z
guest  (open)  never connected

$ nettray wifi forget guest
Forgot guest

$ nettray vpn up office
VPN office up
```

Exit codes: `0` ok, `1` operation failed, `2` daemon unreachable, `3` bad
arguments. Credentials are never accepted as command-line arguments:
interactive prompts hide input, and `--passphrase-stdin` /
`--auth-stdin` read from stdin for scripts.

## Tray

A fixed menu (stable item order — some SNI hosts mis-render structural menu
updates): a `Wi-Fi networks` submenu (scan, then the networks with signal
bars: click one to connect, click the connected one, marked ✓, to
disconnect), `Open portal…` (shown only while the Wi-Fi network has a
captive portal; opens its sign-in page with `xdg-open`), a wired lever, a
`VPN` submenu of per-profile levers (shown only when there are profiles),
an airplane mode lever, and quit. The icon follows pure connectivity (wired >
wireless, with the signal level as lit arcs > offline), adds a lock while a
VPN is up, and shows airplane mode as an overlay. The icons are drawn in
code and published as an icon theme, so no system icon theme dependency.

## Configuration

`/etc/nettray/config.toml` (override with `NETTRAY_CONFIG`; a missing file
uses defaults):

```toml
[prefer_wired]
enabled = true

[wired]
interfaces = []        # optional exact allowlist

[portal]
enabled = true
check_url = "http://firefox-portal-detection.com/generate_204"
expected_status = 204

[wireguard]
config_dir = "/etc/nettray/wireguard"

[openvpn]
config_dir = "/etc/nettray/openvpn"
```

## Development

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

CI runs the same three commands with the toolchain pinned in
`rust-toolchain.toml`. Unit and integration tests require no root, rfkill
hardware, iwd, or a running networkd; on-hardware test plans live in
[`docs/live-testing.md`](docs/live-testing.md). See
[`CONTRIBUTING.md`](CONTRIBUTING.md) for the test, IPC and commit conventions.

## License

MIT — see [LICENSE](LICENSE).
