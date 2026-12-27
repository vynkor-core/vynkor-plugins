# weather plugin

Open-Meteo current, daily and hourly weather for vynkor — fully outbound, no API key.

Routes every call through `network`'s gated `http_request` (declares `PERMISSION_NETWORK`, T-19). No `secrets`, no vault, no `base_url` allowlist — `open-meteo.com` is public.

## Actions

| Action | Params | Result |
|---|---|---|
| `weather_now` | `{place?, lat?, lon?, units?, timezone?, timeout_ms?}` | `{place?, latitude, longitude, timezone, current, current_units, hourly_units, summary, raw}` |
| `weather_forecast` | `{place?, lat?, lon?, units?, days?(1..16), timezone?, timeout_ms?}` | `{place?, latitude, longitude, timezone, daily, daily_units, summary, raw}` |
| `weather_hourly` | `{place?, lat?, lon?, units?, hours?(1..48), timezone?, timeout_ms?}` | `{place?, latitude, longitude, timezone, hourly, hourly_units, summary, raw}` |

- Give `place` without coordinates for a city such as "Самарканд" or "Samarkand"
  (1..128 characters after trimming, no control characters). Only these replies
  include the first match as `place: {name, admin1?, country?, lat, lon}`.
  No match gives `ERR_WEATHER_PLACE_NOT_FOUND` with the requested name.
- `lat` `-90..90`, `lon` `-180..180`, finite. Give both, or omit both and `place` to use
  the home location from `WEATHER_PLUGIN_DEFAULT_LAT`/`_LON` — one without
  the other is rejected rather than mixed with the config.
- `timezone` IANA e.g. `Europe/Berlin` or `auto` (default
  `auto` for named places, otherwise `WEATHER_PLUGIN_DEFAULT_TIMEZONE` or `auto`).
- `days` 1..16, default 3.
- `weather_hourly {"place":"Samarkand","hours":24}` answers "will it rain at six?"
  Match the local `time` index to temperature, apparent temperature, precipitation
  probability and amount, weather code and wind speed. The series starts with
  the current hour and defaults to 12 hours.
- `timeout_ms` 1..30000, default `WEATHER_PLUGIN_TIMEOUT_MS` (10000).
  Geocoding and weather share this budget and use the same reply cache.

Open-Meteo endpoints:
- `place`: `https://geocoding-api.open-meteo.com/v1/search` (Russian for Cyrillic names, English otherwise)
- `hourly`: `...&hourly=temperature_2m,...&forecast_hours=N`
- `current`: `https://api.open-meteo.com/v1/forecast?...&current=temperature_2m,...&timezone=...`
- `forecast`: `...&daily=temperature_2m_max,...&forecast_days=N&timezone=...`

`raw` is the full provider payload for debugging / extra fields (hourly `current_units`, `daily_units`, `elevation`, etc.). Agent can pick extra fields without a new plugin version.

## Examples

```json
// now
{ "lat": 55.75, "lon": 37.61, "timezone": "Europe/Moscow" }
→ { "current": {"temperature_2m": 18.2, "wind_speed_10m": 3.4, "weather_code": 1}, "raw": {...} }

// forecast 7 days
{ "lat": 55.75, "lon": 37.61, "days": 7 }
→ { "daily": {"time":["2026-08-26", ...], "temperature_2m_max":[22, ...]}, "raw": {...} }
```

For `PLAY`-briefing: call `weather_forecast {lat,lon,days:1}` + `calendar.due` + optional `rss` → `notify` or `tts_synthesize`.

## Config

| Env | Default | Meaning |
|---|---|---|
| `WEATHER_PLUGIN_DEFAULT_LAT` | — | Home latitude used when a call omits `place`, `lat` and `lon` |
| `WEATHER_PLUGIN_DEFAULT_LON` | — | Home longitude (set both, or neither) |
| `WEATHER_PLUGIN_DEFAULT_TIMEZONE` | `auto` | Timezone when a call omits `timezone` and `place` |
| `WEATHER_PLUGIN_TIMEOUT_MS` | `10000` | Default HTTP timeout per action (capped at 30000) |
| `WEATHER_PLUGIN_CACHE_SECS` | `600` | Same request within this many seconds is answered from memory, no network call; `0` = off |

With a home location set, `weather_now {}` answers "what's the weather?"
without the agent having to know where you are.

## Testing

`cargo test` — unit tests for `lat/lon` validation, e2e against fake kernel (UnixStream::pair handshake, fake `network` returning fixture JSON, asserts normalized output and that `http_request` hit `api.open-meteo.com`). No live network.

All three weather actions accept `units` (`metric` by default or `imperial` for °F, mph
and inches). The English `summary` describes current conditions or the first
forecast day or hour and is null when required data or a known weather code is absent.
`weather_now` returns `current_units` alongside the legacy `hourly_units` alias.
