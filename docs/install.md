<!-- SPDX-License-Identifier: MIT -->

# Installing nettray

## Requirements

- Linux with a kernel ≥ 5.6 (WireGuard netlink)
- **Wi-Fi:** [`iwd`](https://wireless.wiki.kernel.org/en/users/documentation/iwd)
  running — nettray is an iwd client, not a wpa_supplicant one
- **Wired:** `systemd-networkd` running (nettray reads link state from
  `org.freedesktop.network1` and flips `IFF_UP` via rtnetlink)
- **DNS:** `systemd-resolved` is assumed; nettray never touches
  `resolv.conf`. The captive portal check resolves its host through it.
- **CA certificates:** a network's captive portal API is asked over HTTPS,
  trusting the system's CA store (`ca-certificates`, present on any normal
  Arch install). Without it, only the HTTP check runs.
- **Tray:** a desktop with a StatusNotifierItem host (KDE Plasma, GNOME +
  AppIndicator extension, ironbar's tray module, …)
- **Captive portals:** the tray opens sign-in pages with `xdg-open`
- **VPN:** OpenVPN profiles additionally need the `openvpn` binary;
  WireGuard needs only the kernel module
- **Wi-Fi addressing:** iwd handles L2 only (scan/auth/associate) — by
  default it runs **no DHCP client**. Addressing must come from networkd
  (recommended, see below) or iwd's own `EnableNetworkConfiguration=true`.
  Without either, Wi-Fi ends up IPv6-only (kernel SLAAC works, no IPv4
  lease is ever requested).

## Arch Linux (AUR)

Install `nettray` from the AUR (build files live in `packaging/aur/`):

```bash
paru -S nettray
sudo systemctl enable --now nettray-daemon.service
```

The package installs `nettray` in `/usr/bin`, the daemon and tray binaries
in `/usr/lib/nettray` (run them as `nettray --daemon` and `nettray --tray`),
the systemd unit, a tray autostart entry in `/etc/xdg/autostart`, and a
commented default `/etc/nettray/config.toml`.

## From source

```bash
git clone https://github.com/dodys/nettray
cd nettray
libexec=/usr/lib/nettray   # e.g. /usr/libexec/nettray on Fedora
group=wheel                # your distribution's admin group: sudo on Debian/Ubuntu
NETTRAY_LIBEXEC_DIR=$libexec cargo build --locked --release --workspace

sudo install -Dm755 target/release/nettray /usr/bin/nettray
sudo install -Dm755 target/release/nettray-daemon "$libexec/nettray-daemon"
sudo install -Dm755 target/release/nettray-tray "$libexec/nettray-tray"
sed -e "s|@LIBEXEC_DIR@|$libexec|" -e "s|@GROUP@|$group|" \
  packaging/systemd/nettray-daemon.service |
  sudo install -Dm644 /dev/stdin /usr/lib/systemd/system/nettray-daemon.service
sudo install -Dm644 packaging/xdg/nettray-tray.desktop \
  /etc/xdg/autostart/nettray-tray.desktop
sudo install -Dm644 packaging/config.toml /etc/nettray/config.toml

sudo systemctl enable --now nettray-daemon.service
```

## Socket permissions

The daemon listens on `/run/nettray/nettray.sock` with mode `0660`, owned
by root and the group set in the unit's `Group=` (chosen when the unit is
installed: `wheel` in the Arch package). Socket permissions are the
**only** authentication boundary — anything that can connect to the socket
can control networking.

- Desktop user in that group: nothing to do.
- Otherwise add the user to it, or override the ownership/mode in a
  systemd drop-in (`systemctl edit nettray-daemon`).

The unit also sandboxes the daemon (and openvpn, which runs as its
child): it keeps only the capabilities it needs, sees `/home` as empty,
and can write only under `/run/nettray` and `/var/lib/nettray`. A config
named by `NETTRAY_CONFIG` must therefore live outside `/home`.
`systemd-analyze security nettray-daemon` shows the result.

## Wi-Fi addressing (required)

iwd does L2 only by default — **someone must run DHCPv4 for wlan**. The
recommended setup (matching nettray's model: networkd addresses, resolved
resolves) is a `.network` file:

```ini
# /etc/systemd/network/20-wlan.network
[Match]
Type=wlan

[Network]
DHCP=yes
IgnoreCarrierLoss=3s
```

