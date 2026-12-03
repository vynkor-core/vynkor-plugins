//! Action logic over any [`Nm`].

use std::time::Duration;

use serde_json::{json, Value};

use crate::wifi::model::{AccessPoint, SavedNetwork, Status, WifiError};
use crate::wifi::nm::Nm;

pub const ACTIONS: [&str; 7] = [
    "wifi_status",
    "wifi_scan",
    "wifi_known",
    "wifi_connect",
    "wifi_disconnect",
    "wifi_forget",
    "wifi_radio",
];

/// How long `wifi_connect` waits for NM to report the new link.
pub const CONNECT_WAIT: Duration = Duration::from_secs(25);

fn bad(m: impl Into<String>) -> WifiError {
    WifiError::BadParams(m.into())
}

fn ssid_param(p: &Value) -> Result<String, WifiError> {
    let s = p["ssid"].as_str().ok_or_else(|| bad("ssid is required"))?;
    if s.is_empty() || s.len() > 32 {
        return Err(bad("ssid must be 1-32 bytes"));
    }
    Ok(s.to_string())
}

/// Profiles for `ssid`, most recently used first.
fn profiles_for(saved: &[SavedNetwork], ssid: &str) -> Vec<SavedNetwork> {
    let mut v: Vec<SavedNetwork> = saved.iter().filter(|n| n.ssid == ssid).cloned().collect();
    v.sort_by_key(|a| std::cmp::Reverse(a.last_used));
    v
}

pub async fn handle(
    nm: &dyn Nm,
    action: &str,
    params: &[u8],
    wait: Duration,
) -> Result<Value, WifiError> {
    let p: Value = if params.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params).map_err(|e| bad(format!("invalid JSON: {e}")))?
    };
    if !p.is_object() {
        return Err(bad("params must be an object"));
    }
    match action {
        "wifi_status" => Ok(json!(nm.status().await?)),
        "wifi_scan" => {
            let rescan = match &p["rescan"] {
                Value::Null => true,
                Value::Bool(b) => *b,
                _ => return Err(bad("rescan must be a boolean")),
            };
            let aps = nm.scan(rescan).await?;
            let saved = nm.saved().await?;
            let current = nm.status().await?.ssid;
            Ok(json!({ "networks": networks(aps, &saved, current.as_deref()) }))
        }
        "wifi_known" => {
            let mut saved = nm.saved().await?;
            saved.sort_by_key(|a| std::cmp::Reverse(a.last_used));
            Ok(json!({ "networks": saved }))
        }
        "wifi_connect" => {
            let ssid = ssid_param(&p)?;
            let saved = nm.saved().await?;
            if let Some(net) = profiles_for(&saved, &ssid).into_iter().next() {
                nm.activate(&net).await?;
            } else {
                let aps = nm.scan(false).await?;
                let ap = aps
                    .into_iter()
                    .filter(|a| a.ssid == ssid)
                    .max_by_key(|a| a.strength)
                    .ok_or_else(|| {
                        WifiError::NotFound(format!("'{ssid}' is neither saved nor in range"))
                    })?;
                if ap.security != "open" && ap.security != "owe" {
                    return Err(WifiError::NeedsSecret(format!(
                        "'{ssid}' is {} and has no saved profile; add it once in your network settings \
                         (or `nmcli --ask device wifi connect '{ssid}'`) — this plugin never handles passphrases",
                        ap.security
                    )));
                }
                nm.connect_open(&ap).await?;
            }
            let st = wait_connected(nm, &ssid, wait).await?;
            Ok(json!({ "connected": true, "status": st }))
        }
        "wifi_disconnect" => {
            nm.disconnect().await?;
            Ok(json!({ "disconnected": true, "status": nm.status().await? }))
        }
        "wifi_forget" => {
            let ssid = ssid_param(&p)?;
            let profiles = profiles_for(&nm.saved().await?, &ssid);
            if profiles.is_empty() {
                return Err(WifiError::NotFound(format!(
                    "no saved profile for '{ssid}'"
                )));
            }
            for n in &profiles {
                nm.forget(n).await?;
            }
            Ok(json!({ "forgotten": profiles.len(), "ssid": ssid }))
        }
        "wifi_radio" => {
            let current = nm.status().await?;
            let on = match p["state"].as_str() {
                Some("on") => true,
                Some("off") => false,
                Some("toggle") | None => !current.radio_enabled,
                Some(other) => {
                    return Err(bad(format!(
                        "state must be on, off or toggle, got '{other}'"
                    )))
                }
            };
            if on && !current.hardware_enabled {
                return Err(WifiError::Backend(
                    "the hardware (rfkill) switch is off; software can't enable the radio".into(),
                ));
            }
            if on != current.radio_enabled {
                nm.set_radio(on).await?;
            }
            Ok(json!({ "radio_enabled": on }))
        }
        other => Err(bad(format!("unknown action: {other}"))),
    }
}

