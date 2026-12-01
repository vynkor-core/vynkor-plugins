# wifi plugin

Lets the agent see and switch Wi-Fi through **NetworkManager** over D-Bus:
"which networks are around", "connect to Home", "turn Wi-Fi off".

NetworkManager keeps the credentials. The plugin never receives, stores or
returns a passphrase:
- `wifi_connect` activates a profile NM already has, or joins an
  **open/OWE** network directly.
- A secured network that has no saved profile fails with
  `ERR_WIFI_NEEDS_SECRET`. Add it once in your desktop's network settings,
  or with `nmcli --ask device wifi connect <ssid>`.
- `wifi_known` lists saved profiles from `GetSettings`, which never
  includes secrets.

## Actions

| Action | Risk | |
|---|---|---|
| `wifi_status` | low | radio (software and rfkill switch), interface, state, SSID, signal |
| `wifi_scan` | low | `{rescan?}`: one entry per SSID, strongest first, with `known` and `in_use` |
| `wifi_known` | low | saved profiles, most recently used first |
| `wifi_connect` | medium | `{ssid}`: newest saved profile, or an open network; waits up to 25 s for NM to report the link |
| `wifi_disconnect` | high, confirmation | can cut off remote access to the machine |
| `wifi_forget` | high, confirmation | `{ssid}`: deletes every profile for it |
| `wifi_radio` | high, confirmation | `{state: on/off/toggle}`; refuses when the rfkill switch is off |

Errors: `ERR_WIFI_BAD_PARAMS`, `ERR_WIFI_NOT_FOUND`, `ERR_WIFI_NO_DEVICE`,
`ERR_WIFI_NEEDS_SECRET`, `ERR_WIFI_BACKEND` (NM's message).

## Configuration

| Env | Default | |
|---|---|---|
| `WIFI_PLUGIN_INTERFACE` | first Wi-Fi device | pin one, e.g. `wlan0` |

The plugin declares `PERMISSION_WIFI` (protocol 1.8, enum 20), which needs
a kernel built against vynkor-wire with protocol 1.8. Older kernels reject
the registration. It talks to the system bus through the shared
`vynkor-dbus-connect`, so it also connects under `sandbox: true`.
NetworkManager's polkit rules decide what the user's session is allowed to
change.
