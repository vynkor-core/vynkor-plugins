//! Local host queries and controls.
pub mod backends;
pub mod brightness;
#[cfg(target_os = "linux")]
mod close;
pub mod detect;
pub mod error;
mod host;
pub mod info;
#[cfg(target_os = "linux")]
pub mod lock;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod macos_parse;
pub mod power;
#[cfg(target_os = "linux")]
pub mod power_profile;
pub mod request;
pub mod runner;
#[cfg(target_os = "linux")]
pub mod upower;
pub mod volume;

use std::sync::Arc;

use serde_json::json;
use vynkor_sdk::proto::{envelope, ActionResponse, ActionStatus, Envelope, PluginManifest};
use vynkor_sdk::{Plugin, VynkorError};

use crate::backends::SystemBackends;
use crate::error::SystemError;
use crate::request::SysRequest;

pub const PLUGIN_ID: &str = "system";
pub const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Actions this plugin serves; must stay in sync with `plugin.json` and the
/// kernel refuses ambiguous manifest declarations anyway.
pub const ACTIONS: &[&str] = &[
    "sys_info",
    "sys_battery",
    "sys_procs",
    "sys_volume",
    "sys_volume_set",
    "sys_volume_mute",
    "sys_brightness",
    "sys_brightness_set",
    "sys_lock",
    "sys_power_profile",
    "sys_power_profile_set",
    "sys_power",
    "sys_power_status",
    "sys_power_cancel",
    "sys_app_close",
    "sys_top",
    "sys_disks",
    "sys_volume_step",
    "sys_brightness_step",
    "sys_mic",
    "sys_mic_mute",
    "system_status",
];

/// Dispatch one action to its backend.
///
/// Raw params cross into typed values exactly once (`request::parse`);
/// every rejection names the offending field.
pub async fn handle_action(
    action: &str,
    params_json: &[u8],
    be: &SystemBackends,
) -> Result<serde_json::Value, SystemError> {
    if action == "system_status" {
        return Ok(serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}));
    }
    match request::parse(action, params_json)? {
        SysRequest::Power { action, minutes } => {
            require(be.logind.as_ref(), "Linux systemd-logind")?
                .schedule(action, minutes)
                .await
        }
        SysRequest::Top { cpu, limit } => Ok(host::top(cpu, limit).await),
        #[cfg(target_os = "linux")]
        SysRequest::Close { pid, name } => close::close(pid, &name),
        #[cfg(not(target_os = "linux"))]
        SysRequest::Close { .. } => Err(SystemError::NotSupported("Linux pidfd process close")),
        SysRequest::Step { delta } => {
            let adjust = |percent: u32| (i64::from(percent) + delta).clamp(0, 100) as u8;
            if action == "sys_volume_step" {
                let vol = require(be.volume.as_ref(), "volume (install wpctl or pactl)")?;
                let target = adjust(vol.get().await?.percent);
                Ok(volume_json(vol.set(target).await?))
            } else {
                let screen = require(be.brightness.as_ref(), "brightness")?;
                let target = adjust(screen.get().await?.into());
                Ok(json!({"percent":screen.set(target).await?}))
            }
        }
        SysRequest::NoParams => handle_get(action, be).await,
        SysRequest::VolumeSet { percent } => {
            let v = require(be.volume.as_ref(), "volume")?.set(percent).await?;
            encode(volume_json(v))
        }
        SysRequest::VolumeMute { mode } => {
            let audio = if action == "sys_mic_mute" {
                require(be.mic.as_ref(), "microphone (install wpctl or pactl)")?
            } else {
                require(be.volume.as_ref(), "volume")?
            };
            let v = audio.mute(mode).await?;
            encode(volume_json(v))
        }
        SysRequest::BrightnessSet { percent } => {
            let percent = require(be.brightness.as_ref(), "brightness")?
                .set(percent)
                .await?;
            encode(json!({ "percent": percent }))
        }
        SysRequest::PowerProfileSet { profile } => {
            let state = require(be.power.as_ref(), "power-profiles-daemon")?
                .set(profile)
                .await?;
            encode(serde_json::to_value(state).map_err(encode_err)?)
        }
    }
}

async fn handle_get(action: &str, be: &SystemBackends) -> Result<serde_json::Value, SystemError> {
    match action {
        "sys_disks" => Ok(host::disks()),
        "sys_power_status" => Ok(require(be.logind.as_ref(), "Linux systemd-logind")?
            .status()
            .await),
        "sys_power_cancel" => Ok(require(be.logind.as_ref(), "Linux systemd-logind")?
            .cancel()
            .await),
        "sys_mic" => Ok(volume_json(
            require(be.mic.as_ref(), "microphone (install wpctl or pactl)")?
                .get()
                .await?,
        )),
        "sys_info" => encode(info::sys_info()),
        "sys_procs" => encode(info::sys_procs()),
        "sys_battery" => {
            let s = require(be.battery.as_ref(), "battery")?.status().await?;
            encode(json!({
                "percent": s.percent,
                "state": s.state.as_str(),
                "time_to_empty_s": s.time_to_empty_s,
                "time_to_full_s": s.time_to_full_s,
            }))
        }
        "sys_volume" => {
            let s = require(be.volume.as_ref(), "volume")?.get().await?;
            encode(volume_json(s))
        }
        "sys_brightness" => {
            let percent = require(be.brightness.as_ref(), "brightness")?.get().await?;
            encode(json!({ "percent": percent }))
        }
        "sys_power_profile" => {
            let s = require(be.power.as_ref(), "power-profiles-daemon")?
                .get()
                .await?;
            encode(serde_json::to_value(s).map_err(encode_err)?)
        }
        "sys_lock" => {
            require(be.lock.as_ref(), "session-lock")?.lock().await?;
            encode(json!({ "ok": true }))
        }
        // request::parse already validated membership against ACTIONS.
        other => Err(SystemError::UnknownAction(other.to_string())),
    }
}

