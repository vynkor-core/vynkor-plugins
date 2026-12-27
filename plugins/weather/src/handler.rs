//! Handler for weather plugin — open-meteo via network's http_request.

use serde_json::{json, Value};
use vynkor_sdk::VynkorClient;

use crate::request::{parse_forecast, parse_now, Defaults, Units};

#[derive(serde::Deserialize)]
struct NetworkHttpResponse {
    status: u16,
    body: String,
    body_encoding: String,
}

fn open_meteo_now_url(lat: f64, lon: f64, timezone: &str) -> String {
    // current weather + hourly context, no API key needed
    let tz = urlencoding_simple(timezone);
    format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}&current=temperature_2m,relative_humidity_2m,apparent_temperature,precipitation,wind_speed_10m,wind_direction_10m,weather_code&timezone={tz}"
    )
}

fn open_meteo_forecast_url(lat: f64, lon: f64, days: u32, timezone: &str) -> String {
    let tz = urlencoding_simple(timezone);
    format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}&daily=temperature_2m_max,temperature_2m_min,precipitation_sum,wind_speed_10m_max,weather_code,sunrise,sunset&timezone={tz}&forecast_days={days}"
    )
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            write!(out, "%{b:02X}").expect("write to String");
        }
    }
    out
}

fn with_units(mut url: String, units: Units) -> String {
    if matches!(units, Units::Imperial) {
        url.push_str("&temperature_unit=fahrenheit&wind_speed_unit=mph&precipitation_unit=inch");
    }
    url
}

// WMO interpretation codes used by https://open-meteo.com/en/docs
fn summary(raw: &serde_json::Value, block: &str) -> Option<String> {
    let d = &raw["daily"];
    let (code, temperature, unit) = if block == "hourly" {
        (
            &raw["hourly"]["weather_code"][0],
            raw["hourly"]["temperature_2m"][0].as_f64()?.to_string(),
            &raw["hourly_units"]["temperature_2m"],
        )
    } else if block == "daily" {
        let lo = d["temperature_2m_min"][0].as_f64()?;
        let hi = d["temperature_2m_max"][0].as_f64()?;
        (
            &d["weather_code"][0],
            format!("{lo}…{hi}"),
            &raw["daily_units"]["temperature_2m_max"],
        )
    } else {
        let c = &raw["current"];
        (
            &c["weather_code"],
            c["temperature_2m"].as_f64()?.to_string(),
            &raw["current_units"]["temperature_2m"],
        )
    };
    let label = match code.as_u64()? {
        0 => "clear",
        1 => "mainly clear",
        2 => "partly cloudy",
        3 => "overcast",
        45 | 48 => "fog",
        51 | 53 | 55 => "drizzle",
        56 | 57 => "freezing drizzle",
        61 => "light rain",
        63 => "rain",
        65 => "heavy rain",
        66 | 67 => "freezing rain",
        71 | 73 | 75 => "snow",
        77 => "snow grains",
        80..=82 => "rain showers",
        85 | 86 => "snow showers",
        95 => "thunderstorm",
        96 | 99 => "thunderstorm with hail",
        _ => return None,
    };
    Some(format!("{label}, {temperature} {}", unit.as_str()?))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn cache() -> &'static std::sync::Mutex<crate::cache::Cache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<crate::cache::Cache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(crate::cache::Cache::from_env()))
}

/// [`fetch_via_network`] behind the reply cache (see [`crate::cache`]).
async fn fetch_cached(
    client: &mut VynkorClient,
    url: &str,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    if let Some(hit) = cache().lock().ok().and_then(|c| c.get(url, now_ms())) {
        return Ok(hit);
    }
    let v = fetch_via_network(client, url, timeout_ms).await?;
    if let Ok(mut c) = cache().lock() {
        c.put(url, now_ms(), v.clone());
    }
    Ok(v)
}

async fn fetch_via_network(
    client: &mut VynkorClient,
    url: &str,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    let http_req = serde_json::json!({
        "url": url,
        "method": "GET",
        "timeout_ms": timeout_ms,
    });
    let http_req_json =
        serde_json::to_vec(&http_req).map_err(|e| format!("failed to encode http_request: {e}"))?;

    let resp = client
        .send_action("http_request", &http_req_json, timeout_ms as u32)
        .await
        .map_err(|e| format!("network plugin call failed: {e}"))?;

    if resp.status != vynkor_sdk::proto::ActionStatus::ActionOk as i32 {
        return Err(format!("network plugin error: {}", resp.error));
    }
    let net: NetworkHttpResponse = serde_json::from_slice(&resp.data_json)
        .map_err(|e| format!("malformed network response: {e}"))?;

    if !(200..300).contains(&net.status) {
        return Err(format!(
            "open-meteo returned HTTP {}: {}",
            net.status, net.body
        ));
    }

    let body_bytes: Vec<u8> = match net.body_encoding.as_str() {
        "base64" => {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(&net.body)
                .map_err(|e| format!("malformed base64 body: {e}"))?
        }
        _ => net.body.into_bytes(),
    };

    let v: serde_json::Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| format!("malformed open-meteo JSON: {e}"))?;
    Ok(v)
}