```bash
sudo systemctl restart systemd-networkd
```

`Type=wlan` matches any Wi-Fi interface; `IgnoreCarrierLoss=3s` keeps the
lease stable across iwd's roaming. Do **not** also set iwd's
`EnableNetworkConfiguration=true` — the two would fight over the interface.

## Running the tray

The tray runs in your desktop session. The package's autostart entry
(`/etc/xdg/autostart/nettray-tray.desktop`) starts it at login in desktops
that run XDG autostart entries, such as GNOME and KDE. Compositors that do
not run them, such as Hyprland started without uwsm, sway or river, need
the tray in their own startup config (e.g. Hyprland's
`exec-once = nettray --tray`). To start it by hand:

```bash
nettray --tray &
```

To turn the autostart off for one user, copy the entry to
`~/.config/autostart/` and add `Hidden=true`.

It connects to the daemon, subscribes to state events, and reconnects with
backoff if the daemon restarts. Without a daemon it shows an offline menu.

## Configuration

`/etc/nettray/config.toml` (override with `NETTRAY_CONFIG`):

```toml
[prefer_wired]
# Wi-Fi disconnects (after a 2s debounce) when a wired link stays routable;
# Wi-Fi autoconnects again when the wired link goes away.
enabled = true

[wired]
# Optional exact allowlist. Empty auto-detects physical wired interfaces;
# nonempty lists may intentionally include virtual ones.
interfaces = []

[portal]
# After a Wi-Fi connection, ask the captive portal API the network
# announces (RFC 8910/8908), if any. Otherwise, or if the API fails, fetch
# check_url through the Wi-Fi interface: expected_status means no captive
# portal, anything else means one. The default asks Mozilla's server, as
# Firefox does; set enabled = false to send nothing, or point check_url at
# your own plain-http server.
enabled = true
check_url = "http://firefox-portal-detection.com/generate_204"
expected_status = 204

[wireguard]
config_dir = "/etc/wireguard"

[openvpn]
config_dir = "/etc/openvpn/client"
```

## VPN profiles

- **WireGuard:** wg-quick-style files at `/etc/wireguard/<name>.conf` — the same files `wg-quick` uses; profiles are shared, not copied
  (`PrivateKey`, `Address`, `[Peer]` with `AllowedIPs`/`Endpoint`, …). The
  profile name becomes the interface name (sanitized, ≤ 15 chars). `DNS=`
  lines are applied like wg-quick's, through systemd-resolved: the
  nameservers and any search domains are set on the tunnel's link, and with
  nameservers only, every DNS query goes through the tunnel. A `DNS=` line
  without a nameserver is ignored.
- **OpenVPN:** standard client configs at `/etc/openvpn/client/<name>.conf`.
  Auth-user-pass profiles: `nettray vpn up <name> --auth-stdin` prompts for
  username (echoed) and password (hidden) and answers the daemon's
  management-socket handshake. Credentials live in daemon memory for that
  attempt only. Under the unit's sandbox a profile's `user`/`group` options
  work, but `chroot` does not, and openvpn cannot write files (`log`,
  `status`, …) outside `/run/nettray`; its output is already kept in a
  `.log` file per profile under `/run/nettray/openvpn/`.
- **Same name for both kinds:** a WireGuard and an OpenVPN profile may share
  a name. Both are listed, labelled with their kind, and the CLI needs
  `--kind wireguard` or `--kind openvpn` to tell them apart.

## Upgrades

`sudo pkill nettray-daemon` **before** replacing the binaries, then start the
new daemon. The old process keeps serving the socket file if you skip this,
and you end up with two daemons and confusing mixed state.

## Troubleshooting

- **Tray shows nothing:** check for an SNI host; check the tray log
  (`RUST_LOG=debug nettray --tray`).
- **Daemon unreachable:** `systemctl status nettray-daemon`, socket
  permissions (`ls -l /run/nettray/nettray.sock`), stale instances
  (`pgrep nettray-daemon`).
- **Wi-Fi never connects:** `iwctl` works but nettray doesn't → check the
  user can read the socket; check `journalctl -u nettray-daemon`.
- **Wired shows nothing:** networkd not running, or the interface is a
  virtual/bridge type that nettray filters by default (use
  `[wired].interfaces` to allowlist it).
