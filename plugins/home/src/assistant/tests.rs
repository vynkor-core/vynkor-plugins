use super::*;

fn fixtures() -> Value {
    json!([
    {"entity_id":"light.a","state":"off","attributes":{"friendly_name":"Лампа"}},
    {"entity_id":"light.b","state":"off","attributes":{"friendly_name":"Лампа"}},
    {"entity_id":"cover.blind","state":"closed","attributes":{}},
    {"entity_id":"cover.door","state":"closed","attributes":{"device_class":"garage"}},
    {"entity_id":"lock.front","state":"locked","attributes":{}},
    {"entity_id":"group.inner","state":"on","attributes":{"entity_id":["lock.front"]}},
    {"entity_id":"group.outer","state":"on","attributes":{"entity_id":["light.a","group.inner"]}},
    {"entity_id":"scene.sleep","state":"unknown","attributes":{}},
    {"entity_id":"script.start","state":"off","attributes":{}}
    ])
}

#[test]
fn restrict_origins() {
    for u in [
        "http://192.168.0.1:8123",
        "http://ha.local",
        "http://127.0.0.1:8123",
        "http://localhost:8123",
        "http://[::1]:8123",
        "http://[fd00::123]",
        "https://ha.example",
    ] {
        assert!(api::origin(u).is_ok())
    }
    for u in [
        "http://8.8.8.8",
        "http://[::ffff:8.8.8.8]",
        "http://ha.local.example",
        "http://ha.lan",
        "http://localhost.example",
        "https://a:b@example.com",
        "https://example.com/?token=x",
        "file:///tmp",
    ] {
        assert!(api::origin(u).is_err())
    }
}

#[test]
fn matching_and_nested_sensitivity() {
    let states: Vec<State> = serde_json::from_value(fixtures()).unwrap();
    let err = select(&states, &Areas::new(), &json!({"device":"лампа"}), false)
        .err()
        .unwrap();
    assert!(err.contains("light.a") && err.contains("light.b"));
    let extra = HashSet::from(["light.b".to_owned()]);
    for (i, s) in states.iter().enumerate() {
        assert_eq!(control::sensitive(s, &states, &extra), !matches!(i, 0 | 2))
    }
    for d in [
        "alarm_control_panel",
        "siren",
        "valve",
        "water_heater",
        "group",
    ] {
        let s = State {
            entity_id: format!("{d}.test"),
            state: String::new(),
            attributes: json!({}),
        };
        assert!(control::sensitive(&s, &states, &extra));
    }
}

#[test]
fn service_payloads() {
    for (domain, opts, path, expected) in [
        (
            "light",
            json!({"command":"set","color":"#ff0080","brightness_percent":0}),
            "light/turn_on",
            json!({"rgb_color":[255,0,128],"brightness_pct":0}),
        ),
        (
            "media_player",
            json!({"command":"set","volume_percent":42}),
            "media_player/volume_set",
            json!({"volume_level":0.42}),
        ),
        (
            "climate",
            json!({"command":"set","hvac_mode":"heat"}),
            "climate/set_hvac_mode",
            json!({"hvac_mode":"heat"}),
        ),
        (
            "cover",
            json!({"command":"set","position_percent":100}),
            "cover/set_cover_position",
            json!({"position":100}),
        ),
        ("lock", json!({"command":"off"}), "lock/unlock", json!({})),
    ] {
        assert_eq!(control::service(domain, &opts).unwrap(), (path, expected))
    }
    for p in [
        json!({"command":"set"}),
        json!({"command":"set","brightness_percent":101}),
        json!({"command":"on","color":"#€abc"}),
        json!({"command":"on","color":"red","color_temp_kelvin":3000}),
        json!({"command":"on","service":"lock.unlock"}),
        json!({"command":"toggle","temperature":12}),
    ] {
        assert!(control::service("light", &p).is_err())
    }
    assert!(control::service("automation", &json!({"command":"on"})).is_err());
}

