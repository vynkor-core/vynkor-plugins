//! Default output and microphone via host tools: `wpctl` (PipeWire) first, `pactl`
//! (PulseAudio / pipewire-pulse) as fallback. Both are spawned argv-only
//! through [`CommandRunner`]; the text parsers are pure and unit-tested.

use std::sync::Arc;

use async_trait::async_trait;

use crate::backends::{Volume, VolumeStatus};
use crate::error::SystemError;
use crate::request::MuteMode;
use crate::runner::CommandRunner;

/// PipeWire's `wpctl` control of the default sink or source.
pub struct WpctlVolume {
    runner: Arc<dyn CommandRunner>,
    target: &'static str,
}

impl WpctlVolume {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            target: "@DEFAULT_AUDIO_SINK@",
        }
    }
    pub fn mic(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            target: "@DEFAULT_AUDIO_SOURCE@",
        }
    }

    async fn run(&self, args: &[&str]) -> Result<String, SystemError> {
        let out = self
            .runner
            .run("wpctl", args)
            .await
            .map_err(|e| SystemError::Backend(format!("wpctl failed: {e}")))?;
        if !out.ok {
            return Err(SystemError::Backend(format!(
                "wpctl exited nonzero: {}",
                out.stderr.trim()
            )));
        }
        Ok(out.stdout)
    }
}

#[async_trait]
impl Volume for WpctlVolume {
    async fn get(&self) -> Result<VolumeStatus, SystemError> {
        let stdout = self.run(&["get-volume", self.target]).await?;
        parse_wpctl(&stdout)
            .ok_or_else(|| SystemError::Backend(format!("unparseable wpctl output: {stdout:?}")))
    }

    async fn set(&self, percent: u8) -> Result<VolumeStatus, SystemError> {
        let frac = format!("{:.2}", f64::from(percent) / 100.0);
        self.run(&["set-volume", self.target, &frac]).await?;
        self.get().await
    }

    async fn mute(&self, mode: MuteMode) -> Result<VolumeStatus, SystemError> {
        self.run(&["set-mute", self.target, mode.as_tool_arg()])
            .await?;
        self.get().await
    }
}

/// PulseAudio's `pactl` against the default sink or source (also works under
/// pipewire-pulse).
pub struct PactlVolume {
    runner: Arc<dyn CommandRunner>,
    target: &'static str,
    get_volume: &'static str,
    get_mute: &'static str,
    set_volume: &'static str,
    set_mute: &'static str,
}

impl PactlVolume {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            target: "@DEFAULT_SINK@",
            get_volume: "get-sink-volume",
            get_mute: "get-sink-mute",
            set_volume: "set-sink-volume",
            set_mute: "set-sink-mute",
        }
    }
    pub fn mic(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            target: "@DEFAULT_SOURCE@",
            get_volume: "get-source-volume",
            get_mute: "get-source-mute",
            set_volume: "set-source-volume",
            set_mute: "set-source-mute",
        }
    }

    async fn run(&self, args: &[&str]) -> Result<String, SystemError> {
        let out = self
            .runner
            .run("pactl", args)
            .await
            .map_err(|e| SystemError::Backend(format!("pactl failed: {e}")))?;
        if !out.ok {
            return Err(SystemError::Backend(format!(
                "pactl exited nonzero: {}",
                out.stderr.trim()
            )));
        }
        Ok(out.stdout)
    }
}

#[async_trait]
impl Volume for PactlVolume {
    async fn get(&self) -> Result<VolumeStatus, SystemError> {
        let vol_out = self.run(&[self.get_volume, self.target]).await?;
        let mute_out = self.run(&[self.get_mute, self.target]).await?;
        let percent = parse_pactl_volume(&vol_out).ok_or_else(|| {
            SystemError::Backend(format!("unparseable pactl volume output: {vol_out:?}"))
        })?;
        let muted = parse_pactl_mute(&mute_out).ok_or_else(|| {
            SystemError::Backend(format!("unparseable pactl mute output: {mute_out:?}"))
        })?;
        Ok(VolumeStatus { percent, muted })
    }

    async fn set(&self, percent: u8) -> Result<VolumeStatus, SystemError> {
        let arg = format!("{percent}%");
        self.run(&[self.set_volume, self.target, &arg]).await?;
        self.get().await
    }

    async fn mute(&self, mode: MuteMode) -> Result<VolumeStatus, SystemError> {
        self.run(&[self.set_mute, self.target, mode.as_tool_arg()])
            .await?;
        self.get().await
    }
}

/// Parse `wpctl get-volume` output: `Volume: 0.65` with an optional
/// ` [MUTED]` suffix.
pub fn parse_wpctl(stdout: &str) -> Option<VolumeStatus> {
    let rest = stdout.trim().strip_prefix("Volume:")?.trim();
    let (frac_part, muted) = match rest.strip_suffix("[MUTED]") {
        Some(head) => (head.trim(), true),
        None => (rest, false),
    };
    let frac: f64 = frac_part.trim().parse().ok()?;
    if !(0.0..=1.0).contains(&frac) {
        return None;
    }
    Some(VolumeStatus {
        percent: (frac * 100.0).round() as u32,
        muted,
    })
}

