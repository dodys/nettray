# Live testing

How to test nettray on real hardware. Unit tests cannot cover rfkill
hardware, iwd, networkd or netlink, so every feature has a manual test plan
here. Each step says what to do and what to expect.

## Setup

```bash
cargo build --release --workspace

# Kill ALL daemon instances first: the manual bind removes the socket file but
# a stale listener keeps serving it, which causes confusing mixed state.
sudo pkill nettray-daemon
sudo NETTRAY_SOCK=/run/nettray/nettray.sock RUST_LOG=info ./target/release/nettray --daemon &

# Let your desktop user reach the root-owned socket:
sudo chgrp wheel /run/nettray/nettray.sock   # if your user is in wheel

RUST_LOG=debug ./target/release/nettray --tray
NETTRAY_SOCK=/run/nettray/nettray.sock ./target/release/nettray state
```

The tray needs a session D-Bus and an SNI host (ironbar, Plasma, GNOME with
AppIndicator).

## Airplane mode

1. `nettray airplane status` matches the WLAN state in `rfkill list`.
2. `airplane on`: every WLAN device is soft-blocked, Bluetooth is untouched,
   and `/var/lib/nettray/state.json` is written.
3. `airplane off`: only the WLAN devices nettray blocked are unblocked.
4. External blocks survive: `rfkill block wlan`, then `airplane on`, then
   `airplane off`. The device is still blocked afterwards (its snapshot
   records `was_blocked_before: true`).
5. Restart the daemon with airplane mode on: the block is re-applied. With
   airplane mode off, the restart changes nothing.
6. The tray's `Airplane mode` lever and the tooltip's `Airplane mode:` line
   follow every change. On hosts that draw SNI overlay icons (KDE Plasma),
   a plane overlay appears on the icon while airplane mode is on, on wired
   and Wi-Fi alike. ironbar does not draw overlays: there the base icon only
   changes because Wi-Fi drops (it shows offline), and on wired it stays
   the Ethernet jack.

## Wired

1. `wired status` lists tracked physical interfaces only: no bridges, bonds
   or TUN/TAP devices.
2. `wired up <iface>` / `wired down <iface>` flip the interface. Running the
   same command twice is a no-op.
