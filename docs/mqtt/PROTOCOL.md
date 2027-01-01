# Vynkor Device Protocol 1

**Status: open draft specification.** With this contract a third-party firmware
can declare what it is able to do and work with a Vynkor controller without a
driver written for that device model. MQTT is the transport. VDP defines
identity, the property model, commands and telemetry.

In the main part, "must" marks a compatibility requirement. The [historical
Protobuf draft](PROTOBUF_DRAFT.md) is kept separately.

## Transport and connection

The **VDP JSON 1 over MQTT 3.1.1** profile uses UTF-8 and the topics below.
Identifiers are 1–64 ASCII characters from `A–Z a–z 0–9 _ - .`. A dot separates
non-empty segments. The device identifier is assigned by the operator or the
manufacturer. Within one broker it is stable and unique.

| Topic | Sender | QoS | Retain |
|---|---|---|---|
| `vynkor/{device_id}/capabilities` | device | 1 | yes |
| `vynkor/{device_id}/status` | device, including the MQTT Last Will | 0 or 1 | yes |
| `vynkor/{device_id}/command` | controller | 1 | no |
| `vynkor/{device_id}/response` | device | 1 | no |
| `vynkor/{device_id}/telemetry` | device | 0 or 1 | no |

After connecting, the device subscribes to its own `command` and waits for
SUBACK. It then publishes its description and a `status` with `online: true`.
The Last Will carries `{"v":1,"online":false}`. For a normal disconnect the
device publishes offline first. When its capabilities change, for example when a
sensor is added, the device publishes the full new description. An empty retained
message in `capabilities` removes the description from the catalog. The
controller ignores an invalid description and keeps the last correct one. The
description alone does not prove that the device is online.

Between the broker and the device, set up separate credentials, the right to
publish only to the device's own topics, and the right to subscribe to its own
commands. On an untrusted network use MQTT over TLS and verify the broker. The
basic ESP8266 example is meant for an isolated network. A description of
capabilities grants no write permissions: the controller applies the operator's
policy, and the device checks types and limits before it acts.

For a protected connection use separate client certificates, per-device ACLs and
a check of the broker's name. See
[mTLS setup and rotation](vdp-v1/PROVISIONING.md).

## Capability description

The `capabilities` message contains `v: 1`, `device_id`, a `properties` array and
the optional `commands`, `streams` and `profiles`. `device_id` must match the
topic segment. The description is at most 8 KiB of UTF-8. The controller accepts
up to 64 properties, 32 commands and 16 streams. Names are unique within each
array.

A property has a stable `name`, a `type` and an access mode `access` (`read` or
`read_write`). These types are supported:

| Type | JSON |
|---|---|
| `boolean` | `true` or `false` |
| `integer` | an integer from −(2⁵³−1) to 2⁵³−1 |
| `number` | a finite JSON number |
| `string` | a string of up to 1024 bytes |
| `enum` | a string from the non-empty unique array `choices` (up to 16 strings of 64 bytes) |
| `object`, `array` | a JSON object or array |

A numeric property may declare an inclusive `minimum` and `maximum`. `unit` sets
the unit of measurement, for example `Cel`, `%` or `lx`. `semantic` tells the
purpose, for example `temperature`, `relative_humidity`, `illuminance` or
`fan_speed`. A client shows unknown semantics as an ordinary typed value.

The optional binding `telemetry: {"stream":"sensors","path":"/air/temperature"}`
refers to a declared stream and a JSON Pointer **inside `data`**. The value at the
pointer must match the property's type. If a reading is missing from a particular
message, it is not taken as zero. `commands` lists commands by `name` with an
optional `description` and `input_schema` (a JSON Schema for the `params`
object). The description and the schema are data from the device. Vynkor shows
them to the client, and the firmware validates the parameters of a non-standard
command.

## Common device profiles

The `profiles` field ties the device's functions to standard names of properties
and commands. For example, the light profile sets `power` and `brightness`, and
the cover profile sets `position`, `motion` and the actions `open`, `close`,
`stop`. The [profile rules and catalog](vdp-v1/PROFILES.md) use the same mechanism
of typed properties, commands and telemetry.

## Standard operations

A device that implements generic reading declares `get_property`. For writable
properties it also declares `set_property`. Both operations take `params.name`; a
write also takes `params.value` (at most 2 KiB of JSON). A successful response
returns `data: {"name": "...", "value": ...}` with the actual value, also at most
2 KiB of JSON. For a property that is unknown, not accessible or temporarily
missing, the device returns a non-zero `error_code`. A write with a wrong type or
outside the range does not change the device.