#[test]
fn history_bounds_and_sampling() {
    let now = "2026-01-01T01:00:00Z".parse().unwrap();
    assert_eq!(
        history_path("sensor.x", 2, now),
        "history/period/2025-12-31T23:00:00Z?filter_entity_id=sensor.x&no_attributes"
    );
    let m: Value = serde_json::from_str(include_str!("../../plugin.json")).unwrap();
    let spec = m["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "home_history")
        .unwrap();
    for h in [0, 1, 72, 73] {
        assert_eq!(
            validate(&spec["input"], &json!({"entity":"sensor.x","hours":h})).is_ok(),
            (1..=72).contains(&h)
        )
    }
    assert!(!valid_id("a.x?other=all"));
    let rows: Vec<_> = (0..11).map(|i| json!({"state":i})).collect();
    assert!(thin(&[], 5).is_empty());
    assert_eq!(thin(&rows, 1)[0]["state"], 10);
    let points = thin(&rows, 3);
    assert_eq!(
        points.iter().map(|r| &r["state"]).collect::<Vec<_>>(),
        [0, 5, 10]
    );
}

#[tokio::test]
async fn https_area_cache_confirmation_and_readback() {
    #[derive(Default)]
    struct Server {
        templates: std::sync::atomic::AtomicUsize,
        writes: std::sync::atomic::AtomicUsize,
    }
    use std::sync::atomic::Ordering::Relaxed;
    #[async_trait::async_trait]
    impl Kernel for Server {
        async fn call(&self, action: &str, p: Value, _: u32) -> Result<Value, String> {
            if action == "secret_get" {
                assert_eq!(p["name"], "TEST");
                return Ok(json!({"found":true,"value":"fake"}));
            }
            assert_eq!(action, "http_request");
            assert_eq!(p["headers"]["Authorization"], "Bearer fake");
            assert_eq!(p["follow_redirects"], false);
            let body = match p["url"]
                .as_str()
                .unwrap()
                .strip_prefix("https://ha.example/api/")
                .unwrap()
            {
                "states" => {
                    let mut list = fixtures();
                    list.as_array_mut()
                        .unwrap()
                        .push(json!({"entity_id":"invalid"}));
                    if self.writes.load(Relaxed) > 0 {
                        list[3]["state"] = json!("opening")
                    }
                    list
                }
                "template" => {
                    self.templates.fetch_add(1, Relaxed);
                    json!({"cover.blind":"Hall","cover.door":"Hall"})
                }
                "services/cover/open_cover" => {
                    assert_eq!(p["method"], "POST");
                    assert_eq!(
                        serde_json::from_str::<Value>(p["body"].as_str().unwrap()).unwrap(),
                        json!({"entity_id":["cover.blind","cover.door"]})
                    );
                    self.writes.fetch_add(1, Relaxed);
                    json!([])
                }
                _ => panic!("unexpected endpoint"),
            };
            Ok(json!({"status":200,"body":body.to_string(),"body_encoding":"utf8"}))
        }
    }
    let server = Arc::new(Server::default());
    let home = crate::engine::Home::new(server.clone(), None).with_assistant(
        "https://ha.example",
        "TEST".into(),
        "",
    );
    let devices = home.handle("home_devices", &json!({})).await.unwrap();
    assert_eq!(devices["count"], 7);
    assert_eq!(devices["devices"][0]["source"], "home_assistant");
    let registry=crate::registry::Registry::parse(r#"{"devices":[{"id":"desk","name":"ЛАМПА","kind":"vdp","device_id":"esp1","property":"led"}]}"#).unwrap();
    let other = Server::default();
    let bridge = Bridge::new("https://ha.example", "TEST".into(), "");
    let filtered = bridge
        .devices(&other, &json!({"limit":1}), &registry)
        .await
        .unwrap();
    assert_eq!(filtered[0]["id"], "cover.blind");
    let err = home
        .handle("home_state", &json!({"device":"лампа"}))
        .await
        .unwrap_err();
    assert!(
        err.starts_with("ERR_HOME_AMBIGUOUS") && err.contains("light.a") && err.contains("light.b")
    );
    let params = json!({"area":"hall","domain":"cover","command":"open"});
    for p in [
        params.clone(),
        json!({"device":"group.outer","command":"on"}),
        json!({"device":"script.start","command":"on"}),
    ] {
        assert!(home
            .handle("home_set", &p)
            .await
            .unwrap_err()
            .contains("home_set_confirmed"));
    }
    let result = home.handle("home_set_confirmed", &params).await.unwrap();
    assert_eq!(result["states"][1]["state"], "opening");
    assert_eq!(
        (server.templates.load(Relaxed), server.writes.load(Relaxed)),
        (1, 1)
    );
}

#[test]
fn manifest_confirmation_and_input_boundaries() {
    let m: Value = serde_json::from_str(include_str!("../../plugin.json")).unwrap();
    let specs = vynkor_plugin_manifest::specs_from_manifest(&m);
    for name in ["home_scene_run", "home_set_confirmed"] {
        assert!(specs
            .iter()
            .any(|s| s.name == name && s.requires_confirmation));
    }
    let spec = m["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "home_set")
        .unwrap();
    for p in [
        json!({"device":"light.a","command":"on","token":"fake"}),
        json!({"device":"light.a","command":"turn_on"}),
        json!({"device":"light.a","command":"on","service":"switch.turn_on"}),
        json!({"device":"light.a","command":"on","brightness_percent":-1}),
    ] {
        assert!(validate(&spec["input"], &p).is_err());
    }
}

#[test]
fn invalid_ids_are_skipped_and_missing_members_are_sensitive() {
    let states=parse_states(json!([{"entity_id":null},{"entity_id":"bad.id.more","state":"off","attributes":{}},{"entity_id":"group.test","state":"on","attributes":{"entity_id":["bad.id.more"]}}])).unwrap();
    assert_eq!(states.len(), 1);
    assert!(control::sensitive(&states[0], &states, &HashSet::new()));
}

#[test]
fn reject_unavailable_settings() {
    for (id, attrs, p) in [
        (
            "light.desk",
            json!({"supported_color_modes":["onoff"]}),
            json!({"brightness_percent":20}),
        ),
        (
            "light.desk",
            json!({"supported_color_modes":["brightness"]}),
            json!({"color":"red"}),
        ),
        (
            "climate.hall",
            json!({"hvac_modes":["heat"]}),
            json!({"hvac_mode":"cool"}),
        ),
    ] {
        let target = State {
            entity_id: id.into(),
            state: "off".into(),
            attributes: attrs,
        };
        assert!(control::check_settings(&target, &p)
            .unwrap_err()
            .starts_with("ERR_HOME_UNSUPPORTED"));
    }
}