async fn geocode(client: &mut VynkorClient, name: &str, timeout_ms: u64) -> Result<Value, String> {
    let cyrillic = name.chars().any(|c| {
        matches!(c as u32,
            0x0400..=0x052f | 0x1c80..=0x1c8f | 0x2de0..=0x2dff |
            0xa640..=0xa69f | 0x1e030..=0x1e08f)
    });
    let language = if cyrillic { "ru" } else { "en" };
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=3&language={language}&format=json",
        urlencoding_simple(name)
    );
    let raw = fetch_cached(client, &url, timeout_ms).await?;
    let first = raw["results"]
        .get(0)
        .ok_or_else(|| format!("ERR_WEATHER_PLACE_NOT_FOUND: no match for {name}"))?;
    let mut place = json!({
        "name": first["name"].as_str().ok_or("missing geocoding name")?,
        "lat": first["latitude"],
        "lon": first["longitude"],
    });
    for key in ["admin1", "country"] {
        if let Some(value) = first[key].as_str() {
            place[key] = json!(value);
        }
    }
    Ok(place)
}

pub async fn handle_weather(
    client: &mut VynkorClient,
    action: &str,
    params_json: &[u8],
    defaults: &Defaults,
) -> Result<Vec<u8>, String> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| format!("invalid JSON: {e}"))?;
    let name = crate::request::place_name(&params)?;
    let hours = if action == "weather_hourly" {
        match params.get("hours") {
            None => 12,
            Some(v) => v
                .as_u64()
                .filter(|h| (1..=48).contains(h))
                .ok_or("hours must be an integer in 1..48")?,
        }
    } else {
        0
    };
    let resolved;
    let mut place = None;
    let start = std::time::Instant::now();
    let defaults = if let Some(name) = name {
        let timeout_ms = match params.get("timeout_ms") {
            None | Some(Value::Null) => defaults.timeout_ms,
            Some(v) => v
                .as_u64()
                .filter(|t| *t > 0)
                .ok_or("timeout_ms must be > 0")?
                .min(crate::request::MAX_TIMEOUT_MS),
        };
        let city = geocode(client, name, timeout_ms).await?;
        resolved = Defaults {
            lat: Some(city["lat"].as_f64().ok_or("missing geocoding latitude")?),
            lon: Some(city["lon"].as_f64().ok_or("missing geocoding longitude")?),
            timezone: "auto".into(),
            timeout_ms,
        };
        place = Some(city);
        &resolved
    } else {
        defaults
    };

    let (block, url, p) = if action == "weather_forecast" {
        let f = parse_forecast(params_json, defaults)?;
        (
            "daily",
            open_meteo_forecast_url(f.lat, f.lon, f.days, &f.timezone),
            crate::request::WeatherNowParams {
                lat: f.lat,
                lon: f.lon,
                timeout_ms: f.timeout_ms,
                timezone: f.timezone,
                units: f.units,
            },
        )
    } else {
        let p = parse_now(params_json, defaults)?;
        if action == "weather_hourly" {
            let tz = urlencoding_simple(&p.timezone);
            let url = format!(
                "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&hourly=temperature_2m,apparent_temperature,precipitation_probability,precipitation,weather_code,wind_speed_10m&timezone={tz}&forecast_hours={hours}",
                p.lat, p.lon
            );
            ("hourly", url, p)
        } else {
            ("current", open_meteo_now_url(p.lat, p.lon, &p.timezone), p)
        }
    };
    let mut timeout_ms = p.timeout_ms;
    if place.is_some() {
        timeout_ms = timeout_ms.saturating_sub(start.elapsed().as_millis() as u64);
        if timeout_ms == 0 {
            return Err("weather request timed out".into());
        }
    }
    let raw = fetch_cached(client, &with_units(url, p.units), timeout_ms).await?;
    let units = format!("{block}_units");
    let mut out = json!({
        "latitude":raw.get("latitude").cloned().unwrap_or(json!(p.lat)),
        "longitude":raw.get("longitude").cloned().unwrap_or(json!(p.lon)),
        "timezone":raw.get("timezone").cloned().unwrap_or(json!(p.timezone)),
        "summary":summary(&raw,block),
        (block):raw[block],
        (&units):raw[&units],
        "raw":raw,
    });
    if block == "current" {
        out["hourly_units"] = raw["current_units"].clone();
    }
    if let Some(city) = place {
        out["place"] = city;
    }
    serde_json::to_vec(&out).map_err(|e| format!("failed to encode response: {e}"))
}

#[test]
fn weather_units_and_summary() {
    use serde_json::json;
    let defaults = Defaults::default();
    let p = parse_now(br#"{"lat":1,"lon":2,"units":"imperial"}"#, &defaults).unwrap();
    let url = with_units(open_meteo_now_url(p.lat, p.lon, "Etc/GMT+1&x=y"), p.units);
    assert!(url.contains("Etc%2FGMT%2B1%26x%3Dy&temperature_unit=fahrenheit"));
    assert!(parse_forecast(br#"{"lat":1,"lon":2,"units":"other"}"#, &defaults).is_err());
    assert_eq!(summary(&json!({"current":{"weather_code":0,"temperature_2m":32},"current_units":{"temperature_2m":"°F"}}),"current").as_deref(),Some("clear, 32 °F"));
    assert_eq!(summary(&json!({"daily":{"weather_code":[61],"temperature_2m_min":[12],"temperature_2m_max":[18]},"daily_units":{"temperature_2m_max":"°C"}}),"daily").as_deref(),Some("light rain, 12…18 °C"));
    assert_eq!(summary(&json!({}), "daily"), None);
}
