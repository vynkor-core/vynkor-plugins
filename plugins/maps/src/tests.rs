use super::*;
use std::collections::VecDeque;

struct Fake {
    calls: Mutex<Vec<(Instant, Url)>>,
    replies: Mutex<VecDeque<Value>>,
}
#[async_trait]
impl Network for Fake {
    async fn request(&self, p: Value) -> Result<Value> {
        assert_eq!(p["headers"]["User-Agent"], "vynkor-maps-plugin");
        assert_eq!(p["cache_ttl_ms"], 86_400_000);
        self.calls.lock().await.push((
            Instant::now(),
            Url::parse(p["url"].as_str().unwrap()).unwrap(),
        ));
        let body = self
            .replies
            .lock()
            .await
            .pop_front()
            .expect("unexpected request");
        if body.is_null() {
            return Err("private URL".into());
        }
        Ok(json!({"status":200,"body":body.to_string()}))
    }
}
fn maps(replies: Vec<Value>) -> Maps<Fake> {
    Maps {
        cfg: Config::load(|_| None),
        net: Fake {
            calls: Mutex::new(vec![]),
            replies: Mutex::new(replies.into()),
        },
        next: Mutex::new(Instant::now()),
    }
}
impl Maps<Fake> {
    async fn call(&self, a: &str, p: Value) -> Value {
        let v = self.handle(a, p.to_string().as_bytes()).await.unwrap();
        assert_eq!(v["attribution"], CREDIT);
        v
    }
}
#[tokio::test(start_paused = true)]
async fn shared_rate_and_encoding() {
    let item = json!({"lat":"41","lon":"69","display_name":"Ташкент"});
    let m = maps(vec![json!([item]), item]);
    let (s, r) = tokio::join!(
        m.call(
            "place_search",
            json!({"query":"Ташкент & café","near":{"lat":41,"lon":69}})
        ),
        m.call("place_reverse", json!({"lat":41,"lon":69}))
    );
    assert_eq!(s["places"][0], r["place"]);
    let calls = m.net.calls.lock().await;
    assert!(calls[1].0 - calls[0].0 >= Duration::from_secs(1));
    assert!(calls[0]
        .1
        .query_pairs()
        .any(|(k, v)| k == "q" && v == "Ташкент & café"));
    assert!(calls[0].1.query_pairs().any(|(k, _)| k == "viewbox"));
    assert_eq!(calls[1].1.path(), "/reverse");
}
#[tokio::test(start_paused = true)]
async fn driving() {
    let mut m = maps(vec![
        json!([{"lat":"2","lon":"3","display_name":"City, Region"}]),
        json!({"code":"Ok","waypoints":[{},{},{"name":"Park"}],"routes":[{"distance":800,"duration":61,"legs":[{"steps":[{"distance":20,"name":"Main","maneuver":{"type":"turn","modifier":"left"}}]},{"steps":[]}]}]}),
    ]);
    m.cfg.as_mut().unwrap().home = Some(Coord { lat: 0., lon: 1. });
    let v = m
        .call("route_plan", json!({"via":["City"],"to":{"lat":4,"lon":5}}))
        .await;
    assert_eq!(v["points"][0]["name"], "home");
    assert_eq!(v["points"][1]["name"], "City, Region");
    assert_eq!(v["points"][2]["name"], "Park");
    assert_eq!(v["steps"][0]["direction"], "left");
    assert_eq!(v["traffic_included"], false);
    assert_eq!(v["duration_s"], 61.);
    assert_eq!(
        m.net.calls.lock().await[1].1.path(),
        "/route/v1/driving/1,0;3,2;5,4"
    );
}
#[tokio::test]
async fn nearby_sorts_before_limiting() {
    let mut m = maps(vec![
        json!({"elements":[{"lat":0.005,"lon":0},{"center":{"lat":0.001,"lon":0},"tags":{"name":"Nearest"}},{"lat":999,"lon":0}]}),
    ]);
    m.cfg.as_mut().unwrap().home = Some(Coord { lat: 0., lon: 0. });
    let v = m
        .call("places_nearby", json!({"kind":"pharmacy","limit":1}))
        .await;
    assert_eq!(v["places"].as_array().unwrap().len(), 1);
    assert_eq!(v["places"][0]["distance_m"], 111);
    assert_eq!(v["places"][0]["name"], "Nearest");
    assert!(m.net.calls.lock().await[0]
        .1
        .query_pairs()
        .any(|(_, v)| v.contains(r#"nwr["amenity"="pharmacy"](around:1000,0,0)"#)));
}
#[tokio::test]
async fn local_actions() {
    let m = maps(vec![]);
    assert_eq!(m.call("maps_status", json!({})).await["ok"], true);
    let p = json!({"lat":-90,"lon":180});
    assert!(m.call("map_link", json!({"point":p})).await["url"]
        .as_str()
        .unwrap()
        .contains("mlat=-90&mlon=180"));
    assert!(m
        .call(
            "map_link",
            json!({"route":{"from":p,"to":{"lat":1,"lon":2}}})
        )
        .await["url"]
        .as_str()
        .unwrap()
        .ends_with("-90%2C180%3B1%2C2"));
}
#[tokio::test]
async fn rejected_before_network() {
    let m = maps(vec![]);
    for (a, p) in [
        ("place_search", json!({"query":"a","limit":0})),
        ("place_search", json!({"query":" "})),
        ("place_reverse", json!({"lat":91,"lon":10})),
        ("place_reverse", json!({"lat":1,"lon":181})),
        ("route_plan", json!({"to":"x","from":"y","mode":"walk"})),
        (
            "route_plan",
            json!({"to":"x","from":"y","via":["a","b","c","d","e","f"]}),
        ),
        ("places_nearby", json!({"kind":"atm","near":"x","limit":11})),
        (
            "places_nearby",
            json!({"kind":"atm","near":"x","radius_m":99}),
        ),
        ("places_nearby", json!({"near":"x","kind":"atm];out;"})),
        ("places_nearby", json!({"kind":"atm"})),
        ("map_link", json!({"route":{"to":"x"},"point":"a"})),
        ("map_link", json!({})),
    ] {
        let e = m.handle(a, p.to_string().as_bytes()).await.unwrap_err();
        assert!(e.starts_with("ERR_MAPS_") && e.contains(CREDIT));
    }
}
#[tokio::test(start_paused = true)]
async fn service_errors_are_safe() {
    let m = maps(vec![
        Value::Null,
        json!([{"display_name":"private","lat":"NaN","lon":"0"}]),
        json!([]),
    ]);
    for reason in ["NETWORK", "RESPONSE", "NOT_FOUND"] {
        let e = m.handle("map_link", br#"{"point":"x"}"#).await.unwrap_err();
        assert!(e.starts_with(&format!("ERR_MAPS_{reason}")) && !e.contains("private"));
    }
}
#[test]
fn config_and_manifest() {
    for url in [
        "http://example.org",
        "https://user@example.org",
        "https://example.org?token=x",
    ] {
        assert!(Config::load(|k| k.ends_with("_URL").then(|| url.into())).is_err());
    }
    assert!(Config::load(|k| k.ends_with("_LAT").then(|| "1".into())).is_err());
    let v: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    assert_eq!(vynkor_plugin_manifest::specs_from_manifest(&v).len(), 6);
    for kind in v["actions"][3]["input"]["properties"]["kind"]["enum"]
        .as_array()
        .unwrap()
    {
        assert!(tag(kind.as_str().unwrap()).is_ok())
    }
}

#[test]
fn route_rejects_missing_legs_and_invalid_metrics() {
    let points = || {
        vec![
            Place {
                name: "A".into(),
                pos: Coord { lat: 0., lon: 1. },
            },
            Place {
                name: "B".into(),
                pos: Coord { lat: 0., lon: 2. },
            },
        ]
    };
    assert!(route_result(json!({"code":"NoRoute"}), points())
        .unwrap_err()
        .starts_with("ERR_MAPS_ROUTE"));
    for route in [
        json!({"distance":2,"duration":3,"legs":[]}),
        json!({"distance":2,"duration":-1,"legs":[{"steps":[]}]}),
    ] {
        assert_eq!(
            route_result(json!({"code":"Ok","routes":[route]}), points()).unwrap_err(),
            RESPONSE
        );
    }
}
