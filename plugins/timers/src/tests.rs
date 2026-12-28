use super::*;
use chrono_tz::{America::New_York, UTC};
use vynkor_plugin_runtime::testing;
use vynkor_sdk::proto::envelope::Payload;

fn ms(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap()
        .timestamp_millis()
}

#[test]
fn strict_inputs() {
    let mut s = State::default();
    for (a, p) in [
        ("timer_set", json!({"seconds":0})),
        ("timer_set", json!({"seconds":604801})),
        ("timer_set", json!({"seconds":0.5})),
        ("timer_set", json!({"seconds":5,"label":"x".repeat(513)})),
        ("alarm_set", json!({"time":"8:00"})),
        ("alarm_set", json!({"time":"24:00"})),
        ("alarm_set", json!({"time":"08:00","days":[]})),
        ("alarm_set", json!({"time":"08:00","days":["fri","fri"]})),
        ("alarm_set", json!({"time":"08:00","days":["six"]})),
        ("alarm_set", json!({"time":"08:00","date":"2027-02-29"})),
        ("alarm_set", json!({"time":"08:00","date":"1969-12-31"})),
        (
            "alarm_set",
            json!({"time":"08:00","date":"2027-01-01","days":["sat"]}),
        ),
        ("timer_cancel", json!({})),
        ("timer_cancel", json!({"all":true,"id":1})),
        ("timer_cancel", json!({"all":false})),
        ("timer_stop", json!({})),
        ("timer_snooze", json!({})),
        ("timer_list", json!({"extra":true})),
    ] {
        assert!(s
            .apply(a, p, UTC, 0)
            .unwrap_err()
            .starts_with("ERR_TIMERS_"));
    }
}

#[test]
fn deadlines_snooze_and_cancel() {
    let mut s = State::default();
    for seconds in [604800, 1, 1] {
        s.apply(
            "timer_set",
            json!({"seconds":seconds,"label":"чай"}),
            UTC,
            0,
        )
        .unwrap();
    }
    assert_eq!(s.deadline(), Some(1000));
    let first = &s.apply("timer_list", json!({}), UTC, 999).unwrap()["timers"][0];
    assert_eq!(first["remaining_seconds"], 1);
    assert_eq!(first["label"], "чай");
    assert_eq!(s.due(UTC, 1000, 60000).unwrap().len(), 2);
    assert!(s.apply("timer_stop", json!({}), UTC, 1000).is_err());
    s.apply("timer_stop", json!({"id":2}), UTC, 1000).unwrap();
    for n in [0, 121] {
        assert!(s
            .apply("timer_snooze", json!({"minutes":n}), UTC, 1000)
            .is_err())
    }
    s.apply("timer_snooze", json!({}), UTC, 1000).unwrap();
    assert_eq!(s.deadline(), Some(541000));
    assert!(!s.ringing());
    s.due(UTC, 541000, 1000).unwrap();
    assert!(s.ringing());
    s.due(UTC, 542000, 1000).unwrap();
    assert_eq!(s.deadline(), Some(604800000));
    for count in [1, 0] {
        assert_eq!(
            s.apply("timer_cancel", json!({"id":1}), UTC, 542000)
                .unwrap()["cancelled"],
            count
        )
    }
}

#[test]
fn downtime_and_restart() {
    let mut s = State::default();
    for seconds in [1, 2] {
        s.apply("timer_set", json!({"seconds":seconds}), UTC, 0)
            .unwrap();
    }
    s.apply("alarm_set", json!({"time":"00:01","days":["thu"]}), UTC, 0)
        .unwrap();
    let mut s: State = serde_json::from_value(json!(s)).unwrap();
    let events = s.due(UTC, 302000, 60000).unwrap();
    // The countdown due at 1 s is over five minutes late, the others still ring.
    let missed: Vec<_> = events.iter().map(|e| e["missed"] == true).collect();
    assert_eq!(missed, [true, false, false]);
    assert_eq!(events[0]["ringing"], false);
    assert!(s.due(UTC, 303000, 60000).unwrap().is_empty());
    for id in [2, 3] {
        s.apply("timer_stop", json!({"id":id}), UTC, 303000)
            .unwrap();
    }
    assert_eq!(s.deadline(), Some(604860000));
    assert_eq!(
        s.apply("timer_cancel", json!({"all":true}), UTC, 303000)
            .unwrap()["cancelled"],
        1
    );
    assert_eq!(s.deadline(), None);
}

#[test]
fn late_weekly_alarm_is_reported_once_and_rearmed() {
    let mut s = State::default();
    s.apply("alarm_set", json!({"time":"00:01","days":["thu"]}), UTC, 0)
        .unwrap();
    let events = s.due(UTC, 3600000, 60000).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["missed"], true);
    assert!(!s.ringing());
    assert_eq!(s.deadline(), Some(604860000));
    assert!(s.due(UTC, 3601000, 60000).unwrap().is_empty());
}

