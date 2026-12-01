# home plugin

One list of the home's devices: lights, plugs, relays, covers, locks and
sensors. The agent switches them by name, alias or room. Each device is
reached over the transport it speaks:

| `kind` | Transport | How |
|---|---|---|
| `esphome` | Wi-Fi, direct | ESPHome [`web_server`](https://esphome.io/components/web_server) REST: `GET /<domain>/<id>`, `POST /<domain>/<id>/turn_on` … |
| `tasmota` | Wi-Fi, direct | Tasmota HTTP console: `GET /cm?cmnd=Power1 On`, `Dimmer 40` |
| `vdp` | Wi-Fi via MQTT | Vynkor Device Protocol firmware (e.g. `plugins/mqtt/firmware/vynkor-gpio`), through the `mqtt` plugin's `mqtt_device_command` |
| `zigbee2mqtt` | Zigbee | a Zigbee coordinator running Zigbee2MQTT, through the `mqtt` plugin: `mqtt_publish` to `<base>/<friendly_name>/set` or `/get`, state read back from `plugin.mqtt.message` events, with `mqtt_last_message` as fallback (mqtt 0.2.0+) |

Thread/Matter is not supported yet (see Roadmap).

## Actions

| Action | Risk | What it does |
|---|---|---|
| `home_devices` | low | list devices (optionally one `room`) with the commands each takes |
| `home_state` | low | read one device from the device itself |
| `home_set` | medium | `on`/`off`/`toggle` (+ `brightness` 0–100), `open`/`close`/`stop`, `press` |
| `home_set_confirmed` | high, confirmation | same, and also works on sensitive devices |
| `home_status` | low | device file path, load error, count per kind |

`device` matches an id exactly, or a name or alias case-insensitively; a
unique substring also works. Add `room` when names repeat
(`{"device": "light", "room": "kitchen"}`). Ambiguous names return
`ERR_HOME_AMBIGUOUS` with the candidates.

Locks, and every device with `"sensitive": true` (a heater, a garage door,
the kettle), refuse `home_set` with `ERR_HOME_NEEDS_CONFIRMATION`. They only
move through `home_set_confirmed`, which the agent runs only after the user
says yes.

## Device file

JSON, by default at `$VYN_DATA_DIR/home/devices.json` (or
`~/.local/share/vyn/home/devices.json`); `HOME_PLUGIN_DEVICES_FILE`
overrides it. It is read on every call, so edits apply without a restart.
The file decides which hosts the plugin may connect to, so it is refused
unless only its owner can write it (`chmod 600`).

```json
{"devices": [
  {"id": "kitchen_light", "name": "Kitchen light", "room": "kitchen",
   "aliases": ["свет на кухне"], "kind": "esphome",
   "host": "192.168.1.40", "entity": "light/kitchen"},
  {"id": "front_door", "name": "Front door", "kind": "esphome",
   "host": "door.local", "entity": "lock/front"},
  {"id": "heater", "name": "Heater", "room": "bedroom", "kind": "tasmota",
   "host": "192.168.1.51", "relay": 1, "sensitive": true,
   "password_secret": "HOME_PLUGIN_TASMOTA_HEATER"},
  {"id": "desk_led", "name": "Desk LED", "room": "office", "kind": "vdp",
   "device_id": "uesp12e-001", "pin": "led_d1", "dimmable": true},
  {"id": "lamp", "name": "Lamp", "room": "living room", "kind": "zigbee2mqtt",
   "friendly_name": "living/lamp", "dimmable": true}
]}
```

Fields:

- every device: `id` (`[a-z0-9_-]`), `kind`; optional `name` (defaults to
  the id), `room`, `aliases` (up to 16), `sensitive`, `dimmable`.
- `esphome`: `host`, optional `port` (80), `entity` = `<domain>/<object_id>`
  with domain `switch`, `light`, `fan`, `cover`, `lock`, `button`,
  `binary_sensor` or `sensor`. Lights are always dimmable; sensors are
  read-only; locks are always sensitive.
- `tasmota`: `host`, optional `port`, `relay` (1–32, default 1), `user`
  (`admin`) and `password_secret`, the vault entry holding the web password
  (`HOME_PLUGIN_…`; store it with `secret_set`). `dimmable` uses `Dimmer`.
- `vdp`: `device_id` and `pin` as the firmware names them. `mqtt` still
  applies its own `MQTT_PLUGIN_COMMAND_ALLOWLIST`, so allow
  `uesp12e-001:set_pin:led_d1`, `…:toggle_pin:…`, `…:get_pin:…` (and
  `…:set_pwm:…` when dimmable) there.
- `zigbee2mqtt`: `friendly_name`, optional `base_topic` (`zigbee2mqtt`).

## Network

Wi-Fi devices are on the LAN, which `network`'s `http_request` blocks by
design (SSRF guard), so `home` opens its own sockets and needs
`sandbox: false`, like `mqtt` and `email`. To keep that from becoming a
general network client:

- hosts must be private IPs (RFC 1918, link-local, IPv6 ULA) or LAN names
  (`.local`, `.lan`, `.home.arpa`, `.internal`, or a single label);
- every address a name resolves to is checked again right before
  connecting, so DNS can't point a LAN name somewhere else;
- plain HTTP/1.1 only, 5 s timeout, 64 KiB response cap.

Device HTTP is unencrypted. Anyone on the same Wi-Fi can switch an ESPHome
or Tasmota device directly; the plugin doesn't change that.

## Config

```yaml
# ~/.config/vyn/plugins.d/home.yaml
sandbox: false
env:
  HOME_PLUGIN_DEVICES_FILE: /home/me/.local/share/vyn/home/devices.json  # optional
```

`vdp` and `zigbee2mqtt` devices need the `mqtt` plugin running and
connected to the broker. Wi-Fi devices work without it. The kernel gates
`mqtt`'s broker actions on `PERMISSION_NETWORK`, which is why `home`
declares it.

Zigbee state: `home_state` subscribes to `<base>/<friendly_name>`
(`stream: true`), publishes `/get` and waits up to 3 s for a state report
newer than the request; `home_set` reads the report the device sends after
`/set` the same way. The report is taken from the `plugin.mqtt.message`
event `home` subscribes to on start; `mqtt_last_message` is polled as a
fallback (every 600 ms, or 150 ms when no events arrive), so a report
dropped by `mqtt`'s event rate limit is still found. With `mqtt` older
than 0.2.0 the command still goes out and the reply carries a note instead
of the state.

## Errors

`ERR_HOME_BAD_PARAMS`, `ERR_HOME_UNKNOWN_DEVICE`, `ERR_HOME_AMBIGUOUS`,
`ERR_HOME_UNSUPPORTED` (command or brightness the device can't take),
`ERR_HOME_NEEDS_CONFIRMATION`, `ERR_HOME_UNREACHABLE`, `ERR_HOME_AUTH`,
`ERR_HOME_DEVICE`, `ERR_HOME_MQTT`, `ERR_HOME_DEVICES_FILE`,
`ERR_HOME_NOT_CONFIGURED`.

## Roadmap

- ESPHome `web_server` basic auth.
- Thread/Matter through a Matter controller (`python-matter-server`
  WebSocket API) once there is a border router.
- Device events (`plugin.home.*`) so `automations` can react.
