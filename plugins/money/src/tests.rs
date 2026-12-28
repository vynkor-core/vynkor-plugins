use super::*;

fn response(next: i64) -> Value {
    json!({"status":200,"body":json!({"result":"success","base_code":"USD","time_last_update_unix":0,"time_next_update_unix":next,"rates":{"USD":1,"UZS":12345.67891,"JPY":150,"ZZZ":2}}).to_string()})
}
async fn no_request(_: Value) -> Result<Value, String> {
    panic!("unexpected HTTP request")
}
async fn offline(_: Value) -> Result<Value, String> {
    Err("private upstream details".into())
}

#[tokio::test]
async fn conversion_and_filtered_cache() {
    let mut cache = Cache::default();
    let result = cache
        .answer(
            "currency_convert",
            br#"{"from":"usd","to":"UZs","amount":"100"}"#,
            "EUR",
            0,
            async |req| {
                assert_eq!(req["url"], "https://open.er-api.com/v6/latest/USD");
                assert_eq!(req["method"], "GET");
                Ok(response(86400))
            },
        )
        .await
        .unwrap();
    assert_eq!(result["result"], "1234567.89");
    assert_eq!(result["rate_decimal"], "12345.67891");
    assert_eq!(result["date"], "1970-01-01");
    assert_eq!(result["source"], format!("{SOURCE}USD"));
    let filtered = cache
        .answer(
            "currency_rates",
            br#"{"symbols":["jpy"]}"#,
            "usd",
            86399,
            no_request,
        )
        .await
        .unwrap();
    assert_eq!(filtered["rates"], json!({"JPY":150}));
    assert_eq!(filtered["stale"], false);
    assert!(cache
        .answer("currency_rates", br#"{"base":"EUR"}"#, "USD", 1, offline)
        .await
        .is_err());
    assert!(cache
        .answer(
            "currency_rates",
            br#"{"symbols":["EUR"]}"#,
            "USD",
            1,
            no_request
        )
        .await
        .is_err());
    assert_eq!(
        cache
            .answer("currency_rates", b"{}", "USD", 86400, offline)
            .await
            .unwrap()["stale"],
        true
    );
}

#[tokio::test]
async fn minimum_hour_then_stale_until_week() {
    let mut cache = Cache::default();
    let all = cache
        .answer("currency_rates", b"{}", "USD", 0, async |_| {
            Ok(response(60))
        })
        .await
        .unwrap();
    assert_eq!(all["rates"].as_object().unwrap().len(), 3);
    cache
        .answer("currency_rates", b"{}", "USD", 3599, no_request)
        .await
        .unwrap();
    for bad in [
        json!({"status":503}),
        json!({"status":200,"body":"bad"}),
        response(-1),
    ] {
        assert_eq!(
            cache
                .answer("currency_rates", b"{}", "USD", 3600, async |_| Ok(bad))
                .await
                .unwrap()["stale"],
            true
        );
    }
    assert_eq!(
        cache
            .answer("currency_rates", b"{}", "USD", WEEK, offline)
            .await
            .unwrap()["stale"],
        true
    );
    assert_eq!(
        cache
            .answer("currency_rates", b"{}", "USD", WEEK + 1, offline)
            .await
            .unwrap_err(),
        UNAVAILABLE
    );
}

#[tokio::test]
async fn invalid_before_fetch() {
    for params in [
        json!({"base":"../"}),
        json!({"symbols":["zzz"]}),
        json!({"symbols":vec!["USD";31]}),
        json!({"symbols":"USD"}),
    ] {
        assert!(Cache::default()
            .answer(
                "currency_rates",
                params.to_string().as_bytes(),
                "USD",
                0,
                no_request
            )
            .await
            .is_err());
    }
    for token in [
        "-1",
        "NaN",
        r#""NaN""#,
        r#""-0.01""#,
        "1e99999",
        "1e-9",
        "1000000000000",
        "null",
        "true",
        r#""1.2.3""#,
    ] {
        let p = format!(r#"{{"from":"USD","to":"JPY","amount":{token}}}"#);
        assert!(Cache::default()
            .answer("currency_convert", p.as_bytes(), "USD", 0, no_request)
            .await
            .is_err());
    }
}

#[test]
fn decimal_rounding() {
    let raw = |s: &str| RawValue::from_string(s.to_string()).unwrap();
    for (a, r, to, expected) in [
        ("999999999999.99499999", "1", "USD", "999999999999.99"),
        ("1.005", "1", "USD", "1.01"),
        ("0", "1", "USD", "0.00"),
        ("1e-2", "50", "JPY", "1"),
        ("3", "0.0005", "KWD", "0.002"),
        ("1", "1e-10", "EUR", "0.00"),
    ] {
        assert_eq!(
            Decimal::amount(&raw(a))
                .unwrap()
                .convert(Decimal::rate(&raw(r)).unwrap(), to),
            expected
        );
    }
}

#[test]
fn measurements() {
    let run = |value: f64, from: &str, to: &str| {
        units::convert(
            json!({"value":value,"from":from,"to":to})
                .to_string()
                .as_bytes(),
        )
    };
    for (v, a, b, want) in [
        (1., "mi", "km", 1.609344),
        (1., "lb", "kg", 0.45359237),
        (32., "F", "C", 0.),
        (-40., "C", "F", -40.),
        (1., "gal", "L", 3.785411784),
        (1., "ha", "m²", 10000.),
        (36., "km/h", "m/s", 10.),
        (1., "MiB", "KB", 1048.576),
    ] {
        assert!((run(v, a, b).unwrap()["result"].as_f64().unwrap() - want).abs() < 1e-9);
    }
    for (v, a, b) in [
        (1., "m", "g"),
        (-1., "K", "C"),
        (2., "?", "m"),
        (1e308, "km", "mm"),
    ] {
        assert!(run(v, a, b).is_err());
    }
}

#[test]
fn shipped_actions() {
    let m: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    assert_eq!(
        m["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ACTIONS
    );
}

#[test]
fn ledger_and_trash() {
    let mut b = ledger::Book::default();
    let z = chrono_tz::Asia::Karachi;
    let mut run = |a: &str, p: Value| b.run(a, &p, "UZS", z, 0);
    assert_eq!(
        run(
            "expense_add",
            json!({"amount":"50000.01","category":"taxi"})
        )
        .unwrap()["amount_minor"],
        5000001
    );
    for (amount, c) in [
        ("0.001", "USD"),
        ("1.1", "JPY"),
        ("-5", "UZS"),
        ("0", "KWD"),
        ("1", "XYZ"),
    ] {
        assert!(run("expense_add", json!({"amount":amount,"currency":c})).is_err())
    }
    let p = serde_json::from_str(r#"{"amount":123456789012.345,"currency":"KWD","kind":"income"}"#)
        .unwrap();
    assert_eq!(
        run("expense_add", p).unwrap()["amount_minor"],
        123456789012345i64
    );
    run("expense_update", json!({"id":1,"amount":2,"note":"Ride"})).unwrap();
    assert_eq!(
        run("expense_list", json!({"query":"ride"})).unwrap()["total"],
        1
    );
    run(
        "budget_set",
        json!({"category":"taxi","currency":"UZS","amount":"10"}),
    )
    .unwrap();
    assert_eq!(
        run("budget_status", json!({})).unwrap()["budgets"][0]["remaining_minor"],
        800
    );
    run(
        "budget_set",
        json!({"category":"taxi","currency":"UZS","amount":0}),
    )
    .unwrap();
    assert_eq!(
        run("budget_status", json!({})).unwrap()["budgets"],
        json!([])
    );
    run("expense_delete", json!({"id":1})).unwrap();
    assert_eq!(run("expense_list", json!({})).unwrap()["total"], 1);
    run("expense_restore", json!({"id":1})).unwrap();
    run("expense_add", json!({"amount":1,"at_ms":-18000001})).unwrap();
    run("expense_add", json!({"amount":1,"at_ms":-18000000})).unwrap();
    let r = run("expense_summary", json!({"group_by":"day"})).unwrap();
    assert_eq!(r["groups"]["1970-01-01"]["UZS"]["expense"], 300);
    assert_eq!(r["totals"]["KWD"]["income"], 123456789012345i64);
    run("expense_delete", json!({"id":1})).unwrap();
    assert!(!b.purge(30 * 86400000 - 1));
    assert!(b.purge(30 * 86400000));
}
#[test]
fn csv_roundtrip() {
    let mut b = ledger::Book::default();
    let mut p = json!({"data":"Day;Sum;note\r\n01/02/2024;1,23;\" =2;\nabc\"\"!\"","mapping":{"date":"Day","amount":"Sum"},"date_format":"%d/%m/%Y"});
    let z = chrono_tz::UTC;
    assert_eq!(csv::import(&mut b, &p, "USD", z).unwrap()["accepted"], 1);
    assert!(b.rows.is_empty());
    p["dry_run"] = json!(false);
    csv::import(&mut b, &p, "USD", z).unwrap();
    assert_eq!(csv::import(&mut b, &p, "USD", z).unwrap()["duplicates"], 1);
    let data = csv::export(b.rows.iter().collect());
    assert!(data.contains("' =2"));
    csv::import(&mut b, &json!({"data":data,"dry_run":false}), "USD", z).unwrap();
    assert_eq!(b.rows[1].amount_minor, 123);
    assert_eq!(
        csv::import(
            &mut b,
            &json!({"data":"at_ms\tamount\n1\t2\n1\t2"}),
            "USD",
            z
        )
        .unwrap()["duplicates"],
        1
    );
    for data in [
        "date,amount\n1,2",
        "at_ms,amount\n1,\"2",
        "at_ms,amount\n1,2,3",
    ] {
        assert!(csv::import(&mut b, &json!({"data":data}), "USD", z).is_err())
    }
}
#[test]
fn reference_summary() {
    let t = decode(response(3600), "USD", 0).unwrap();
    let info = json!({"stale":true,"date":"1970-01-01","source":SOURCE});
    let mut totals = json!({"JPY":{"expense":150,"income":0},"USD":{"expense":10,"income":30}});
    let v = ledger::approx(&totals, "USD", &t, &info).unwrap();
    assert_eq!(v["expense_minor"], "110");
    assert_eq!(v["stale"], true);
    totals["EUR"] = json!({"expense":1,"income":0});
    assert!(ledger::approx(&totals, "USD", &t, &info).is_none());
}
