use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    value: f64,
    from: String,
    to: String,
}

// Dimension, multiplier and offset into a common unit for each dimension.
fn unit(name: &str) -> Result<(&'static str, f64, f64), &'static str> {
    Ok(match name.trim().to_lowercase().as_str() {
        "mm" => ("length", 0.001, 0.),
        "cm" => ("length", 0.01, 0.),
        "m" => ("length", 1., 0.),
        "km" => ("length", 1000., 0.),
        "in" => ("length", 0.0254, 0.),
        "ft" => ("length", 0.3048, 0.),
        "yd" => ("length", 0.9144, 0.),
        "mi" => ("length", 1609.344, 0.),
        "mg" => ("mass", 0.000001, 0.),
        "g" => ("mass", 0.001, 0.),
        "kg" => ("mass", 1., 0.),
        "t" => ("mass", 1000., 0.),
        "lb" | "lbs" => ("mass", 0.45359237, 0.),
        "oz" => ("mass", 0.028349523125, 0.),
        "c" | "°c" => ("temperature", 1., 0.),
        "f" | "°f" => ("temperature", 5. / 9., -32.),
        "k" => ("temperature", 1., -273.15),
        "ml" => ("volume", 0.001, 0.),
        "l" => ("volume", 1., 0.),
        "m3" | "m³" => ("volume", 1000., 0.),
        "gal" | "us_gal" => ("volume", 3.785411784, 0.),
        "fl oz" => ("volume", 0.0295735295625, 0.),
        "cm2" | "cm²" => ("area", 0.0001, 0.),
        "m2" | "m²" => ("area", 1., 0.),
        "km2" | "km²" => ("area", 1e6, 0.),
        "ft2" | "ft²" => ("area", 0.09290304, 0.),
        "mi2" | "mi²" => ("area", 2589988.110336, 0.),
        "ha" => ("area", 1e4, 0.),
        "acre" => ("area", 4046.8564224, 0.),
        "m/s" => ("speed", 1., 0.),
        "km/h" | "kph" => ("speed", 1. / 3.6, 0.),
        "mph" => ("speed", 0.44704, 0.),
        "kn" => ("speed", 1852. / 3600., 0.),
        "bit" | "bits" => ("data", 0.125, 0.),
        "b" | "byte" | "bytes" => ("data", 1., 0.),
        "kb" => ("data", 1e3, 0.),
        "mb" => ("data", 1e6, 0.),
        "gb" => ("data", 1e9, 0.),
        "tb" => ("data", 1e12, 0.),
        "kib" => ("data", 1024., 0.),
        "mib" => ("data", 1048576., 0.),
        "gib" => ("data", 1073741824., 0.),
        "tib" => ("data", 1099511627776., 0.),
        _ => return Err("ERR_MONEY_UNIT: use a supported unit symbol"),
    })
}

pub fn convert(params: &[u8]) -> Result<Value, &'static str> {
    let input: Input = serde_json::from_slice(params).map_err(|_| super::INPUT)?;
    let (kind, a, x) = unit(&input.from)?;
    let (target, b, y) = unit(&input.to)?;
    if kind != target {
        return Err("ERR_MONEY_DIMENSION: choose units of the same kind");
    }
    let common = (input.value + x) * a;
    if kind == "temperature" && common < -273.15 {
        return Err("ERR_MONEY_TEMPERATURE: use a temperature at or above absolute zero");
    }
    let result = common / b - y;
    if !result.is_finite() {
        return Err("ERR_MONEY_RANGE: use a smaller value");
    }
    Ok(json!({"result":result,"from":input.from,"to":input.to}))
}
