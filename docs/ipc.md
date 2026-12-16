# nettray IPC protocol

Version **1**. This document is the reference for the JSON protocol spoken by
the nettray daemon, tray, and CLI over a Unix domain socket.

- Current `IPC_VERSION`: `1` (constant in `nettray-core/src/ipc.rs`)
- Clients and daemon must agree on the version; mismatches are rejected
  (see [Versioning](#versioning)).

## Transport

- **Socket:** `/run/nettray/nettray.sock`, mode `0660`, owned by root and
  the admin group set in the systemd unit at packaging time (`wheel` on
  Arch, `sudo` on Debian/Ubuntu). Socket permissions are the only authentication boundary —
  there is no polkit and no dedicated group. Production deployments may rely
  on systemd socket ownership/mode instead.
- **Override:** `NETTRAY_SOCK` replaces the default path in both daemon and
  clients.
- **Framing:** one JSON document per line, terminated by `\n`. Serialized
  JSON never contains a raw newline (embedded newlines are escaped), so a
  line is always exactly one message.
- **Size limit:** a frame larger than **64 KiB** (excluding the delimiter)
  is a fatal framing error (see below).
- **Fragmentation and coalescing are valid.** A message may arrive split
  across TCP-style reads, and several messages may arrive in one read;
  implementations must reassemble by scanning for delimiters.
- **Connections are reusable:** a client may send several sequential
  requests on one connection before closing it.

## Message envelope

### Request

```json
{ "v": 1, "id": "uuid", "method": "wifi.connect", "params": { "ssid": "home" } }
```

- `v` — protocol version, must equal `IPC_VERSION`.
- `id` — client-chosen correlation id (UUID recommended). Responses and
  errors echo it verbatim.
- `method` — see [Method reference](#method-reference).
- `params` — object or `null`, method-specific.

### Response

Exactly one of `result` or `error` is present:

```json
{ "v": 1, "id": "uuid", "result": { ... } }
```

```json
{ "v": 1, "id": "uuid", "error": { "code": "invalid_params", "message": "..." } }
```

Clients must reject responses with a mismatched `id` and empty responses.

### Event (push, daemon → client)

```json
{ "v": 1, "event": "state_changed", "data": { "revision": 2, "state": { ... } } }
```

Events share the client's connection. Currently the only event is
`state_changed` (see [Subscriptions](#subscriptions)).

## Error codes

Serialized as `snake_case` strings:

| Code                 | Meaning                                                        |
| -------------------- | -------------------------------------------------------------- |
| `daemon_unreachable` | Could not connect to the daemon socket (client-side)           |
| `version_mismatch`   | Request `v` differs from `IPC_VERSION`                          |
| `method_not_found`   | Unknown method                                                  |
| `invalid_params`     | Missing/malformed parameters, malformed JSON, bad profile data  |
| `credential_required`| Operation needs credentials (unknown PSK Wi-Fi, VPN auth)       |
| `unsupported_security`| Wi-Fi security not supported in v1 (WEP, 802.1X)               |
| `internal_error`     | Backend failure; `message` carries the details                  |

## Connection lifetime rules

1. **Malformed JSON** → `invalid_params` with id `"unknown"`; the connection
   stays open.
2. **Version mismatch** → `version_mismatch` (id from the request if
   parseable, otherwise `"unknown"`); the connection stays open.
3. **Fatal framing errors** — oversized frames and undecodable input that
   corrupts the framing — → `invalid_params` with id `"unknown"`, then the
   daemon closes that connection.

## Subscriptions

`state.subscribe` behaves differently from other methods:

1. The daemon answers with a normal response:
   `{ "result": { "result": "subscribed" } }`.
2. It then immediately sends an initial `state_changed` event carrying the
   current snapshot.
3. From then on the daemon **streams one `state_changed` event for every
   changed snapshot** and no longer accepts requests on that connection.
4. If the client closes or the daemon restarts, the client reconnects and
   re-subscribes (starting again from step 1).

### Revisions

- Snapshots carry a monotonically increasing `revision` starting at `1`.
- The revision increases **only when state actually changes**: publishing an
  unchanged state keeps the current revision and does not wake subscribers.
- Clients should tolerate gaps (revisions jump when unrelated parts change)
  and duplicate-free delivery per connection (the initial event is the
  current snapshot).

## Method reference

All `wifi.*` methods that return a `WifiStatus` also update the shared state
and publish it; the response carries the refreshed status:

```json
{
  "state": { "Connected": { "ssid": "home", "portal": "None", "signal": 90 } },
  "networks": [ { "path": "/net/connman/iwd/0/3/home", "ssid": "home",
                  "security": "Psk", "signal": 90, "known": true, "connected": true } ],
  "powered": true
}
```

| Method            | Params                                                | Result                  | Notes |
| ----------------- | ----------------------------------------------------- | ----------------------- | ----- |
| `daemon.status`   | —                                                     | `{ "status": "running", "version": "…" }` | |
| `state.get`       | —                                                     | `StateSnapshot`         | Refreshes everything, publishes, returns the complete snapshot. A backend that cannot be read keeps its last known section; the request still succeeds |
| `state.subscribe` | —                                                     | `{ "result": "subscribed" }` | Then events; see above |
| `wifi.scan`       | —                                                     | `WifiStatus`            | Waits until the scan completes; errors while the radio is off |
| `wifi.connect`    | `{ "ssid": "…" , "passphrase": "…" }` (passphrase optional) | `WifiStatus`      | Scans if the SSID is not cached. Unknown PSK without passphrase → `credential_required`; WEP/802.1X → `unsupported_security`; known PSK/open needs no passphrase |
| `wifi.disconnect` | —                                                     | `WifiStatus`            | Also disables iwd autoconnect for the device; no-op while radio off |
| `wifi.autoconnect`| —                                                     | `WifiStatus`            | Powers the radio on if needed, scans, joins the strongest known network; idempotent while connected; `no known networks in range` error otherwise |
| `wifi.power`      | `{ "enabled": true \| false }`                        | `WifiStatus`            | iwd radio power; idempotent; off reports `powered: false`, empty networks |
| `wifi.known`      | —                                                     | `Vec<KnownWifiNetwork>` | Every network iwd has saved, in range or not, sorted by name, then security |
| `wifi.forget`     | `{ "ssid": "…", "security": "Open" \| "Psk" \| "8021x" \| "Hotspot" }` (`security` optional) | `WifiStatus` | iwd `KnownNetwork.Forget()`: deletes the saved network and its passphrase, and disconnects it if connected. A name saved with more than one security type without `security`, an unknown name, or an unknown `security` → `invalid_params` |
| `wired.status`    | —                                                     | `WiredState`            | Tracked physical interfaces only |
| `wired.toggle`    | `{ "interface": "eth0", "enabled": true \| false }`   | `{ "result": "ok" }`    | Missing `interface`, or missing or non-boolean `enabled` → `invalid_params`; unknown/non-wired target → operation error |
| `vpn.status`      | —                                                     | `Vec<VpnState>`         | All profiles across backends, sorted by profile name, then kind. A WireGuard and an OpenVPN profile may share a name; both are listed |
| `vpn.up`          | `{ "profile": "…", "kind": "WireGuard" \| "OpenVPN", "username": "…", "password": "…" }` (`kind` optional; credentials optional, OpenVPN only) | `Vec<VpnState>` | A name shared by both kinds without `kind` → `invalid_params`; an unknown `kind` → `invalid_params`. WireGuard: wg-quick profile via netlink. OpenVPN: spawns the process; credentials answer the management auth handshake and are never persisted |
| `vpn.down`        | `{ "profile": "…", "kind": "WireGuard" \| "OpenVPN" }` (`kind` optional) | `Vec<VpnState>` | `kind` rules as for `vpn.up`. WireGuard: removes the interface. OpenVPN: `signal SIGTERM` via management, hard-kill after 5s |
| `airplane.on`     | —                                                     | `{ "result": "ok" }`    | Soft-blocks every WLAN device; per-device snapshot persisted |
| `airplane.off`    | —                                                     | `{ "result": "ok" }`    | Restores only devices from the persisted snapshot |
| `airplane.toggle` | —                                                     | `{ "result": "ok" }`    | |
| `airplane.status` | —                                                     | `AirplaneModeState`     | nettray's requested airplane mode, not raw rfkill state |

## State model

`state.get` / `state_changed` carry `StateSnapshot`:

```json
{
  "revision": 3,
  "state": {
    "wifi": { "Connected": { "ssid": "home", "portal": "None", "signal": 90 } },
    "wifi_networks": [
      { "path": "/net/connman/iwd/0/3/home", "ssid": "home", "security": "Psk",
        "signal": 90, "known": true, "connected": true }
    ],
    "wifi_powered": true,
    "wired": {
      "interfaces": [
        { "index": 2, "name": "eth0", "operational_state": "routable",
          "carrier_state": "carrier", "online_state": "online",
          "administrative_state": "configured", "online": true }
      ]
    },
    "vpns": [ { "Up": { "profile": "office", "kind": "WireGuard" } },
              { "Down": { "profile": "corp", "kind": "OpenVPN" } } ],
    "airplane": "Off"
  }
}
```

Enum serialization notes (serde externally tagged):

- `wifi`: `"Disconnected"`, `"Scanning"`, `"Connecting"`,
  `{ "Connected": { "ssid", "portal", "signal" } }`; `portal` is
  `"None"` or `{ "Captive": { "url": "…" } }`. The daemon finds portals
  itself (the network's captive portal API, or the `[portal]` check, after
  each Wi-Fi connection); `url` is the sign-in page, an http(s) URL of at
  most 2048 characters. Opening it is up to the client; there is no IPC
  method for it.
- `security`: `"Open"`, `"Wep"`, `"Psk"`, `"8021x"`.
- `vpns`: `{ "Down": { "profile", "kind" } }` / `{ "Up": { "profile", "kind" } }`
  with `kind` `"WireGuard"` or `"OpenVPN"`. A profile is identified by
  kind and name together.
- `airplane`: `"Off"` / `{ "On": { "was_blocked_before": bool } }`.
- `KnownWifiNetwork` (`wifi.known`): `{ "name", "security", "hidden",
  "autoconnect", "last_connected" }`. `name` is the SSID, or a Hotspot 2.0
  network's name from its provisioning file; `security` is `"Open"`,
  `"Psk"`, `"8021x"` or `"Hotspot"`; `last_connected` is iwd's ISO 8601
  time, or `null` if never connected.

## Versioning

- Requests with `v != IPC_VERSION` → `version_mismatch`; the connection
  stays open.
- Event `v` values are checked by clients; events with unknown versions are
  ignored.
- The version only bumps when the wire format changes incompatibly; additive
  fields (e.g. `wifi_powered`, the `Down.profile` field) are not automatic
  bumps, but clients should ignore unknown fields.