/// One entry per SSID (strongest AP), strongest first, with saved/current flags.
pub fn networks(
    aps: Vec<AccessPoint>,
    saved: &[SavedNetwork],
    current: Option<&str>,
) -> Vec<Value> {
    let mut best: Vec<AccessPoint> = Vec::new();
    for ap in aps {
        match best.iter_mut().find(|b| b.ssid == ap.ssid) {
            Some(b) if b.strength >= ap.strength => {}
            Some(b) => *b = ap,
            None => best.push(ap),
        }
    }
    best.sort_by(|a, b| b.strength.cmp(&a.strength).then(a.ssid.cmp(&b.ssid)));
    best.into_iter()
        .map(|ap| {
            let mut v = json!(ap);
            v["known"] = json!(saved.iter().any(|s| s.ssid == ap.ssid));
            v["in_use"] = json!(current == Some(ap.ssid.as_str()));
            v
        })
        .collect()
}

async fn wait_connected(nm: &dyn Nm, ssid: &str, wait: Duration) -> Result<Status, WifiError> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let st = nm.status().await?;
        if st.state == "connected" && st.ssid.as_deref() == Some(ssid) {
            return Ok(st);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(WifiError::Backend(format!(
                "NetworkManager did not connect to '{ssid}' (state: {}, current: {})",
                st.state,
                st.ssid.as_deref().unwrap_or("none")
            )));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        aps: Vec<AccessPoint>,
        saved: Mutex<Vec<SavedNetwork>>,
        status: Mutex<Option<Status>>,
        calls: Mutex<Vec<String>>,
        /// connect/activate succeed in NM's eyes.
        links: bool,
    }

    fn ap(ssid: &str, strength: u8, security: &str) -> AccessPoint {
        AccessPoint {
            ssid: ssid.into(),
            bssid: format!("aa:{strength:02}"),
            strength,
            frequency_mhz: 2412,
            security: security.into(),
            path: format!("/ap/{ssid}/{strength}"),
        }
    }

    fn saved(ssid: &str, last_used: u64) -> SavedNetwork {
        SavedNetwork {
            ssid: ssid.into(),
            name: ssid.into(),
            uuid: format!("u-{ssid}-{last_used}"),
            autoconnect: true,
            last_used,
            path: format!("/s/{ssid}/{last_used}"),
        }
    }

    fn st(ssid: Option<&str>, radio: bool) -> Status {
        Status {
            radio_enabled: radio,
            hardware_enabled: true,
            interface: Some("wlan0".into()),
            state: if ssid.is_some() {
                "connected"
            } else {
                "disconnected"
            }
            .into(),
            ssid: ssid.map(str::to_string),
            strength: ssid.map(|_| 70),
        }
    }

    impl Fake {
        fn log(&self, s: String) {
            self.calls.lock().unwrap().push(s);
        }
        fn link(&self, ssid: &str) {
            if self.links {
                *self.status.lock().unwrap() = Some(st(Some(ssid), true));
            }
        }
    }

    #[async_trait]
    impl Nm for Fake {
        async fn status(&self) -> Result<Status, WifiError> {
            Ok(self
                .status
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| st(None, true)))
        }
        async fn scan(&self, rescan: bool) -> Result<Vec<AccessPoint>, WifiError> {
            self.log(format!("scan {rescan}"));
            Ok(self.aps.clone())
        }
        async fn saved(&self) -> Result<Vec<SavedNetwork>, WifiError> {
            Ok(self.saved.lock().unwrap().clone())
        }
        async fn activate(&self, n: &SavedNetwork) -> Result<(), WifiError> {
            self.log(format!("activate {}", n.path));
            self.link(&n.ssid);
            Ok(())
        }
        async fn connect_open(&self, a: &AccessPoint) -> Result<(), WifiError> {
            self.log(format!("open {}", a.path));
            self.link(&a.ssid);
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), WifiError> {
            self.log("disconnect".into());
            *self.status.lock().unwrap() = Some(st(None, true));
            Ok(())
        }
        async fn forget(&self, n: &SavedNetwork) -> Result<(), WifiError> {
            self.log(format!("forget {}", n.path));
            self.saved.lock().unwrap().retain(|s| s.path != n.path);
            Ok(())
        }
        async fn set_radio(&self, on: bool) -> Result<(), WifiError> {
            self.log(format!("radio {on}"));
            Ok(())
        }
    }

    fn fake() -> Fake {
        Fake {
            aps: vec![
                ap("Home", 40, "wpa2"),
                ap("Home", 80, "wpa2"),
                ap("Cafe", 60, "open"),
                ap("Office", 90, "wpa3"),
            ],
            saved: Mutex::new(vec![saved("Home", 10), saved("Home", 99), saved("Old", 1)]),
            status: Mutex::new(Some(st(Some("Office"), true))),
            links: true,
            ..Default::default()
        }
    }

    async fn call(f: &Fake, action: &str, p: Value) -> Result<Value, WifiError> {
        handle(
            f,
            action,
            p.to_string().as_bytes(),
            Duration::from_millis(600),
        )
        .await
    }

    #[tokio::test]
    async fn scan_dedupes_marks_and_sorts() {
        let f = fake();
        let r = call(&f, "wifi_scan", json!({})).await.unwrap();
        let nets = r["networks"].as_array().unwrap();
        let names: Vec<&str> = nets.iter().map(|n| n["ssid"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["Office", "Home", "Cafe"]);
        assert_eq!(nets[1]["strength"], 80, "strongest AP per SSID");
        assert_eq!(nets[1]["known"], true);
        assert_eq!(nets[0]["in_use"], true);
        assert!(nets[0].get("path").is_none(), "D-Bus path stays internal");
        assert_eq!(f.calls.lock().unwrap()[0], "scan true");
    }

    #[tokio::test]
    async fn connect_prefers_the_latest_saved_profile() {
        let f = fake();
        let r = call(&f, "wifi_connect", json!({"ssid": "Home"}))
            .await
            .unwrap();
        assert_eq!(r["status"]["ssid"], "Home");
        assert_eq!(f.calls.lock().unwrap()[0], "activate /s/Home/99");
    }

    #[tokio::test]
    async fn connect_to_unsaved_open_network_works_but_secured_needs_a_profile() {
        let f = fake();
        call(&f, "wifi_connect", json!({"ssid": "Cafe"}))
            .await
            .unwrap();
        assert!(f
            .calls
            .lock()
            .unwrap()
            .contains(&"open /ap/Cafe/60".to_string()));
        let e = call(&f, "wifi_connect", json!({"ssid": "Office"}))
            .await
            .unwrap_err();
        assert!(matches!(e, WifiError::NeedsSecret(_)), "{e}");
        assert!(e.to_string().contains("never handles passphrases"));
        let e = call(&f, "wifi_connect", json!({"ssid": "Nowhere"}))
            .await
            .unwrap_err();
        assert!(matches!(e, WifiError::NotFound(_)));
    }

    #[tokio::test]
    async fn connect_reports_when_nm_never_links() {
        let mut f = fake();
        f.links = false;
        let e = call(&f, "wifi_connect", json!({"ssid": "Home"}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("did not connect"), "{e}");
    }

    #[tokio::test]
    async fn forget_removes_every_profile_for_the_ssid() {
        let f = fake();
        let r = call(&f, "wifi_forget", json!({"ssid": "Home"}))
            .await
            .unwrap();
        assert_eq!(r["forgotten"], 2);
        assert_eq!(f.saved.lock().unwrap().len(), 1);
        assert!(matches!(
            call(&f, "wifi_forget", json!({"ssid": "Home"})).await,
            Err(WifiError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn radio_and_params() {
        let f = fake();
        assert_eq!(
            call(&f, "wifi_radio", json!({"state": "on"}))
                .await
                .unwrap()["radio_enabled"],
            true
        );
        assert!(f.calls.lock().unwrap().is_empty(), "already on: no call");
        call(&f, "wifi_radio", json!({})).await.unwrap();
        assert_eq!(f.calls.lock().unwrap()[0], "radio false", "toggle");
        *f.status.lock().unwrap() = Some(Status {
            hardware_enabled: false,
            radio_enabled: false,
            ..st(None, false)
        });
        assert!(call(&f, "wifi_radio", json!({"state": "on"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("rfkill"));
        assert!(call(&f, "wifi_connect", json!({"ssid": ""})).await.is_err());
        assert!(call(&f, "wifi_connect", json!({"ssid": "x".repeat(33)}))
            .await
            .is_err());
        assert!(call(&f, "wifi_radio", json!({"state": "maybe"}))
            .await
            .is_err());
        assert!(call(&f, "wifi_nope", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn known_is_most_recent_first_without_secrets() {
        let f = fake();
        let r = call(&f, "wifi_known", json!({})).await.unwrap();
        assert_eq!(r["networks"][0]["last_used"], 99);
        let s = r.to_string();
        assert!(!s.contains("psk") && !s.contains("/s/"), "{s}");
    }
}
