# bluetooth plugin

Bluetooth devices through **BlueZ** over the system D-Bus: "connect my
headphones", "what's paired", "find the new speaker".

## Actions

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
| `BLUETOOTH_PLUGIN_ADAPTER` | first adapter | e.g. `hci1` |

The plugin declares `PERMISSION_BLUETOOTH` (protocol 1.8, enum 21), so it
needs a kernel built against vynkor-wire with protocol 1.8. It uses the
system bus through `vynkor-dbus-connect`, which works under
`sandbox: true`.