```json
{"v":1,"msg_id":"req-14","command":"set_property","params":{"name":"fan.speed","value":2}}
```

```json
{"v":1,"msg_id":"req-14","error_code":0,"data":{"name":"fan.speed","value":2}}
```

A device with a writable boolean property may declare `toggle_property`. The
command takes only `params.name` and returns `data.name` and the new boolean
`data.value`. The read and the inversion happen on the device in one handler.
Firmware that changes the same state from other threads or handlers serializes
those changes with the `toggle_property` operation. A repeat of the same `msg_id`
returns the cached response. If the result is unknown, the controller reads the
state before it sends a new toggle command.

For actions such as pressing a button, calibrating or running a scene, use a
separate command with its own `name` instead of pretending that it is a permanent
property. Every command available through the Vynkor catalog must be declared in
`capabilities.commands`. The Vynkor controller provides `mqtt_device_info` for the
device description and `mqtt_property_get` / `mqtt_property_set` for typed access.

## Envelopes and delivery

All messages carry `v: 1`. A command carries a non-empty unique `msg_id` of up to
64 characters and an optional `timeout_ms`. The response repeats `msg_id`.
`error_code: 0` means success. A response without a matching identifier does not
confirm the command. It is useful to add `error` to errors and, where available,
`execution_ms`. The controller tells a network timeout from a refusal by the
device.

The controller publishes commands with `retain=false`. The device ignores commands
received with the RETAIN flag set on subscription. A repeated delivery of the same
`msg_id` within the stated deduplication window returns the previous result
without a new action. QoS 1 alone does not rule out repeats. The reference firmware
keeps the last eight IDs in RAM across reconnects, until power-off or reboot. When
the result is unknown, the controller reads the state again before it repeats the
action with a new ID.

`telemetry` contains `stream`, a `data` object and an optional `timestamp` in Unix
seconds. Without `timestamp` the receiver puts its own time of arrival. `uptime_s`
may be added to the message but does not replace Unix time.

## Common result codes

| `error_code` | Meaning |
|---|---|
| 0 | Success. For a long action: the device accepted the command |
| 1 | Damaged or incompatible request envelope |
| 2 | Unknown or unsupported command |
| 3 | Unknown property |
| 4 | Invalid parameters, type or range, or an attempt to write a read-only property |
| 5 | The device got no reading or could not perform the action |
| 6 | Internal error, or the result of an earlier delivery is no longer available to return again |

If no correct `msg_id` can be extracted from a request, the controller cannot
match the response. The controller reports a transport timeout separately. Unknown
non-zero codes count as a refusal by the device. Manufacturer extensions use codes
from 1000.

## Moving from early Vynkor firmware

Update the firmware to `vynkor-gpio 0.4.0` or implement this profile. Commands
require `v: 1` and `msg_id`. Move access rules and automations to `get_property` /
`set_property`. In Home use `property` from the device description. For example, the
digital output `led` reads and accepts a JSON boolean, and a temperature may be
called `room.temperature`. For PWM set the `pwm` mode in the firmware configuration
and declare an integer range. Writing a property keeps its declared type.

## Implementing third-party firmware

1. Implement the MQTT connection and the retained description.
2. Declare only the properties, commands and streams that are really supported.
3. Check a read, a permitted write, the refusal of an incorrect value, a repeated
   command, a reconnect, and a controller that connects late. To run this over MQTT
   use the [compatibility test kit](vdp-v1/CONFORMANCE.md).
4. Check the JSON against the [description schema](vdp-v1/descriptor.schema.json)
   and the [envelope schema](vdp-v1/messages.schema.json), choosing the definition
   in `$defs` by the last topic segment. The
   [example of a third-party device](vdp-v1/examples/room-controller.json) combines
   readings, an adjustable value, an enumeration and a separate command.

Within `v: 1`, compatible new fields may be added, and the receiver ignores unknown
fields. An incompatible change needs a new version. Commands through the catalog
need a correct description. `status` reports availability and device metadata. The
source of the list of properties, commands and streams is `capabilities`. Telemetry
is sent in a single envelope with the fields `stream` and `data` at the top level.

Related standards: [MQTT 3.1.1](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html)
and [JSON Pointer](https://www.rfc-editor.org/rfc/rfc6901).
