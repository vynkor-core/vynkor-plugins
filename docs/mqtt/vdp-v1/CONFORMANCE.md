# VDP JSON 1 compatibility check

The [vdp-conformance.py script](../../../scripts/vdp-conformance.py) checks a
firmware or a controller over MQTT 3.1.1. Install Python 3.10+ and `uv`. After each
stage the script prints `PASS`, `SKIP` or `FAIL`. An error ends the run with a
non-zero code. `SKIP` means that no properties or scenario were given for that
check.

## Checking a firmware

Connect the firmware to a test broker and wait until the device has published the
retained messages `capabilities` and `status`. Run from the repository root. For a
first run the device ID is enough.

```sh
uv run --script scripts/vdp-conformance.py --host 127.0.0.1 --port 1883 \
  firmware my-device
```

For a full check, name properties that are really declared. Here `led` is a safe
test output whose initial value is `false`, and `room.temperature` is an available
temperature reading.

```sh
uv run --script scripts/vdp-conformance.py --host 127.0.0.1 --port 1883 --timeout 30 \
  firmware my-device \
  --require-profile vdp.temperature.1@room \
  --read led \
  --read-only-property room.temperature \
  --write-property led --write-value true \
  --telemetry-property room.temperature \
  --observe-reconnect 60
```

- `--require-profile ID@PREFIX` requires a particular profile. Several may be
  given. The script checks the required properties, commands and units of all
  declared known profiles against the [common catalog](PROFILES.md).
- `--read` and `--telemetry-property` may be repeated. Raise `--timeout` if the
  telemetry interval is longer than the wait.
- `--write-property` changes the value for a while and sends values known to be
  wrong. Use an isolated bench and an output that is fit for such a check. The
  script reads the initial value and tries to restore it even after an error.
  `--read-only-property` checks that a write is refused, by sending the sensor's
  current value.
- `--toggle-property led` checks the atomic toggle of a boolean property. Use a
  test output. The script restores the initial value and checks that a repeat of
  the same `msg_id` did not change it.
- `--observe-reconnect 60` gives up to 60 seconds for each stage. Disconnect the
  device when prompted. After `OFFLINE`, connect it again. The script checks the new
  descriptor before `online: true` and repeats discovery with a separate MQTT
  client.
- For MQTT with a password pass `--username` and set `VDP_TEST_PASSWORD` in the
  environment. For TLS use `--tls` or `--ca-file` before the `firmware` subcommand.
  For mTLS add `--client-cert` and `--client-key` from the
  [protected setup](PROVISIONING.md).

For third-party firmware the kit checks the format of the retained description,
types, limits, correlation of responses, QoS, the refusal of an unknown or
inaccessible property, writing and repeating a message, the value at the JSON
Pointer, and repeated discovery. The scenarios use the test properties given at
launch.

### A repeatable bench without a board

Start a local broker, then the reference firmware with emulated GPIO and DHT. It
declares the properties `led` and `room.temperature`.

```sh
python3 -B plugins/mqtt/firmware/vynkor-gpio/tests/live_device.py --port 1884
```

Repeat the full check above with the ID `vdp-reference` and port `1884`. For the
reconnect scenario stop the process with Ctrl-C when prompted and run the same
command after the `OFFLINE` signal. For the Last Will, end the emulator without a
normal disconnect.

## Checking the Vynkor controller

Start a separate local MQTT broker, for example `mosquitto -p 1884` in another
terminal. Have a build of the Vynkor kernel ready. The script takes the executable
from `VYN_BIN` or `~/.local/bin/vyn`.

```sh
uv run --script scripts/vdp-conformance.py --port 1884 controller
```

This mode starts a temporary kernel with the MQTT plugin and connects an
independent device built on Paho, which publishes its catalog before the controller
starts. It checks late discovery, that a response with a foreign `msg_id` is
ignored, that wrong writes are refused before they are sent to the broker, the
commands of the cover profile, a response timeout, telemetry history, that the last
correct description is kept, and that the catalog is removed by an empty retained
message. The temporary kernel and the retained records of the test device are
removed after the run.

The bench checks behavior on the wire. For a release, also run it on the target
ESP8266 and ESP32 and check how they work through a long network outage.