fn volume_json(s: backends::VolumeStatus) -> serde_json::Value {
    json!({ "percent": s.percent, "muted": s.muted })
}

fn require<'a, T>(slot: Option<&'a T>, capability: &'static str) -> Result<&'a T, SystemError> {
    slot.ok_or(SystemError::NotSupported(capability))
}

fn encode(v: impl serde::Serialize) -> Result<serde_json::Value, SystemError> {
    serde_json::to_value(v).map_err(encode_err)
}

fn encode_err(e: serde_json::Error) -> SystemError {
    SystemError::Backend(format!("encode response: {e}"))
}

/// The SDK-facing plugin: stock serve loop, dispatch above.
/// Lives in the lib so integration tests can drive it over a socket pair.
pub struct SystemPlugin {
    pub backends: Arc<SystemBackends>,
}

impl SystemPlugin {
    pub fn new(backends: Arc<SystemBackends>) -> Self {
        Self { backends }
    }
}

impl Plugin for SystemPlugin {
    fn id(&self) -> &str {
        PLUGIN_ID
    }

    fn version(&self) -> &str {
        PLUGIN_VERSION
    }

    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            // Broad access by design — keep strict (root ROADMAP): this is
            // the one permission covering local system state queries and controls.
            permissions: vec!["PERMISSION_SYSTEM".into()],
            actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
            action_specs: vynkor_plugin_manifest::action_specs(),
            ..Default::default()
        }
    }

    async fn on_message(&mut self, envelope: Envelope) -> Result<Option<Envelope>, VynkorError> {
        let Some(envelope::Payload::ActionRequest(req)) = envelope.payload else {
            return Ok(None);
        };
        let reply = match handle_action(&req.action, &req.params_json, &self.backends).await {
            Ok(value) => ActionResponse {
                action_id: req.action_id,
                status: ActionStatus::ActionOk as i32,
                data_json: value.to_string().into_bytes(),
                error: String::new(),
            },
            Err(e) => {
                let not_found = e.code().as_str() == "ERR_SYS_NOT_FOUND";
                ActionResponse {
                    action_id: req.action_id,
                    status: if not_found {
                        ActionStatus::ActionNotFound as i32
                    } else {
                        ActionStatus::ActionError as i32
                    },
                    data_json: Vec::new(),
                    error: e.to_string(),
                }
            }
        };
        Ok(Some(Envelope {
            payload: Some(envelope::Payload::ActionResponse(reply)),
            ..Default::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::{Battery, BatteryState, BatteryStatus, Volume, VolumeStatus};
    use std::sync::Arc;

    struct FakeBattery;
    #[async_trait::async_trait]
    impl Battery for FakeBattery {
        async fn status(&self) -> Result<BatteryStatus, SystemError> {
            Ok(BatteryStatus {
                percent: 87.5,
                state: BatteryState::Discharging,
                time_to_empty_s: Some(4210),
                time_to_full_s: None,
            })
        }
    }

    struct FakeVolume;
    #[async_trait::async_trait]
    impl Volume for FakeVolume {
        async fn get(&self) -> Result<VolumeStatus, SystemError> {
            Ok(VolumeStatus {
                percent: 42,
                muted: false,
            })
        }

        async fn set(&self, percent: u8) -> Result<VolumeStatus, SystemError> {
            Ok(VolumeStatus {
                percent: u32::from(percent),
                muted: false,
            })
        }

        async fn mute(&self, mode: crate::request::MuteMode) -> Result<VolumeStatus, SystemError> {
            Ok(VolumeStatus {
                percent: 42,
                muted: mode == crate::request::MuteMode::On,
            })
        }
    }

    struct FakeScreen;
    #[async_trait::async_trait]
    impl backends::Brightness for FakeScreen {
        async fn get(&self) -> Result<u8, SystemError> {
            Ok(42)
        }
        async fn set(&self, p: u8) -> Result<u8, SystemError> {
            Ok(p.max(1))
        }
    }

    #[tokio::test]
    async fn steps_clamp_and_keep_screen_floor() {
        let be = SystemBackends {
            brightness: Some(Arc::new(FakeScreen)),
            ..full_backends()
        };
        for action in ["sys_volume_step", "sys_brightness_step"] {
            for (delta, want) in [
                (-100, if action == "sys_volume_step" { 0 } else { 1 }),
                (-5, 37),
                (0, 42),
                (100, 100),
            ] {
                let params = json!({"delta":delta}).to_string();
                assert_eq!(
                    handle_action(action, params.as_bytes(), &be).await.unwrap()["percent"],
                    want
                );
            }
        }
    }

    #[test]
    fn bad_controls_rejected_before_dispatch() {
        for (action, v) in [
            (
                "sys_power",
                json!({"action":"shutdown","delay_minutes":1441}),
            ),
            ("sys_power", json!({"action":"shutdown","delay":15})),
            ("sys_power", json!({"action":"sleep"})),
            ("sys_power", json!({"action":"reboot","delay_minutes":-1})),
            ("sys_app_close", json!({"pid":1,"name":"init"})),
            ("sys_app_close", json!({"pid":22,"name":""})),
            ("sys_top", json!({"by":"gpu"})),
            ("sys_top", json!({"limit":0})),
            ("sys_top", json!({"limit":31})),
            ("sys_volume_step", json!({"delta":101})),
            ("sys_brightness_step", json!({"delta":-101})),
            ("sys_mic_mute", json!({"mode":"yes"})),
        ] {
            assert!(
                request::parse(action, v.to_string().as_bytes()).is_err(),
                "{action} {v}"
            );
        }
    }

    fn full_backends() -> SystemBackends {
        SystemBackends {
            battery: Some(Arc::new(FakeBattery)),
            volume: Some(Arc::new(FakeVolume)),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn sys_battery_maps_backend_status() {
        let v = handle_action("sys_battery", b"{}", &full_backends())
            .await
            .expect("ok");
        assert_eq!(v["percent"], 87.5);
        assert_eq!(v["state"], "discharging");
        assert_eq!(v["time_to_empty_s"], 4210);
        assert_eq!(v["time_to_full_s"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn missing_backend_is_not_supported_naming_the_capability() {
        let be = SystemBackends::default();
        for (action, capability) in [
            ("sys_battery", "battery"),
            ("sys_volume", "volume"),
            ("sys_brightness", "brightness"),
            ("sys_lock", "session-lock"),
            ("sys_power_profile", "power-profiles-daemon"),
        ] {
            let e = handle_action(action, b"", &be).await.unwrap_err();
            assert_eq!(e.code().as_str(), "ERR_SYS_NOT_SUPPORTED", "{action}");
            assert!(e.to_string().contains(capability), "{action}");
        }
    }

    #[tokio::test]
    async fn setters_return_resulting_reading() {
        let v = handle_action("sys_volume_set", br#"{"percent":77}"#, &full_backends())
            .await
            .expect("ok");
        assert_eq!(v["percent"], 77);
        assert_eq!(v["muted"], false);

        let v = handle_action("sys_volume_mute", br#"{"mode":"on"}"#, &full_backends())
            .await
            .expect("ok");
        assert_eq!(v["muted"], true);
    }

    #[tokio::test]
    async fn unknown_action_is_not_found() {
        let e = handle_action("sys_frobnicate", b"{}", &full_backends())
            .await
            .unwrap_err();
        assert_eq!(e.code().as_str(), "ERR_SYS_NOT_FOUND");
    }

    #[tokio::test]
    async fn malformed_params_are_bad_params_not_a_crash() {
        let e = handle_action("sys_info", b"{broken", &full_backends())
            .await
            .unwrap_err();
        assert_eq!(e.code().as_str(), "ERR_SYS_BAD_PARAMS");
        let e = handle_action("sys_volume_set", b"[1]", &full_backends())
            .await
            .unwrap_err();
        assert_eq!(e.code().as_str(), "ERR_SYS_BAD_PARAMS");
    }
}

#[cfg(test)]
mod manifest_specs_tests {
    use serde_json::Value;

    // Regression guard: an action that reaches the model with an empty
    // description gets dropped by the agent's embedding filter. This reads
    // the shipped plugin.json directly (not action_specs(), which relies on
    // current_exe() and is meaningless in a dev-build test binary).
    #[test]
    fn shipped_manifest_documents_every_declared_action() {
        let parsed: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let declared = parsed["actions"].as_array().unwrap().len();
        let specs = vynkor_plugin_manifest::specs_from_manifest(&parsed);
        assert_eq!(
            specs.len(),
            declared,
            "every declared action must produce a spec"
        );
        assert_eq!(declared, super::ACTIONS.len());
        for name in super::ACTIONS {
            let spec = specs.iter().find(|s| s.name == *name).unwrap();
            if matches!(*name, "sys_power" | "sys_app_close") {
                assert!(spec.requires_confirmation);
                assert_eq!(spec.risk, vynkor_sdk::proto::ActionRisk::High as i32);
            }
        }
        let undocumented: Vec<&str> = specs
            .iter()
            .filter(|s| s.description.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            undocumented.is_empty(),
            "actions missing a description: {undocumented:?}"
        );
    }
}
