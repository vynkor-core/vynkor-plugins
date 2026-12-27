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
        "http://[fd00::123]",
        "https://ha.example",
    ] {
        assert!(api::origin(u).is_ok())
    }
    for u in [
        "http://127.0.0.1",
        "http://8.8.8.8",
        "http://[::ffff:8.8.8.8]",
        "http://ha.local.example",
        "http://ha.lan",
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
    let err = select(&states, &Areas::new(), &json!({"name":"лампа"}), false)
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
            json!({"action":"set","color":"#ff0080","brightness_percent":0}),
            "light/turn_on",
            json!({"rgb_color":[255,0,128],"brightness_pct":0}),
        ),
        (
            "media_player",
            json!({"action":"set","volume_percent":42}),
            "media_player/volume_set",
            json!({"volume_level":0.42}),
        ),
        (
            "climate",
            json!({"action":"set","hvac_mode":"heat"}),
            "climate/set_hvac_mode",
            json!({"hvac_mode":"heat"}),
        ),
        (
            "cover",
            json!({"action":"set","position_percent":100}),
            "cover/set_cover_position",
            json!({"position":100}),
        ),
        ("lock", json!({"action":"off"}), "lock/unlock", json!({})),
    ] {
        assert_eq!(control::service(domain, &opts).unwrap(), (path, expected))
    }
    for p in [
        json!({"action":"set"}),
        json!({"action":"set","brightness_percent":101}),
        json!({"action":"on","color":"#€abc"}),
        json!({"action":"on","color":"red","color_temp_kelvin":3000}),
        json!({"action":"on","service":"lock.unlock"}),
        json!({"action":"toggle","temperature":12}),
    ] {
        assert!(control::service("light", &p).is_err())
    }
    assert!(control::service("automation", &json!({"action":"on"})).is_err());
}

#[test]
fn history_bounds_and_sampling() {
    let now = "2026-01-01T01:00:00Z".parse().unwrap();
    assert_eq!(
        history_path("sensor.x", 2, now),
        "history/period/2025-12-31T23:00:00Z?filter_entity_id=sensor.x&no_attributes"
    );
    let m: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    let spec = m["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "ha_history")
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
    let (client, mut kernel) = runtime::testing::pair();
    tokio::spawn(async move {
        serve(
            client,
            "https://ha.example".into(),
            "TEST".into(),
            String::new(),
        )
        .await
        .unwrap()
    });
    assert_eq!(
        kernel.accept_registration().await.plugin_id,
        "home-assistant"
    );
    let mut templates = 0;
    let mut writes = 0;
    let mut answer = |req: &vynkor_sdk::proto::ActionRequest| {
        let p: Value = serde_json::from_slice(&req.params_json).unwrap();
        if req.action == "secret_get" {
            assert_eq!(p["name"], "TEST");
            return Some(Ok(json!({"found":true,"value":"fake"})));
        }
        assert_eq!(req.action, "http_request");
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
                if writes > 0 {
                    list[3]["state"] = json!("opening")
                }
                list
            }
            "template" => {
                templates += 1;
                json!({"cover.blind":"Hall","cover.door":"Hall"})
            }
            "services/cover/open_cover" => {
                assert_eq!(p["method"], "POST");
                assert_eq!(
                    serde_json::from_str::<Value>(p["body"].as_str().unwrap()).unwrap(),
                    json!({"entity_id":["cover.blind","cover.door"]})
                );
                writes += 1;
                json!([])
            }
            _ => panic!("unexpected endpoint"),
        };
        Some(Ok(
            json!({"status":200,"body":body.to_string(),"body_encoding":"utf8"}),
        ))
    };
    let params = json!({"area":"hall","domain":"cover","action":"open"});
    for p in [
        params.clone(),
        json!({"entity":"group.outer","action":"on"}),
        json!({"entity":"script.start","action":"on"}),
    ] {
        assert!(kernel
            .call("ha_control", p, &mut answer)
            .await
            .unwrap_err()
            .contains("ha_control_confirmed"));
    }
    let result = kernel
        .call("ha_control_confirmed", params, &mut answer)
        .await
        .unwrap();
    assert_eq!(result["states"][1]["state"], "opening");
    assert_eq!((templates, writes), (1, 1));
}

#[test]
fn manifest_confirmation_and_input_boundaries() {
    let m: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    let specs = vynkor_plugin_manifest::specs_from_manifest(&m);
    for name in ["ha_scene_run", "ha_control_confirmed"] {
        assert!(specs
            .iter()
            .any(|s| s.name == name && s.requires_confirmation));
    }
    let spec = m["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "ha_control")
        .unwrap();
    for p in [
        json!({"entity":"light.a","action":"on","token":"fake"}),
        json!({"entity":"light.a","action":"turn_on"}),
        json!({"entity":"light.a","action":"on","service":"switch.turn_on"}),
        json!({"entity":"light.a","action":"on","brightness_percent":-1}),
    ] {
        assert!(validate(&spec["input"], &p).is_err());
    }
}
