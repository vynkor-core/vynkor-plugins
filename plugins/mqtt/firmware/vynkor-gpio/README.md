# vynkor-gpio firmware

MicroPython firmware that speaks VDP over MQTT (`vynkor/{id}/capabilities`,
`/command`, `/response`, `/status`, `/telemetry`). Earlier firmware ran on
ESP8266 (ESP-12E, MicroPython 1.27). Version 0.4.0 was checked with host
stubs and Mosquitto and built for ESP8266. ESP8266 and ESP32 hardware
checks for this version remain open. Use the
[conformance suite](../../../../docs/mqtt/vdp-v1/CONFORMANCE.md)
to verify a board over MQTT.

Version 0.4.2 adds `toggle_property` for configured writable digital GPIO.
Repeating the same command ID replays its result.

Version 0.4.1 automatically declares the
[temperature and humidity profiles](../../../../docs/mqtt/vdp-v1/PROFILES.md)
for DHT sensors, using the configured sensor name as the prefix.

Version 0.4.0 also advertises a [VDP descriptor](../../../../docs/mqtt/PROTOCOL.md)
from its configured pins and sensors. `get_property` and `set_property`
work with those names. Digital I/O is boolean, PWM and ADC use integers,
and sensor values declare their units. Configure PWM pins with
`"mode":"pwm"` before writing a duty cycle. For migration steps, see
the protocol specification. The ESP8266 example limits its descriptor to 4 KiB.

## Command delivery

- Firmware subscribes to commands at QoS 1 and announces itself online
  after the broker grants that subscription. Replies use QoS 1 and wait
  for PUBACK. Telemetry, retained online status and the retained Last
  Will use QoS 0.
- Commands require `v: 1` and a unique `msg_id`.
  The last eight command IDs and bounded replies are kept in RAM across
  broker reconnects. Repeating one of those IDs replays its result
  without dispatching again. Retained command replays are ignored.
- If a reply has no PUBACK, the firmware keeps it for the next connection.
  A replay of an unusually large reply returns a duplicate notice when
  the original reply exceeded the cache limit. The deduplication window
  ends on reboot or when an ID is evicted. A retry with a new ID is a new
  command.

## Pins and sensors

Added at runtime with `config_set` and kept in `overrides.json`; no reflash:

```json
{"pins": {"btn": {"pin": 4, "mode": "in", "pull": "up", "active_low": true},
          "light": {"pin": 0, "mode": "adc"},
          "old": null},
 "sensors": {"room": {"driver": "dht22", "pin": 5}}}
```

| mode | | |
|---|---|---|
| `out` | digital output | boolean property |
| `pwm` | duty 0..1023 | integer property |
| `in` | debounced input (`debounce_ms`, default 30) | change → telemetry stream `input` |
| `adc` | `read_u16` (ESP8266: pin 0 = A0 only) | read-only integer property |

Drivers: `dht11`, `dht22`, `ds18b20` (read without blocking the loop;
telemetry stream `sensors`, read-only properties). GPIO 6–11 (flash) are
refused, and a GPIO can be claimed once.

## Watchdogs

- Hardware: `machine.WDT`, ~2.2 s on ESP8266, cannot be stopped. Every wait
  feeds it (`Agent.nap`, the broker acknowledgement loops); TCP connect
  times out at 1.5 s.
  `mqtt.host` must be an IP: `getaddrinfo` blocks without feeding it.
- Connectivity: no MQTT for `offline_reset_s` (default 600) → reboot; every
  3rd failed Wi-Fi join restarts the radio.

**Maintenance:** `boot.py` waits 3 s before starting the app. Ctrl-C in that
window gives a REPL with the watchdog off. Opening the serial port resets
the board, so keep sending Ctrl-C right after opening it (plain `mpremote`
is too early and fails with "could not enter raw repl").

## Build, test, upload

```sh
python3 -m unittest discover -s tests          # host tests, stubs in stubs/
mpy-cross -march=xtensa -o app.mpy app.py      # mpy-cross 1.27.x
mpy-cross -march=xtensa -o mqtt.mpy mqtt.py
# upload app.mpy, mqtt.mpy, boot.py; config.json (Wi-Fi/MQTT secrets) lives
# only on the device, see config.example.json
```
