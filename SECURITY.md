<!-- SPDX-License-Identifier: MIT -->

# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub:
[Report a vulnerability](https://github.com/dodys/nettray/security/advisories/new)
(the **Security** tab → **Report a vulnerability**). Do not open a public
issue for them.

Include the nettray version, how to reproduce the problem, and what an
attacker gains. nettray is maintained by one person in their spare time;
reports are answered as soon as possible, and fixes are released and
credited once they are ready, unless you ask not to be named.

## Supported versions

Only the latest release gets security fixes.

## What is in scope

The daemon runs as root and owns every network backend, so these matter
most:

- **The socket boundary.** Anyone who can connect to
  `/run/nettray/nettray.sock` may control the network; access is limited by
  the socket's owner and group. A way for any other local user to make the
  daemon act, or to read what it answers, is a vulnerability.
- **Requests from socket clients.** Malformed or hostile requests making
  the daemon crash, hang, run commands, or touch files or interfaces it
  should not (for example, wired toggling outside the tracked interfaces,
  or VPN profiles outside the configured directories).
- **Secrets.** Wi-Fi passphrases and VPN credentials must never be
  written to disk, logged, or passed on a command line.
- **Captive portals.** A network must not be able to make the tray open
  anything but an http or https page, or pass it to a shell. The daemon
  must not accept a captive portal API answer over a connection whose
  certificate does not match the announced host.

Out of scope: members of the socket's group controlling the network (that
is the intended access), and problems in iwd, systemd-networkd,
systemd-resolved, WireGuard or OpenVPN themselves; report those upstream.