/// Parse the first `/ NN%` field from `pactl get-sink-volume` output:
/// `Volume: front-left: 45875 /  70% / -4.50 dB, ...`
pub fn parse_pactl_volume(stdout: &str) -> Option<u32> {
    let idx = stdout.find('/')?;
    let tail = stdout[idx..].trim_start_matches('/');
    let percent_txt = tail.trim().split('%').next()?.trim();
    let percent: u32 = percent_txt.parse().ok()?;
    (percent <= 100).then_some(percent)
}

/// Parse `pactl get-sink-mute` output: `Mute: yes|no`.
pub fn parse_pactl_mute(stdout: &str) -> Option<bool> {
    match stdout.trim().strip_prefix("Mute:")?.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wpctl_parses_plain_fraction() {
        assert_eq!(
            parse_wpctl("Volume: 0.65\n"),
            Some(VolumeStatus {
                percent: 65,
                muted: false
            })
        );
        assert_eq!(
            parse_wpctl("Volume: 1.00"),
            Some(VolumeStatus {
                percent: 100,
                muted: false
            })
        );
        assert_eq!(
            parse_wpctl("Volume: 0.0"),
            Some(VolumeStatus {
                percent: 0,
                muted: false
            })
        );
    }

    #[test]
    fn wpctl_parses_muted_suffix() {
        assert_eq!(
            parse_wpctl("Volume: 0.42 [MUTED]\n"),
            Some(VolumeStatus {
                percent: 42,
                muted: true
            })
        );
    }

    #[test]
    fn wpctl_rejects_garbage_and_out_of_range() {
        assert_eq!(parse_wpctl(""), None);
        assert_eq!(parse_wpctl("Volume: banana"), None);
        assert_eq!(parse_wpctl("Volume: 1.5"), None);
        assert_eq!(parse_wpctl("no prefix here"), None);
    }

    #[test]
    fn wpctl_rounds_fractions_to_percent() {
        assert_eq!(parse_wpctl("Volume: 0.655").map(|v| v.percent), Some(66));
    }

    #[test]
    fn pactl_parses_first_channel_percentage() {
        let out =
            "Volume: front-left: 45875 /  70% / -4.50 dB,   front-right: 45875 /  70% / -4.50 dB\n";
        assert_eq!(parse_pactl_volume(out), Some(70));
    }

    #[test]
    fn pactl_rejects_garbage_and_over_100() {
        assert_eq!(parse_pactl_volume("no slashes"), None);
        assert_eq!(parse_pactl_volume("/ 130%"), None);
        assert_eq!(parse_pactl_volume("/ abc%"), None);
    }

    #[test]
    fn pactl_parses_mute_states() {
        assert_eq!(parse_pactl_mute("Mute: yes\n"), Some(true));
        assert_eq!(parse_pactl_mute("Mute: no\n"), Some(false));
        assert_eq!(parse_pactl_mute("Mute: maybe"), None);
        assert_eq!(parse_pactl_mute(""), None);
    }
}

#[cfg(test)]
mod mic_tests {
    use super::*;
    use crate::runner::{RunOutcome, RunResult};
    struct Audio;
    #[async_trait]
    impl CommandRunner for Audio {
        async fn run(&self, program: &str, args: &[&str]) -> RunResult {
            let stdout = match (program, args) {
                ("wpctl", ["get-volume", "@DEFAULT_AUDIO_SOURCE@"]) => "Volume: 0.50 [MUTED]",
                ("pactl", ["get-source-volume", "@DEFAULT_SOURCE@"]) => "Volume: mono: 32768 / 50%",
                ("pactl", ["get-source-mute", "@DEFAULT_SOURCE@"]) => "Mute: yes",
                ("wpctl", ["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"])
                | ("pactl", ["set-source-mute", "@DEFAULT_SOURCE@", "toggle"]) => "",
                _ => panic!("unexpected {program} {args:?}"),
            };
            Ok(RunOutcome {
                ok: true,
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
    }

    #[tokio::test]
    async fn microphone_uses_only_default_source() {
        let tools: [Arc<dyn Volume>; 2] = [
            Arc::new(WpctlVolume::mic(Arc::new(Audio))),
            Arc::new(PactlVolume::mic(Arc::new(Audio))),
        ];
        for mic in tools {
            let be = crate::backends::SystemBackends {
                mic: Some(mic),
                ..Default::default()
            };
            for (action, params) in [("sys_mic", "{}"), ("sys_mic_mute", r#"{"mode":"toggle"}"#)] {
                let v = crate::handle_action(action, params.as_bytes(), &be)
                    .await
                    .unwrap();
                assert_eq!(v, serde_json::json!({"percent":50,"muted":true}));
            }
        }
    }
}
