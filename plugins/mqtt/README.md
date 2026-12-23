# MQTT Plugin

MQTT connectivity for Vynkor — talk to ESP devices, Zigbee gateways, and other IoT hardware.

## Overview

The MQTT plugin provides a bridge between Vynkor and IoT devices using the [Vynkor Device Protocol (VDP)](../../docs/mqtt/PROTOCOL.md). It supports:

- **WiFi devices** via MQTT (ESP8266/ESP32, Tasmota, ESPHome, custom firmware)
- **Zigbee devices** via MQTT bridge (Zigbee2MQTT)
- **Thread devices** via MQTT bridge (OpenThread Border Router)

## Actions

### Connection

| Action | Description |
|---|---|
| `mqtt_connect` | Connect to MQTT broker |
| `mqtt_disconnect` | Disconnect from broker |
| `mqtt_status` | Get connection status |

### Messaging

| Action | Description |
|---|---|
| `mqtt_publish` | Publish message to topic |
| `mqtt_subscribe` | Subscribe to topic (R6 streaming) |
| `mqtt_unsubscribe` | Unsubscribe from topic |
| `mqtt_last_message` | Last message seen on one exact subscribed topic (optionally only newer than a time) |

### Devices

| Action | Description |
|---|---|
| `mqtt_device_list` | List discovered devices |
| `mqtt_device_info` | Get device details |
| `mqtt_device_command` | Send an allowlisted command to device (no confirmation) |
| `mqtt_device_command_confirmed` | Send any command to device (asks the user first) |
| `mqtt_device_telemetry` | Get device telemetry |
| `mqtt_ota_update` | Request OTA and report whether the device accepted, rejected or timed out |

## Configuration

Auto-connect at startup (all optional; without `MQTT_PLUGIN_BROKER_HOST`
the plugin waits for an explicit `mqtt_connect`):

| Env | Meaning |
|---|---|
| `MQTT_PLUGIN_BROKER_HOST` | Broker host |
| `MQTT_PLUGIN_BROKER_PORT` | Broker port (default 1883) |
| `MQTT_PLUGIN_USERNAME` | Broker username |
| `MQTT_PLUGIN_PASSWORD` | Broker password — only as a fallback, see below |
| `MQTT_PLUGIN_TLS` | Enable TLS on auto-connect (`true` or `1`) |
| `MQTT_PLUGIN_CA_CERT_PATH` | PEM CA bundle for auto-connect |
| `MQTT_PLUGIN_CLIENT_CERT_PATH` | PEM client certificate chain for mTLS auto-connect |
| `MQTT_PLUGIN_CLIENT_KEY_PATH` | Matching PEM private key for mTLS auto-connect |
| `MQTT_PLUGIN_COMMAND_ALLOWLIST` | Commands `mqtt_device_command` may run unconfirmed |
| `MQTT_PLUGIN_EVENTS_PER_SEC` | Sustained event rate (burst 100); default 20, `0` = no events |
| `MQTT_PLUGIN_STALE_SECS` | Silence before a device is marked offline; default 180, `0` = never |
| `MQTT_PLUGIN_TELEMETRY_RETENTION_DAYS` | VDP telemetry retention on disk; default 7 days, `0` = memory only |

`mqtt_connect` takes the same connection settings per call:

```json
{
  "broker_host": "mqtt.local",
  "broker_port": 8883,
  "username": "user",
  "password_secret": "MQTT_PLUGIN_PASSWORD",
  "tls": true,
  "ca_cert_path": "/path/to/ca.pem",
  "client_cert_path": "/path/to/client.pem",
  "client_key_path": "/path/to/client.key"
}
```

Any cert path turns TLS on; `tls: true` alone trusts the public web PKI.
`client_cert_path` and `client_key_path` (mTLS) go together. The older
nested `"tls": {...}` object still works.

Wrong credentials fail the call. An unreachable broker does not: the call
returns `connected: false` with `last_error`, and the plugin keeps retrying
(also after a broker restart, re-subscribing on reconnect).

**Password.** Auto-connect resolves it vault-first: `secret_get
MQTT_PLUGIN_PASSWORD` from the `secrets` plugin (retried for ~5 s in case
`secrets` registers later), then the env var of the same name. Keep it out
of `plugins.d/mqtt.yaml`:

```sh
printf %s "$PW" | secrets-provision mqtt MQTT_PLUGIN_PASSWORD  # see plugins/secrets
vyn ... plugin restart secrets                                 # drop its cached vault
```

`mqtt_connect` takes the password either as `password` (used as given:
whoever builds the call sees it) or, better, as `password_secret`, the name
of a vault entry starting with `MQTT_PLUGIN_`, read with `secret_get`.

### Command allowlist

The agent's confirmation gate is fixed per action, so device control is
split in two:

- `mqtt_device_command` (risk low, no confirmation) runs only what
  `MQTT_PLUGIN_COMMAND_ALLOWLIST` admits and refuses the rest with
  `not allowed`, before anything is published;
- `mqtt_device_command_confirmed` (risk high) runs any advertised command, after the
  user confirms. `mqtt_publish` is gated the same way, since it can reach
  `vynkor/*/command` directly.