#[test]
fn local_gap_fold_and_next_day() {
    let mut s = State::default();
    let tz = New_York;
    let now = ms("2026-03-08T06:00:00Z");
    let gap = s
        .apply(
            "alarm_set",
            json!({"time":"02:30","date":"2026-03-08"}),
            tz,
            now,
        )
        .unwrap();
    assert_eq!(gap["local_time"], "2026-03-08T03:00:00-04:00");
    let next = s
        .apply("alarm_set", json!({"time":"01:00"}), tz, now)
        .unwrap();
    assert_eq!(next["local_time"], "2026-03-09T01:00:00-04:00");
    let mut s = State::default();
    let first = ms("2026-11-01T05:30:00Z");
    s.apply(
        "alarm_set",
        json!({"time":"01:30","days":["sun"]}),
        tz,
        first - 1,
    )
    .unwrap();
    assert_eq!(s.due(tz, first, 60000).unwrap().len(), 1);
    s.apply("timer_snooze", json!({"minutes":1}), tz, first)
        .unwrap();
    s.due(tz, first + 60000, 60000).unwrap();
    s.apply("timer_stop", json!({}), tz, first + 60000).unwrap();
    assert_eq!(s.deadline(), Some(ms("2026-11-08T06:30:00Z")));
    assert!(s.due(tz, first + 3600000, 60000).unwrap().is_empty());
}

#[test]
fn wav_header() {
    let data = STANDARD.decode(tone()).unwrap();
    assert_eq!(&data[..4], b"RIFF");
    assert_eq!(&data[8..16], b"WAVEfmt ");
    assert_eq!(data.len(), 4044);
    assert!(data[44..].iter().any(|b| *b != 0));
}

#[tokio::test]
async fn restored_timer_fires_with_missing_provider() {
    for missing in ["notify_send", "sound_play"] {
        let (client, mut peer) = testing::pair();
        let task = tokio::spawn(async move { serve(client, UTC, 60000).await.unwrap() });
        let reg = peer.accept_registration().await;
        assert_eq!(reg.plugin_id, "timers");
        let mut s = State::default();
        s.apply(
            "timer_set",
            json!({"seconds":1}),
            UTC,
            Utc::now().timestamp_millis() - 2000,
        )
        .unwrap();
        let mut db = json!({"schema_version":1,"timers":s});
        let mut calls = vec![];
        for _ in 0..10 {
            let r = peer
                .call("timer_list", json!({}), |req| {
                    let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                    let key = p["key"].as_str().unwrap_or_default();
                    Some(match req.action.as_str() {
                        "db_get" => Ok(json!({"found":true,"value":db[key]})),
                        "db_set" => {
                            db[key] = p["value"].clone();
                            Ok(json!({}))
                        }
                        a => {
                            calls.push(a.to_owned());
                            if a == missing {
                                Err("missing".into())
                            } else {
                                Ok(json!({}))
                            }
                        }
                    })
                })
                .await
                .unwrap();
            assert_eq!(r["timers"][0]["ringing"], true);
            if calls.len() >= 2 {
                break;
            }
        }
        for a in ["notify_send", "sound_play"] {
            assert!(calls.iter().any(|c| c == a))
        }
        assert!(peer.take_other().iter().any(|e|matches!(&e.payload,Some(Payload::EventPublish(p)) if p.event_type=="plugin.timers.fired")));
        peer.shutdown().await;
        task.await.unwrap();
    }
}

#[test]
fn weekly_timeout_rearms_across_dst() {
    let mut s = State::default();
    let friday = ms("2026-03-06T12:30:00Z");
    let monday = ms("2026-03-09T11:30:00Z");
    s.apply(
        "alarm_set",
        json!({"time":"07:30","days":["mon","tue","wed","thu","fri"]}),
        New_York,
        friday - 1,
    )
    .unwrap();
    assert_eq!(s.deadline(), Some(friday));
    s.due(New_York, friday, 60000).unwrap();
    let mut restored: State = serde_json::from_value(json!(s)).unwrap();
    assert!(restored
        .due(New_York, friday + 1000, 60000)
        .unwrap()
        .is_empty());
    assert_eq!(restored.deadline(), Some(friday + 60000));
    restored.due(New_York, friday + 60000, 60000).unwrap();
    assert_eq!(restored.deadline(), Some(monday));
}

#[tokio::test]
async fn setting_says_when_nothing_can_ring() {
    for audible in [true, false] {
        let (client, mut peer) = testing::pair();
        let task = tokio::spawn(async move { serve(client, UTC, 60000).await.unwrap() });
        peer.accept_registration().await;
        let mut db = json!({"schema_version":1});
        let r = peer
            .call("timer_set", json!({"seconds":600}), |req| {
                let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                let key = p["key"].as_str().unwrap_or_default().to_owned();
                Some(match req.action.as_str() {
                    "db_get" => Ok(json!({"found":db.get(&key).is_some(),"value":db[&key]})),
                    "db_set" => {
                        db[&key] = p["value"].clone();
                        Ok(json!({}))
                    }
                    "sound_status" if audible => Ok(json!({"playing":[]})),
                    a => Err(format!("no provider for {a}")),
                })
            })
            .await
            .unwrap();
        assert_eq!(r["kind"], "timer");
        assert_eq!(r["warning"].is_string(), !audible, "{r}");
        peer.shutdown().await;
        task.await.unwrap();
    }
}
