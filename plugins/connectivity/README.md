# connectivity plugin

Wi-Fi through **NetworkManager** and Bluetooth through **BlueZ**, both over
the system D-Bus: "which networks are around", "connect to Home", "connect
my headphones", "turn Bluetooth off".

It replaces the separate `wifi` and `bluetooth` plugins (never released).
Action names are unchanged (`wifi_*`, `bt_*`); only the env names moved
under `CONNECTIVITY_PLUGIN_*`.

The two backends start independently. With no NetworkManager, the `bt_*`
actions still work and `wifi_*` fail with the reason; the same the other way
round.

## Summary

| Action | Risk | |
|---|---|---|
| `connectivity_status` | low | `{wifi, bluetooth}`: `wifi_status` and `bt_status` in one call; a side whose backend is missing is `{error}` |

## Wi-Fi

NetworkManager keeps the credentials. The plugin never receives, stores or
returns a passphrase:
- `wifi_connect` activates a profile NM already has, or joins an
  **open/OWE** network directly.
- A secured network that has no saved profile fails with
  `ERR_WIFI_NEEDS_SECRET`. Add it once in your desktop's network settings,
  or with `nmcli --ask device wifi connect <ssid>`.
- `wifi_known` lists saved profiles from `GetSettings`, which never
  includes secrets.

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

## Bluetooth

| Action | Risk | |
|---|---|---|
| `bt_status` | low | adapter powered/discovering, paired count, connected devices |
| `bt_devices` | low | `{paired_only?=true, connected_only?}`: address, name, kind, paired/trusted/connected, battery (Battery1), RSSI |
| `bt_scan` | low | `{seconds? 1..30 = 8}`: discovery, then the unpaired devices, strongest first |
| `bt_connect` / `bt_disconnect` | medium | `{device}`: no-op when already in that state |
| `bt_pair` | high, confirmation | pair and trust; devices that need a PIN or passkey need a desktop pairing agent (BlueZ's default agent from your applet) |
| `bt_forget` | high, confirmation | `RemoveDevice`: unpair and forget |
| `bt_power` | medium | `{state: on/off/toggle}` |

`device` is an address (`AA:BB:CC:DD:EE:FF`) or a name. A name matches
exactly first, then as a substring. If a name matches several devices, the
call fails with `ERR_BT_AMBIGUOUS` and the error lists their addresses.

Mutations re-read the device after a short settle, so the reply shows the
state BlueZ actually reached.

Errors: `ERR_BT_BAD_PARAMS`, `ERR_BT_NOT_FOUND`, `ERR_BT_AMBIGUOUS`,
`ERR_BT_NO_ADAPTER`, `ERR_BT_BACKEND` (BlueZ's message, e.g.
`org.bluez.Error.AuthenticationFailed`).

## Configuration

| Env | Default | |
|---|---|---|
| `CONNECTIVITY_PLUGIN_WIFI_INTERFACE` | first Wi-Fi device | pin one, e.g. `wlan0` |
| `CONNECTIVITY_PLUGIN_BT_ADAPTER` | first adapter | e.g. `hci1` |

The plugin declares `PERMISSION_WIFI` and `PERMISSION_BLUETOOTH` (protocol
1.8, enums 20 and 21), so it needs kernel 0.1.4 or newer. It talks to the
system bus through the shared `vynkor-dbus-connect`, so it also connects
under `sandbox: true`. NetworkManager's polkit rules decide what the user's
session may change.

## macOS

Wi-Fi uses `networksetup` and CoreWLAN, Bluetooth uses `system_profiler` and
IOBluetooth.

- macOS hides network names from programs without the Location permission, so
  names can be missing from a scan.
- Bluetooth needs the Bluetooth permission for connecting and for the radio.
- Searching for and pairing new Bluetooth devices is done in System Settings.