Rules are `device:command[:target]`, comma-separated. `*` matches any
device or command. A target matches a string `params.name`. The
default allows `*:ping,*:get_property`.

```
MQTT_PLUGIN_COMMAND_ALLOWLIST=uesp12e-001:set_property:led_d1,*:get_property,*:ping
```

## Events

With `PERMISSION_EVENT_PUBLISH` the plugin publishes to the kernel bus, so
`automations` and other plugins can react (fire-and-forget, rate-limited;
`mqtt_status` counts sent and dropped events):

| Event | Payload | When |
|---|---|---|
| `plugin.mqtt.device_status` | `{device_id, online, device_type, reason}` | a VDP device goes online/offline: `status` message, first `telemetry` after being offline, or `stale` (silent for `MQTT_PLUGIN_STALE_SECS`) |
| `plugin.mqtt.telemetry` | `{device_id, stream, data, properties, timestamp}` | every VDP telemetry message |
| `plugin.mqtt.capabilities_changed` | `{device_id, available}` | a valid descriptor is discovered, updated or removed |
| `plugin.mqtt.message` | `{topic, subscription, payload, encoding, size}` | a message on a filter subscribed with `stream: true` (default); payloads over 16 KiB carry `truncated: true` instead |

`stream: false` subscriptions emit nothing but still fill the
`mqtt_last_message` cache (last message per topic, 512 topics, 16 KiB
each). That is how `home` reads Zigbee2MQTT state: subscribe to the device
topic, publish `<device>/get`, then ask for the message newer than the
publish time.

## Device registry

VDP devices seen on `vynkor/+/status` and `vynkor/+/telemetry` are saved to
`$VYN_DATA_DIR/devices.json` (0600) and restored on start, offline until
they report again.

## VDP telemetry history

`mqtt_device_telemetry` accepts `device_id`, optional `stream`, inclusive
`since` and `until` in Unix seconds, and `limit`. The newest matching
points are returned in chronological order. `truncated: true` means the
response byte budget omitted older matching points.

The history is saved atomically to `$VYN_DATA_DIR/telemetry.json` every
15 seconds when it changes and is flushed during normal shutdown.
The global budget is 10,000 points or 8 MiB of encoded records, whichever
is reached first. Records over 16 KiB are skipped. Retention uses when
the broker message was received. Recent samples may be lost if the process
terminates before a successful flush. The history covers VDP telemetry;
arbitrary MQTT topics use only the last-message cache.

## Quick Start

### 1. Connect to broker

```json
// mqtt_connect
{
  "broker_host": "mqtt.local",
  "broker_port": 1883,
  "client_id": "vynkor-plugin"
}
```

### 2. Subscribe to device telemetry

```json
// mqtt_subscribe
{
  "topic": "vynkor/+/telemetry",
  "qos": 1,
  "stream": true
}
```

### 3. Send command to device

```json
// mqtt_device_command
{
  "device_id": "esp-kitchen",
  "command": "set_property",
  "params": {"name": "relay", "value": true}
}
```

## Protocol

Uses the [VDP JSON 1 specification](../../docs/mqtt/PROTOCOL.md)
for device communication. A device advertises its typed properties,
commands and telemetry streams on a retained `capabilities` topic.
Discover it with `mqtt_device_list`, inspect the descriptor with
`mqtt_device_info`, and read or update a property with
`mqtt_property_get` and `mqtt_property_set`. Writes require confirmation
and must match the descriptor. For agent use, allow the selected actions
in `AGENT_PLUGIN_ALLOWED_ACTIONS` and grant the agent network permission
for property access. The controller validates declared
[common device profiles](../../docs/mqtt/vdp-v1/PROFILES.md) against the
shared catalog.

Command replies carry `v: 1`, echo `msg_id` and include an integer
result code. `mqtt_device_telemetry` accepts a `property` filter to read
values through the advertised stream and JSON Pointer. An OTA response with `status: "unknown"`
means that the device has not acknowledged the request. Check device state
before retrying.

**Topic structure:**
```
vynkor/{device_id}/telemetry    — sensor data
vynkor/{device_id}/command      — commands to device
vynkor/{device_id}/response     — device responses
vynkor/{device_id}/state        — device state (retained)
vynkor/{device_id}/status       — online/offline (LWT)
vynkor/{device_id}/capabilities — retained device descriptor
```

## Permissions

`PERMISSION_NETWORK`, `PERMISSION_SECRETS` (broker password from the
vault) and `PERMISSION_EVENT_PUBLISH` (events). `mqtt_connect`,
`mqtt_publish`, `mqtt_subscribe`, the device commands and OTA declare
`permission: network`, so the kernel only routes them from callers that
hold `PERMISSION_NETWORK` — and requires this plugin to hold it as well.
The broker connection is the plugin's own socket, so run it with
`sandbox: false` (a sandboxed plugin has no network access).

## Status

Version 0.2.3 registers 15 actions.

## See Also

- [Protocol Specification](../../docs/mqtt/PROTOCOL.md)
- [Implementation Plan](../../docs/mqtt/PLAN.md)
- [ESP Library](../../libraries/vynkor-esp/) (coming soon)
