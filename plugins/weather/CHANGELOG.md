# Changelog — weather plugin

All notable changes to `weather` follow Keep a Changelog + SemVer. `plugin.json` `version` mirrors `Cargo.toml`.

## [0.1.5]

### Added
- `weather_now` and `weather_forecast` accept a city name in `place` and return the first Open-Meteo match. Lookup uses the reply cache and shares the weather timeout.
- `weather_hourly` returns 1..48 hours starting with the current hour (default 12) for a city, coordinates or home.
