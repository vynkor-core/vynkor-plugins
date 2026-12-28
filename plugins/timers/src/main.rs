mod model;

use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use chrono_tz::Tz;
use model::{Result, State};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, Notify};
use vynkor_plugin_runtime::{Handler, Kernel, Registration};
use vynkor_plugin_schema::{check, Step, KV_KEY};
use vynkor_sdk::{proto::PluginManifest, VynkorClient};

const DB: &str = "ERR_TIMERS_DATABASE: check database availability and stored timers";
const SILENT: &str =
    "It is set but will make no sound: the `sound` plugin is not running. Tell the person.";
const VERSION: &str = env!("CARGO_PKG_VERSION");
// The sleep clock stops while a laptop is suspended and ignores clock changes,
// so the wall clock is read again at least this often.
const RECHECK: Duration = Duration::from_secs(15);

fn tone() -> String {
    // Mono PCM, 8 kHz, 16-bit, 250 ms with a short fade at both ends.
    let mut wav = b"RIFF".to_vec();
    wav.extend(4036u32.to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend([1, 0, 1, 0]);
    wav.extend(8000u32.to_le_bytes());
    wav.extend(16000u32.to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend(4000u32.to_le_bytes());
    for i in 0..2000 {
        let phase = std::f32::consts::TAU * 880. * i as f32 / 8000.;
        let gain = i.min(1999 - i).min(80) as f32 * 150.;
        wav.extend(((phase.sin() * gain) as i16).to_le_bytes());
    }
    STANDARD.encode(wav)
}

struct Timers {
    kernel: Kernel,
    tz: Tz,
    ring_ms: i64,
    state: Mutex<Option<State>>,
    changed: Notify,
}

impl Timers {
    async fn get(&self, key: &str) -> Result<Option<Value>> {
        let row = self
            .kernel
            .call("db_get", json!({"key":key}), 3000)
            .await
            .map_err(|_| DB)?;
        match row["found"].as_bool() {
            Some(false) => Ok(None),
            Some(true) => row.get("value").cloned().map(Some).ok_or(DB.into()),
            None => Err(DB.into()),
        }
    }
    async fn put(&self, key: &str, value: Value) -> Result<()> {
        self.kernel
            .call("db_set", json!({"key":key,"value":value}), 3000)
            .await
            .map_err(|_| DB)?;
        Ok(())
    }
    async fn load(&self) -> Result<State> {
        let version = self
            .get(KV_KEY)
            .await?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| DB)?;
        if let Step::Migrate { .. } =
            check("timers", version, 1).map_err(|e| format!("ERR_TIMERS_SCHEMA: {e}"))?
        {
            self.put(KV_KEY, json!(1)).await?;
        }
        match self.get("timers").await? {
            Some(v) => serde_json::from_value(v).map_err(|_| DB.into()),
            None => Ok(State::default()),
        }
    }
    // Serialize changes and deadline transitions. Deliver only committed firings.
    async fn update(&self, request: Option<(&str, Value)>) -> Result<(Value, Option<i64>, bool)> {
        let mut guard = self.state.lock().await;
        let restart = guard.is_none();
        let loaded;
        let current = match guard.as_ref() {
            Some(s) => s,
            None => {
                loaded = self.load().await?;
                &loaded
            }
        };
        let now = Utc::now().timestamp_millis();
        let deadline = current.deadline();
        if !restart && request.is_none() && deadline.is_none_or(|at| at > now) {
            return Ok((Value::Null, deadline, current.ringing()));
        }
        let mut state = current.clone();
        let events = state.due(self.tz, now, self.ring_ms)?;
        let wake = request.is_some();
        let reply = match request {
            Some((action, p)) => state.apply(action, p, self.tz, now)?,
            None => Value::Null,
        };
        if current != &state {
            self.put("timers", json!(state)).await?;
            if wake {
                self.changed.notify_one()
            }
        }
        let result = (reply, state.deadline(), state.ringing());
        *guard = Some(state);
        for event in events {
            self.kernel.publish("plugin.timers.fired", &event);
            let kernel = self.kernel.clone();
            tokio::spawn(async move {
                let title = if event["missed"] == true {
                    "Missed"
                } else {
                    "Time's up"
                };
                let message = format!(
                    "{}: {} {}",
                    title,
                    event["kind"].as_str().unwrap_or_default(),
                    event["label"].as_str().unwrap_or_default()
                );
                let _ = kernel
                    .call("notify_send", json!({"message":message}), 3000)
                    .await;
            });
        }
        Ok(result)
    }

    async fn run(&self) {
        let clip = json!({"format":"wav","data_base64":tone()});
        let mut pulse = 0;
        loop {
            let wait = match self.update(None).await {
                Ok((_, deadline, ringing)) => {
                    let now = Utc::now().timestamp_millis();
                    let Some(mut at) = deadline else {
                        pulse = 0;
                        self.changed.notified().await;
                        continue;
                    };
                    if ringing {
                        if pulse <= now {
                            let kernel = self.kernel.clone();
                            let data = clip.clone();
                            tokio::spawn(async move {
                                let _ = kernel.call("sound_play", data, 1000).await;
                            });
                            pulse = now + 1000;
                        }
                        at = at.min(pulse);
                    } else {
                        pulse = 0
                    }
                    Duration::from_millis(at.saturating_sub(now).max(0) as u64).min(RECHECK)
                }
                Err(e) => {
                    eprintln!("{e}");
                    Duration::from_secs(5)
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {},
                _ = self.changed.notified() => {},
            }
        }
    }
}

#[async_trait::async_trait]
impl Handler for Timers {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value> {
        if action == "timers_status" {
            let ready = self.state.try_lock().is_ok_and(|s| s.is_some());
            let detail = if ready { "" } else { "Loading or busy" };
            return Ok(json!({
                "version": VERSION, "ok": ready, "timezone": self.tz.name(),
                "checks": [{"name": "database", "ok": ready, "detail": detail}]
            }));
        }
        let p = if params.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(params).map_err(|_| "ERR_TIMERS_INPUT: send a JSON object")?
        };
        let mut reply = self.update(Some((action, p))).await?.0;
        // The person must hear now, not at the hour, that nothing can ring.
        if matches!(action, "timer_set" | "alarm_set" | "timer_snooze")
            && (self.kernel.call("sound_status", json!({}), 1500).await).is_err()
        {
            reply["warning"] = json!(SILENT);
        }
        Ok(reply)
    }
}

async fn serve(
    client: VynkorClient,
    tz: Tz,
    ring_ms: i64,
) -> std::result::Result<(), vynkor_sdk::VynkorError> {
    let registration = Registration {
        plugin_id: "timers",
        version: VERSION,
        manifest: PluginManifest {
            permissions: [
                "PERMISSION_STORAGE",
                "PERMISSION_NOTIFY",
                "PERMISSION_AUDIO",
                "PERMISSION_EVENT_PUBLISH",
            ]
            .map(String::from)
            .to_vec(),
            actions: [
                "timers_status",
                "timer_set",
                "alarm_set",
                "timer_list",
                "timer_cancel",
                "timer_snooze",
                "timer_stop",
            ]
            .map(String::from)
            .to_vec(),
            action_specs: vynkor_plugin_manifest::action_specs(),
            ..Default::default()
        },
    };
    vynkor_plugin_runtime::serve(client, registration, |kernel| {
        let app = Arc::new(Timers {
            kernel,
            tz,
            ring_ms,
            state: Mutex::new(None),
            changed: Notify::new(),
        });
        let worker = app.clone();
        tokio::spawn(async move { worker.run().await });
        app
    })
    .await?
    .exit()
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let tz = std::env::var("TIMERS_PLUGIN_TIMEZONE")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| iana_time_zone::get_timezone().ok())
        .and_then(|s| s.parse().ok())
        .ok_or("ERR_TIMERS_ZONE: set TIMERS_PLUGIN_TIMEZONE to an IANA zone")?;
    let seconds = std::env::var("TIMERS_PLUGIN_RING_SECS")
        .unwrap_or_else(|_| "60".into())
        .parse::<u32>()
        .ok()
        .filter(|s| *s > 0)
        .ok_or("ERR_TIMERS_CONFIG: set TIMERS_PLUGIN_RING_SECS to positive whole seconds")?;
    serve(
        VynkorClient::connect_from_env().await?,
        tz,
        i64::from(seconds) * 1000,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