3. Loopback and WLAN are rejected with a clear error ("loopback cannot be
   toggled", "<iface> is a WLAN interface, not wired") and nothing changes.
4. The tray's `Wired` lever turns online interfaces off, or brings every
   tracked interface up when all are offline. An interface without carrier
   stays offline after being brought up: `IFF_UP` toggles, carrier decides
   the rest.

## Wi-Fi

1. Connect to an unknown PSK network: the daemon answers
   `credential_required` and the CLI or tray prompts for the passphrase
   without echoing it.
2. Reconnect to a known network: no prompt.
3. In the tray's network list, clicking a network connects; clicking the
   connected one (`✓`) disconnects.
4. Scanning from the submenu works while disconnected.
5. `wifi autoconnect` (CLI only) joins the strongest known network in range.
6. `wifi known` lists the same networks as `iwctl known-networks list`,
   out-of-range ones included. `wifi forget <ssid>` on the connected
   network disconnects it, it leaves `wifi known`, and connecting again
   asks for the passphrase. A name saved twice (say, open and psk) is
   refused with `specify its security`; `--security psk` forgets just that
   one.
7. Restart iwd (`sudo systemctl restart iwd`): the daemon logs `iwd appeared
   on the bus; agent registered`, and connecting to an unknown PSK network
   still prompts for the passphrase.
8. Stop iwd, then start the daemon: it starts, and Wi-Fi shows as radio off.
   Start iwd: the Wi-Fi state and networks appear without restarting the
   daemon.

### Radio power

1. `nettray wifi power off`: `state` shows `wifi_powered: false`, the
   network list empties and the tray's scan item is disabled.
2. `wifi power on`: the radio comes back without using `iwctl`.
3. `wifi power on` while already on is a no-op.
4. While the radio is off, scan and connect fail with
   `Error: Internal error: wifi radio is powered off`.

## Tray icon

1. The first icon after start is already correct: the tray fetches the state
   before registering with the SNI host.
2. The icon updates live on connect and disconnect, without opening the menu.
3. The icon name is an absolute PNG path under `~/.cache/nettray/icons`.
4. No state shows a question-mark fallback icon: check wired, wireless,
   offline, airplane mode, a VPN up, and daemon unreachable.
5. With a wired interface online, the icon stays wired whatever Wi-Fi does
   (power on, scan, connect).
6. Start the tray before the bar: quit the bar, run
   `RUST_LOG=info nettray --tray`, then start the bar again. The tray logs
   `no system tray host available yet` and keeps running; once the bar is
   up it logs `registered with the system tray host` and the icon appears.
   The same happens when the bar is restarted while the tray runs.
7. Bring a VPN up (`vpn up <name>` or its tray lever): a lock appears in the
   bottom-right corner of the wired or Wi-Fi icon, and the tooltip lists the
   profile under `VPN:`. Bring it down: the lock goes away and the tooltip
   says `VPN: off`. With Wi-Fi and wired both down, the icon is the offline
   one, without a lock, even while a VPN is up.
8. On Wi-Fi, the lit arcs follow the signal bars shown in the menu: move away
   from the access point and the icon drops from three arcs to fewer. A Wi-Fi
   scan does not change the number of lit arcs.
9. The icons are readable at the bar's size on a dark and a light theme, and
   their edges are smooth, not jagged.
10. After installing a version that renamed or dropped icons, restart the
    tray: `~/.cache/nettray/icons/*/apps` holds only the icons the tray
    uses. If the bar still shows an old picture, restart the bar once: it
    keeps the image it loaded for a path even after the file changes.

## Daemon responsiveness

1. During a long operation (a `wifi scan`, or `vpn up` on an OpenVPN
   profile still handshaking), `nettray state` and the tray's other
   controls keep answering.
2. Stop networkd (`sudo systemctl stop systemd-networkd`): `nettray
   state` still answers, with the last known wired state, and the daemon
   logs `wired refresh failed`.

## Daemon reconnect

1. Kill the daemon: within a second the tray shows the offline icon and
   disables its controls.
2. Start the daemon again: the tray resubscribes on its own (backoff from 1s
   up to 10s).

## WireGuard

Prerequisite: a wg-quick profile at `/etc/wireguard/<name>.conf` (or set
`[wireguard].config_dir`), then restart the daemon and the tray.

1. `vpn status` lists the profile as down.
2. `vpn up <name>`: the interface appears (`ip a show <name>`), peers and
   routes are configured, and the tray lever flips to `On ──●`.
3. `vpn up` twice: the second call is a no-op.
4. `vpn down <name>`: the interface and its endpoint routes are removed.
5. In the tray's `VPN` submenu, clicking the profile lever brings it up or
   down, and the lever follows state changes made from the CLI.
6. A profile with `AllowedIPs = 0.0.0.0/0` gets policy routing (fwmark
   51820) and the default route goes through the tunnel.
7. An invalid profile (bad key, missing `PrivateKey`) fails with a readable
   `invalid_params` error and leaves no half-created interface.
8. A profile with `DNS=` is applied through systemd-resolved:
   `resolvectl query <host>` resolves through the tunnel's link.
9. Restart the daemon with a tunnel up: `vpn status` still shows it up.
10. Split tunnel (`AllowedIPs` not covering the endpoint): the endpoint
    stays reachable.

## Prefer wired

1. With Wi-Fi connected, bring a wired link up (`wired up <iface>` or plug a
   cable in). About 2s later the daemon logs `prefer_wired: wired link is
   routable; disconnecting wifi` and Wi-Fi disconnects.
2. Reconnect Wi-Fi by hand while wired stays up: the policy does not
   disconnect it again.
3. Unplug the cable (or `wired down <iface>`) after a policy disconnect: the
   daemon logs `prefer_wired: wired link went away; reconnecting wifi` and
   Wi-Fi reconnects.
4. A wired flap that ends down within 2s leaves Wi-Fi connected. A flap that
   ends up starts a new wired session, so Wi-Fi disconnects 2s after it
   settles.
5. With Wi-Fi already disconnected, wired coming up and going away does
   nothing to Wi-Fi.
6. With `[prefer_wired] enabled = false` (point `NETTRAY_CONFIG` at such a
   config, outside `/home`: the unit's sandbox hides it), Wi-Fi stays
   connected through all of the above.
7. Every transition shows up as a `state_changed` event, and the tray follows.

## Captive portal

1. Connect to a network without a portal: `nettray state` shows no
   "sign-in required" and the tray has no `Open portal…` item.
2. Fake a portal: set `[portal] expected_status = 200` (point
   `NETTRAY_CONFIG` at such a config, outside `/home`) and restart the
   daemon. Within a few seconds of connecting the daemon logs `captive
   portal on <ssid>: sign in at
   http://firefox-portal-detection.com/generate_204`, `state` says
   `sign-in required` with a `Sign in at:` line, `wifi status` prints the
   page, and the tray's `Open portal…` appears and opens it in the
   browser. On ironbar and on KDE, it appears and disappears without the
   menu's other items moving or misbehaving.
3. Still faked, run `wifi scan`: the portal stays. Disconnect: it goes.
4. A real portal (hotel, café, train): the sign-in page shown is the one the
   portal redirects to. After signing in, the portal clears within about
   10s.
5. A network that announces a captive portal API (`networkctl status
   <wifi>` shows `Captive Portal:`): with `RUST_LOG=debug`, the daemon logs
   `captive portal API <uri>: ApiAnswer { … }` and the verdict follows the
   answer, with the sign-in page from its `user-portal-url`. If the API
   cannot be asked, it logs why and `using the HTTP check`. A network that
   announces `urn:ietf:params:capport:unrestricted` logs `announces it has
   no captive portal` and gets no HTTP check.
6. With `[portal] enabled = false` the daemon logs `captive portal detection
   is turned off` and sends no check requests.

## OpenVPN

Prerequisites:

- A profile at `/etc/openvpn/client/<name>.conf` or `.ovpn` (or set
  `[openvpn].config_dir`), then restart the daemon and the tray.
- Wi-Fi needs L3 addressing (a networkd `.network` file for the wlan
  interface, see the install guide). Without it Wi-Fi is IPv6-only and the
  tunnel's routes point nowhere.

The daemon writes openvpn's output to `/run/nettray/openvpn/<name>.log`.

1. `vpn status` lists the profile as down.
2. Certificate-only profile: `vpn up <name>` connects.
3. Auth profile: `vpn up <name> --auth-stdin` connects (`tun0`, routes,
   `Initialization Sequence Completed` in the log) and the tray lever flips
   to `On ──●`.
4. Auth profile without credentials (`vpn up <name>`): the daemon answers
   `credential_required`; the CLI prompts, and the tray shows a dialog.
5. Credentials never appear in the process arguments: check
   `pgrep -a openvpn`.
6. `vpn down <name>`: openvpn exits and the lever goes back to `Off ○──`.
7. `vpn up` while running returns the current state without prompting;
   `vpn down` while not running is a no-op.
8. Restart the daemon with a tunnel up: the running openvpn process is
   adopted and the lever shows `On ──●`. If a process ignores SIGTERM, the
   log names its pid so it can be killed by hand.
9. A password containing `"` or `\` authenticates. A password containing a
   line break is rejected with `invalid_params` before openvpn starts.

## VPN profiles sharing a name

Prerequisite: a WireGuard and an OpenVPN profile with the same name.

1. `vpn status` lists both, as `VPN <name> (WireGuard)` and
   `VPN <name> (OpenVPN)`, and the tray shows one lever for each.
2. `vpn up <name>` without `--kind` fails and says the name exists as both
   kinds; `vpn up <name> --kind openvpn` brings up the OpenVPN one only.
3. Each tray lever brings up and down only its own profile.

## AUR package

Build the package from a tarball of the local `main`. The PKGBUILD as
shipped downloads the tagged release from GitHub, so building it unchanged
tests that release, not the local commits. Its checksum is the release
tarball's, so a local tarball also needs `--skipchecksums`:

```bash
rm -rf /tmp/nettray-aur && mkdir -p /tmp/nettray-aur && cd /tmp/nettray-aur
cp <repo>/packaging/aur/{PKGBUILD,nettray.install} .
cp <repo>/packaging/config.toml .
version=$(sed -n 's/^pkgver=//p' PKGBUILD)
git -C <repo> archive --format=tar.gz --prefix="nettray-$version/" \
  -o "$PWD/nettray-$version.tar.gz" main
sed -i "s|^source=.*|source=(\"nettray-$version.tar.gz\")|" PKGBUILD
grep '^source=' PKGBUILD    # must name the local tarball, not a URL
makepkg -f --skipchecksums
sudo pacman -U nettray-$version-*.pkg.tar.zst
```

`git archive` reads only the local repository: committed changes are in
the tarball, uncommitted and untracked files are not. To confirm the build
has a given change, look for one of its log messages in the binary before
installing, for example
`strings pkg/nettray/usr/lib/nettray/nettray-daemon | grep -c 'captive portal'`
(0 means the change is missing).

1. `nettray` is in `/usr/bin`, the daemon and tray are in
   `/usr/lib/nettray`, and the systemd unit, the autostart entry,
   `/etc/nettray/config.toml` and the license are installed. The install
   script prints its notes.
2. Installing neither enables nor starts the daemon:
   `systemctl status nettray-daemon` shows it inactive and disabled.
3. Stop any development daemon from the setup above
   (`sudo pkill nettray-daemon`), then
   `sudo systemctl enable --now nettray-daemon.service`. The service is
   active, its `ExecStart` is `/usr/lib/nettray/nettray-daemon`, and
   `nettray daemon status` answers through the socket.
4. `nettray --tray` from a terminal starts the installed tray. Logging in
   to a desktop that runs XDG autostart entries (GNOME, KDE, Hyprland
   through uwsm) starts it too; plain Hyprland does not, and needs
   `exec-once = nettray --tray` instead. Either way, `pgrep -a nettray-tray`
   lists exactly one tray.
5. `sudo systemctl disable --now nettray-daemon.service` stops the daemon,
   then `pacman -R nettray` keeps the edited config as `.pacsave` (`-Rns`
   removes it). `/var/lib/nettray/state.json` is created at runtime and is
   not owned by the package.
