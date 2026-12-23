# mqtt plugin roadmap

> Audit 2026-09-27. Cross-plugin priorities live in root `PLANS.md`; this
> file holds the plugin-level backlog. **STAT-01** (rename a bare `status`
> action to `<slug>_status`) applies wherever this plugin declares `status`.

## Done (2026-10-26)

- Env auto-connect (`MQTT_PLUGIN_BROKER_HOST`, `_PORT`, `_USERNAME`,
  `_PASSWORD`); reconnect with resubscribe; background message consumer
  (registry no longer waits for an action); real disconnect; command
  allowlist with a confirmed fallback action.
- Reference firmware `firmware/vynkor-gpio` 0.3.0 (MicroPython, ESP8266):
  input/ADC pins, DHT11/22 and DS18B20 drivers set by `config_set`,
  flash-pin guard, hardware + connectivity watchdog, no lost commands,
  half-open link detection. Running on `uesp12e-001`.
- Vault-first broker password for auto-connect (`secret_get
  MQTT_PLUGIN_PASSWORD`, env fallback), provisioned with `secrets-provision`.

## Done (2026-12-01, 0.2.0)

- Own serve loop: actions run in tasks under one plugin lock, so pings and
  vault replies keep flowing while a device command waits.
- Events `plugin.mqtt.device_status` / `.telemetry` / `.message`
  (`PERMISSION_EVENT_PUBLISH`, token-bucket rate limit, counters in
  `mqtt_status`); `mqtt_subscribe stream=true` now feeds `.message`.
- `mqtt_last_message` (per-topic cache, `newer_than_ms`) — Zigbee2MQTT
  state read-back for `home`.
- Staleness: offline after `MQTT_PLUGIN_STALE_SECS` (default 180) of
  silence, with an event.
- Device registry persisted to `$VYN_DATA_DIR/devices.json`.
- TLS: top-level `tls`/`ca_cert_path`/`client_*` read as the manifest
  declares; mTLS client cert + key wired into rustls.
- `mqtt_device_telemetry` honours `stream`/`since`/`limit`; `protobuf`
  dropped from `mqtt_publish`'s advertised encodings.
- `mqtt_connect` takes `password_secret` (vault name, `MQTT_PLUGIN_…`).
- `network` stays in the manifest: the kernel gates the broker-touching
  actions on `permission: network` and requires the provider to hold it
  too, so dropping it would deny them to every caller.

## Implemented in 0.2.3

- Stream events and the last-message cache carry the MQTT retained flag
  and receive time for Zigbee read-back.
- Command replies require a matching message ID and an integer result
  code. OTA reports accepted, rejected or unknown.
- TLS and mTLS configuration work for startup auto-connect.
- VDP telemetry history survives a restart, with retention and disk caps.

## Implemented in firmware 0.3.1

- QoS 1 command subscriptions wait for SUBACK; command replies wait for
  PUBACK and retry after reconnect. Recent command IDs are deduplicated
  in bounded RAM, and retained commands are ignored.

## VDP JSON 1 interoperability

- Retained descriptors advertise typed properties, commands and telemetry
  bindings. Firmware 0.4.0 and Home use the VDP JSON 1 contract.
  Home resolves live values and history through descriptor bindings.
- The specification, schemas and interoperability fixture live under
  [docs/mqtt](../../docs/mqtt/PROTOCOL.md).

## Release priorities for VDP JSON 1

1. Run the [conformance suite](../../docs/mqtt/vdp-v1/CONFORMANCE.md)
   on physical ESP8266 and ESP32. Measure heap and watchdog behavior
   during reconnects and repeated deliveries. The suite already covers
   catalog discovery, validation, typed commands, duplicates, telemetry
   and reconnection over MQTT.
2. Exercise the [shared profiles](../../docs/mqtt/vdp-v1/PROFILES.md)
   on physical hardware. The catalog and conformance checks cover
   sensors, switches, lights, fans and covers.
   The common VDP response codes are documented in the protocol.
3. Validate [mTLS provisioning](../../docs/mqtt/vdp-v1/PROVISIONING.md)
   on deployed hardware, including certificate renewal and recovery.
4. Validate the Home profile import and the
   [ESP32 MicroPython SDK](../../sdk/micropython/README.md) on physical
   devices. Home now supports fan speed and mode, cover targets and
   device-side toggle where advertised.
5. Implement and test the [signed ESP32 OTA design](../../docs/mqtt/vdp-v1/OTA-DRAFT.md)
   with staged activation, rollback and recovery. Add telemetry rollups
   as usage warrants.
