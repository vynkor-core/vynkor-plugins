# presence plugin

Who is home, based on whether their phones are on the home Wi-Fi. It
publishes `arrived`/`left` events so [`automations`](../automations/) can
act on them (turn the heater off when the last person leaves, the lights on
when someone comes home), and answers "is anyone home?" for the agent.

## Actions

| Action | Risk | What it does |
|---|---|---|
| `presence_status` | low | each person's state (`home`/`away`/`unknown`), since when, last seen per device |
| `presence_check` | low | probe every device now and return the updated state |

## Events

| Event | Payload |
|---|---|
| `plugin.presence.arrived` | `{person, device, ip, at_ms}` |
| `plugin.presence.left` | `{person, last_seen_ms, at_ms}` |
| `plugin.presence.home_occupied` | `{at_ms}`: the first person came home |
| `plugin.presence.home_empty` | `{at_ms}`: the last person left |

Only real changes fire. Right after start each person is `unknown` until a
device answers (then `home`) or `PRESENCE_PLUGIN_AWAY_AFTER_S` passes (then
`away`), so a restart never sends a fake arrival or departure.

## How a phone is detected

No root and no packet capture. Each interval, for each device:

1. **Candidate IPs.** The configured `ip`, the IPs the kernel's neighbour
   table (`ip -j neigh`) maps to the configured `mac`, and the last IP that
   MAC was seen at. When a phone disappears the kernel drops its MAC, and
   the last IP keeps it findable.
2. **TCP probe** to a few ports (62078, 80, 443, 8009), 0.8 s each. A
   completed handshake *or* a refusal means the phone answered.
3. **Neighbour state.** The probe makes the kernel resolve the address
   again. A `REACHABLE` entry means the phone answered ARP/NDP, which phones
   in Wi-Fi power save usually still do.
4. **MAC match.** With a `mac` configured, an IP only counts when the table
   maps it to that MAC, so a DHCP lease handed to another device doesn't
   fake presence.

Phones nap their Wi-Fi, so a person counts as away only after
`PRESENCE_PLUGIN_AWAY_AFTER_S` (default 10 min) without any answer.

## Config

```yaml
# plugins.d/presence.yaml
sandbox: false        # needs the host's network namespace and neighbour table
env:
  - 'PRESENCE_PLUGIN_DEVICES=[{"person":"Ann","name":"phone","mac":"aa:bb:cc:dd:ee:ff"},{"person":"Bob","ip":"192.0.2.22"}]'
```

| Env | Default |
|---|---|
| `PRESENCE_PLUGIN_DEVICES` | none: JSON array, each `{person, name?, mac?, ip?}` (mac and/or ip) |
| `PRESENCE_PLUGIN_INTERVAL_S` | `30` (min 5) |
| `PRESENCE_PLUGIN_AWAY_AFTER_S` | `600` (min 30) |

**MAC addresses.** iOS and Android use a private MAC per Wi-Fi network.
Use the one the phone shows in the settings for *this* network, not the
hardware MAC. A fixed DHCP lease plus `ip` works too.

Permissions: `PERMISSION_NETWORK` (it probes LAN hosts) and
`PERMISSION_EVENT_PUBLISH`. It needs `sandbox: false`: a sandboxed plugin
has its own empty network namespace, with no LAN and no neighbour table.
Needs `ip` from iproute2.

## Roadmap

- Bluetooth presence (paired phone in range through BlueZ) once kernels
  with `PERMISSION_BLUETOOTH` (protocol 1.8) are out.

## macOS

The neighbour table comes from `arp -an`; the rest works as on Linux.
