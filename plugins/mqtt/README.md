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
| `mqtt_ota_update` | Start OTA update |

## Configuration

Auto-connect at startup (all optional; without `MQTT_PLUGIN_BROKER_HOST`
the plugin waits for an explicit `mqtt_connect`):

| Env | Meaning |
|---|---|
| `MQTT_PLUGIN_BROKER_HOST` | Broker host |
| `MQTT_PLUGIN_BROKER_PORT` | Broker port (default 1883) |
| `MQTT_PLUGIN_USERNAME` | Broker username |
| `MQTT_PLUGIN_PASSWORD` | Broker password — only as a fallback, see below |
| `MQTT_PLUGIN_COMMAND_ALLOWLIST` | Commands `mqtt_device_command` may run unconfirmed |
| `MQTT_PLUGIN_EVENTS_PER_SEC` | Sustained event rate (burst 100); default 20, `0` = no events |
| `MQTT_PLUGIN_STALE_SECS` | Silence before a device is marked offline; default 180, `0` = never |

`mqtt_connect` takes the same settings per call, plus TLS:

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
- `mqtt_device_command_confirmed` (risk high) runs anything, after the
  user confirms. `mqtt_publish` is gated the same way, since it can reach
  `vynkor/*/command` directly.

Rules are `device:command[:target]`, comma-separated. `*` matches any
device or command; `target` pins a rule to one pin, matched against
`params.name` or `params.pin` (a call setting both, or a non-scalar
value, never matches a target rule). Default: `*:get_state,*:ping` (read-only).

```
MQTT_PLUGIN_COMMAND_ALLOWLIST=uesp12e-001:set_pin:led_d1,uesp12e-001:toggle_pin:led_d1,*:get_state,*:ping
```

## Events

With `PERMISSION_EVENT_PUBLISH` the plugin publishes to the kernel bus, so
`automations` and other plugins can react (fire-and-forget, rate-limited;
`mqtt_status` counts sent and dropped events):

| Event | Payload | When |
|---|---|---|
| `plugin.mqtt.device_status` | `{device_id, online, device_type, reason}` | a VDP device goes online/offline: `status` message, first `telemetry` after being offline, or `stale` (silent for `MQTT_PLUGIN_STALE_SECS`) |
| `plugin.mqtt.telemetry` | `{device_id, stream, data, timestamp}` | every VDP telemetry message |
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
  "command": "set_relay",
  "params": {"pin": 5, "state": true}
}
```

## Protocol

Uses [Vynkor Device Protocol (VDP)](../../docs/mqtt/PROTOCOL.md) — a protobuf-based protocol for IoT communication.

**Topic structure:**
```
vynkor/{device_id}/telemetry    — sensor data
vynkor/{device_id}/command      — commands to device
vynkor/{device_id}/response     — device responses
vynkor/{device_id}/state        — device state (retained)
vynkor/{device_id}/status       — online/offline (LWT)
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

**Version:** 0.2.0  
**Actions:** 13 registered

## See Also

- [Protocol Specification](../../docs/mqtt/PROTOCOL.md)
- [Implementation Plan](../../docs/mqtt/PLAN.md)
- [ESP Library](../../libraries/vynkor-esp/) (coming soon)
