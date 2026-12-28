use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    time::{sleep_until, Instant},
};
use url::Url;
use vynkor_plugin_runtime::{Handler, Kernel, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

const CREDIT: &str = "© OpenStreetMap contributors";
const BAD: &str = "ERR_MAPS_INPUT: check the action fields, coordinate ranges and limits";
const RESPONSE: &str = "ERR_MAPS_RESPONSE: invalid map service response, try again later";
const HOME: &str =
    "ERR_MAPS_HOME: supply a point or configure MAPS_PLUGIN_HOME_LAT and MAPS_PLUGIN_HOME_LON";
const CONFIG: &str =
    "ERR_MAPS_CONFIG: configure HTTPS base URLs without credentials, query or fragment";
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Coord {
    lat: f64,
    lon: f64,
}
impl Coord {
    fn valid(self) -> bool {
        self.lat.abs() <= 90. && self.lon.abs() <= 180.
    }
    fn distance(self, b: Coord) -> f64 {
        let a = ((b.lat - self.lat).to_radians() / 2.).sin().powi(2)
            + self.lat.to_radians().cos()
                * b.lat.to_radians().cos()
                * ((b.lon - self.lon).to_radians() / 2.).sin().powi(2);
        12_742_000. * a.sqrt().min(1.).asin()
    }
}
#[derive(Serialize)]
struct Place {
    name: String,
    #[serde(flatten)]
    pos: Coord,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Point {
    Name(String),
    Position(Coord),
}
impl Point {
    fn check(&self) -> Result<()> {
        match self {
            Self::Name(s) if !s.trim().is_empty() && s.len() <= 512 => Ok(()),
            Self::Position(c) if c.valid() => Ok(()),
            _ => Err(BAD.into()),
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    from: Option<Point>,
    to: Point,
    #[serde(default)]
    via: Vec<Point>,
    mode: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    PlaceSearch {
        query: String,
        near: Option<Point>,
        limit: Option<u8>,
    },
    PlaceReverse(Coord),
    RoutePlan(Route),
    PlacesNearby {
        near: Option<Point>,
        kind: String,
        radius_m: Option<u16>,
        limit: Option<u8>,
    },
    MapLink {
        point: Option<Point>,
        route: Option<Route>,
    },
    MapsStatus {},
}

struct Config {
    geo: String,
    osrm: String,
    overpass: String,
    home: Option<Coord>,
}
impl Config {
    fn load(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let base = |key, default: &str| -> Result<String> {
            let raw = get(key).unwrap_or_else(|| default.into());
            let u = Url::parse(&raw).map_err(|_| CONFIG)?;
            if !raw.starts_with("https://")
                || !u.has_host()
                || !u.username().is_empty()
                || u.password().is_some()
                || u.query().is_some()
                || u.fragment().is_some()
            {
                return Err(CONFIG.into());
            }
            Ok(u.as_str().trim_end_matches('/').into())
        };
        let home = match (get("MAPS_PLUGIN_HOME_LAT"), get("MAPS_PLUGIN_HOME_LON")) {
            (None, None) => None,
            (Some(a), Some(b)) => {
                let c = Coord {
                    lat: a.parse().map_err(|_| HOME)?,
                    lon: b.parse().map_err(|_| HOME)?,
                };
                if !c.valid() {
                    return Err(HOME.into());
                }
                Some(c)
            }
            _ => return Err(HOME.into()),
        };
        Ok(Self {
            geo: base(
                "MAPS_PLUGIN_NOMINATIM_URL",
                "https://nominatim.openstreetmap.org",
            )?,
            osrm: base("MAPS_PLUGIN_OSRM_URL", "https://router.project-osrm.org")?,
            overpass: base("MAPS_PLUGIN_OVERPASS_URL", "https://overpass-api.de/api")?,
            home,
        })
    }
}

#[async_trait]
trait Network: Send + Sync {
    async fn request(&self, p: Value) -> Result<Value>;
}
#[async_trait]
impl Network for Kernel {
    async fn request(&self, p: Value) -> Result<Value> {
        self.call("http_request", p, 22000).await
    }
}
struct Maps<N> {
    net: N,
    cfg: Result<Config>,
    next: Mutex<Instant>,
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}
fn coord(v: &Value) -> Option<Coord> {
    let c = Coord {
        lat: number(&v["lat"])?,
        lon: number(&v["lon"])?,
    };
    c.valid().then_some(c)
}
fn place(v: &Value) -> Result<Place> {
    Ok(Place {
        name: v["display_name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(RESPONSE)?
            .into(),
        pos: coord(v).ok_or(RESPONSE)?,
    })
}
fn limit(n: Option<u8>) -> Result<usize> {
    let n = n.unwrap_or(5);
    if !(1..=10).contains(&n) {
        return Err("ERR_MAPS_LIMIT: choose 1 to 10 results".into());
    }
    Ok(n.into())
}
fn tag(kind: &str) -> Result<(&str, &str)> {
    Ok(match kind {
        "hotel" => ("tourism", "hotel"),
        "bus_stop" => ("highway", "bus_stop"),
        "supermarket" => ("shop", "supermarket"),
        "toilet" => ("amenity", "toilets"),
        "pharmacy" | "atm" | "bank" | "cafe" | "restaurant" | "fuel" | "hospital" | "parking" => {
            ("amenity", kind)
        }
        _ => return Err("ERR_MAPS_KIND: choose a listed nearby category".into()),
    })
}
impl<N: Network> Maps<N> {
    fn config(&self) -> Result<&Config> {
        self.cfg.as_ref().map_err(Clone::clone)
    }
    async fn get(&self, path: &str, params: &[(&str, String)]) -> Result<Value> {
        let url = Url::parse_with_params(path, params).map_err(|_| CONFIG)?;
        let r = self
            .net
            .request(json!({
                "method": "GET", "url": url.as_str(),
                "headers": {"User-Agent": "vynkor-maps-plugin"},
                "timeout_ms": 20_000, "cache_ttl_ms": 86_400_000,
                "max_retries": 0, "follow_redirects": false
            }))
            .await
            .map_err(|_| "ERR_MAPS_NETWORK: check network access and retry")?;
        if r["status"] != 200 {
            return Err(format!(
                "ERR_MAPS_HTTP: service returned {}, try later",
                r["status"].as_u64().unwrap_or_default()
            ));
        }
        serde_json::from_str(r["body"].as_str().ok_or(RESPONSE)?).map_err(|_| RESPONSE.into())
    }
    async fn geocode(&self, op: &str, mut params: Vec<(&str, String)>) -> Result<Value> {
        let path = format!("{}/{op}", self.config()?.geo);
        params.push(("format", "jsonv2".into()));
        // One queue for every Nominatim request, including nested name resolution.
        let mut next = self.next.lock().await;
        sleep_until(*next).await;
        *next = Instant::now() + Duration::from_secs(1);
        self.get(&path, &params).await
    }
    async fn search(&self, q: String, near: Option<Coord>, n: usize) -> Result<Vec<Place>> {
        let mut p = vec![("q", q.trim().into()), ("limit", n.to_string())];
        if let Some(Coord { lat, lon }) = near {
            p.push((
                "viewbox",
                format!(
                    "{},{},{},{}",
                    (lon - 0.2).max(-180.),
                    (lat + 0.2).min(90.),
                    (lon + 0.2).min(180.),
                    (lat - 0.2).max(-90.)
                ),
            ));
        }
        self.geocode("search", p)
            .await?
            .as_array()
            .ok_or(RESPONSE)?
            .iter()
            .take(n)
            .map(place)
            .collect()
    }
    async fn resolve(&self, p: Option<Point>) -> Result<Place> {
        let p = p.unwrap_or(Point::Name("home".into()));
        p.check()?;
        match p {
            Point::Name(q) if q.trim().eq_ignore_ascii_case("home") => Ok(Place {
                name: "home".into(),
                pos: self.config()?.home.ok_or(HOME)?,
            }),
            Point::Name(q) => self
                .search(q, None, 1)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| "ERR_MAPS_NOT_FOUND: add a city or supply coordinates".into()),
            Point::Position(pos) => Ok(Place {
                name: format!("{}, {}", pos.lat, pos.lon),
                pos,
            }),
        }
    }
    async fn points(&self, r: Route) -> Result<Vec<Place>> {
        if r.mode.as_deref().unwrap_or("car") != "car" {
            return Err("ERR_MAPS_MODE: choose car".into());
        }
        if r.via.len() > 5 {
            return Err("ERR_MAPS_VIA: use at most five stops".into());
        }
        for p in r.from.iter().chain(&r.via).chain([&r.to]) {
            p.check()?;
        }
        let mut points = vec![self.resolve(r.from).await?];
        for p in r.via.into_iter().chain([r.to]) {
            points.push(self.resolve(Some(p)).await?);
        }
        Ok(points)
    }
    async fn run(&self, a: Action) -> Result<Value> {
        match a {
            Action::MapsStatus {} => Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "ok": self.cfg.is_ok(),
                "checks": [{"name":"config", "ok":self.cfg.is_ok(),
                "detail": self.cfg.as_ref().err().map(String::as_str).unwrap_or("")}],
                "home_configured": self.cfg.as_ref().is_ok_and(|c|c.home.is_some())
            })),
            Action::PlaceSearch {
                query,
                near,
                limit: n,
            } => {
                let n = limit(n)?;
                if query.trim().is_empty() || query.len() > 512 {
                    return Err(BAD.into());
                }
                let center = match near {
                    Some(p) => Some(self.resolve(Some(p)).await?.pos),
                    None => self.config()?.home,
                };
                Ok(json!({"places":self.search(query,center,n).await?}))
            }
            Action::PlaceReverse(c) => {
                if !c.valid() {
                    return Err(BAD.into());
                }
                let v = self
                    .geocode(
                        "reverse",
                        vec![("lat", c.lat.to_string()), ("lon", c.lon.to_string())],
                    )
                    .await?;
                if v.get("error").is_some() {
                    return Err("ERR_MAPS_NOT_FOUND: try a nearby coordinate".into());
                }
                Ok(json!({"place":place(&v)?}))
            }
            Action::RoutePlan(r) => {
                let points = self.points(r).await?;
                let coords = points
                    .iter()
                    .map(|p| format!("{},{}", p.pos.lon, p.pos.lat))
                    .collect::<Vec<_>>()
                    .join(";");
                let v = self
                    .get(
                        &format!("{}/route/v1/driving/{coords}", self.config()?.osrm),
                        &[("steps", "true".into()), ("overview", "false".into())],
                    )
                    .await?;
                route_result(v, points)
            }
            Action::PlacesNearby {
                near,
                kind,
                radius_m,
                limit: n,
            } => {
                let n = limit(n)?;
                let (k, v) = tag(&kind)?;
                let radius = radius_m.unwrap_or(1000);
                if !(100..=5000).contains(&radius) {
                    return Err("ERR_MAPS_RADIUS: use 100 to 5000 metres".into());
                }
                let center = self.resolve(near).await?;
                let query = format!(
"[out:json][timeout:15];nwr[\"{k}\"=\"{v}\"](around:{radius},{},{});out center;",
center.pos.lat,center.pos.lon
);
                let data = self
                    .get(
                        &format!("{}/interpreter", self.config()?.overpass),
                        &[("data", query)],
                    )
                    .await?;
                if data.get("remark").is_some() {
                    return Err("ERR_MAPS_OVERPASS: reduce the radius or retry later".into());
                }
                let mut found = Vec::new();
                for e in data["elements"].as_array().ok_or(RESPONSE)? {
                    let Some(pos) = coord(e).or_else(|| coord(&e["center"])) else {
                        continue;
                    };
                    let d = center.pos.distance(pos);
                    if d <= radius as f64 {
                        found.push((
                            d,
                            json!({
                                "name": e["tags"]["name"].as_str().unwrap_or(&kind),
                                "lat": pos.lat, "lon": pos.lon, "distance_m": d.round() as u64
                            }),
                        ));
                    }
                }
                found.sort_by(|a, b| a.0.total_cmp(&b.0));
                Ok(
                    json!({"near":center,"places":found.into_iter().take(n).map(|(_,v)|v).collect::<Vec<_>>()}),
                )
            }
            Action::MapLink { point, route } => {
                let url = match (point, route) {
                    (Some(p), None) => {
                        let Coord { lat, lon } = self.resolve(Some(p)).await?.pos;
                        format!("https://www.openstreetmap.org/?mlat={lat}&mlon={lon}#map=16/{lat}/{lon}")
                    }
                    (None, Some(r)) => {
                        let coords = self
                            .points(r)
                            .await?
                            .iter()
                            .map(|p| format!("{}%2C{}", p.pos.lat, p.pos.lon))
                            .collect::<Vec<_>>()
                            .join("%3B");
                        format!("https://www.openstreetmap.org/directions?engine=fossgis_osrm_car&route={coords}")
                    }
                    _ => return Err("ERR_MAPS_LINK: provide exactly one point or route".into()),
                };
                Ok(json!({"url":url}))
            }
        }
    }
}

fn metric(v: &Value) -> Result<f64> {
    v.as_f64()
        .filter(|n| *n >= 0.)
        .ok_or_else(|| RESPONSE.into())
}
fn route_result(v: Value, mut points: Vec<Place>) -> Result<Value> {
    if matches!(v["code"].as_str(), Some("NoRoute" | "NoSegment")) {
        return Err("ERR_MAPS_ROUTE: try points closer to connected roads".into());
    }
    let r = &v["routes"][0];
    let legs = r["legs"].as_array().ok_or(RESPONSE)?;
    if v["code"] != "Ok" || legs.len() + 1 != points.len() {
        return Err(RESPONSE.into());
    }
    if let Some(stops) = v["waypoints"].as_array() {
        for (p, w) in points.iter_mut().zip(stops) {
            if let Some(name) = w["name"].as_str().filter(|s| !s.trim().is_empty()) {
                if p.name == format!("{}, {}", p.pos.lat, p.pos.lon) {
                    p.name = name.into();
                }
            }
        }
    }
    let mut steps = Vec::new();
    for leg in legs {
        for s in leg["steps"].as_array().ok_or(RESPONSE)? {
            let m = &s["maneuver"];
            steps.push(json!({
                "action": m["type"].as_str().ok_or(RESPONSE)?,
                "direction": m["modifier"].as_str(), "exit": m["exit"].as_u64(),
                "road": s["name"].as_str().unwrap_or_default(),
                "distance_m": metric(&s["distance"])?
            }));
        }
    }
    Ok(json!({
        "points": points, "distance_m": metric(&r["distance"])?,
        "duration_s": metric(&r["duration"])?,
        "traffic_included": false, "steps": steps
    }))
}

#[async_trait]
impl<N: Network + 'static> Handler for Maps<N> {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value> {
        let result = async {
            let input = if params.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(params).map_err(|_| BAD)?
            };
            let a = serde_json::from_value(json!({(action):input})).map_err(|_| BAD)?;
            self.run(a).await
        }
        .await;
        result
            .map(|mut v| {
                v["attribution"] = json!(CREDIT);
                v
            })
            .map_err(|e| format!("{e} ({CREDIT})"))
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), VynkorError> {
    let client = VynkorClient::connect_from_env().await?;
    let manifest = PluginManifest {
        permissions: vec!["PERMISSION_NETWORK".into()],
        actions: [
            "place_search",
            "place_reverse",
            "route_plan",
            "places_nearby",
            "map_link",
            "maps_status",
        ]
        .map(String::from)
        .to_vec(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    };
    let reg = Registration {
        plugin_id: "maps",
        version: env!("CARGO_PKG_VERSION"),
        manifest,
    };
    vynkor_plugin_runtime::serve(client, reg, |net| {
        Arc::new(Maps {
            net,
            cfg: Config::load(|key| std::env::var(key).ok()),
            next: Mutex::new(Instant::now()),
        })
    })
    .await?
    .exit()
}

#[cfg(test)]
mod tests;
