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

## Next

- **Firmware** — OTA for `.py`/`.mpy` with rollback (`mqtt_ota_update`
  is declared, firmware answers "not supported"); provisioning AP instead
  of Wi-Fi credentials in `config.json`; only ~17 KB RAM left on ESP8266,
  so freeze modules into a custom build before adding drivers.
- **Protobuf payloads** — VDP spec allows them; only JSON is parsed.
- **Telemetry history** — in memory only (10k points); persist via
  `database` if anyone needs history across restarts.
