//! Telegram voice notes are OGG/Opus; local (sherpa) STT wants WAV, and
//! voice replies must be OGG/Opus again. Convert with `ffmpeg`, argv-only, stdin → stdout, bounded in time and
//! output size.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const TIMEOUT: Duration = Duration::from_secs(30);
/// 16 kHz mono s16 is 32 KB/s; this caps a note at ~13 minutes.
const MAX_WAV_BYTES: usize = 25 * 1024 * 1024;

pub async fn ogg_to_wav(ogg: &[u8]) -> Result<Vec<u8>, String> {
    let args = [
        "-i", "pipe:0", "-ar", "16000", "-ac", "1", "-f", "wav", "pipe:1",
    ];
    run_ffmpeg(
        ogg,
        &args,
        MAX_WAV_BYTES,
        "voice note too long to transcribe",
    )
    .await
    .map(fix_wav_sizes)
}

/// Opus at 32 kbit/s is 4 KB/s; Telegram caps bot uploads at 50 MB.
const MAX_VOICE_BYTES: usize = 20 * 1024 * 1024;

/// Any audio ffmpeg reads (WAV from sherpa, MP3/Opus from cloud TTS) →
/// OGG/Opus mono, the only container Telegram shows as a voice note.
pub async fn to_voice_ogg(audio: &[u8]) -> Result<Vec<u8>, String> {
    let args = [
        "-i", "pipe:0", "-ac", "1", "-c:a", "libopus", "-b:a", "32k", "-f", "ogg", "pipe:1",
    ];
    run_ffmpeg(audio, &args, MAX_VOICE_BYTES, "voice reply too long").await
}

/// ffmpeg with `args` (after the common quiet flags), `input` on stdin,
/// stdout collected up to `max_out` bytes, bounded by [`TIMEOUT`].
async fn run_ffmpeg(
    input: &[u8],
    args: &[&str],
    max_out: usize,
    too_long: &str,
) -> Result<Vec<u8>, String> {
    let mut child = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run ffmpeg ({e}); install it for voice notes"))?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");
    let input = input.to_vec();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        // Dropping stdin closes the pipe so ffmpeg sees EOF.
    });
    let work = async {
        let mut out = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = stdout
                .read(&mut chunk)
                .await
                .map_err(|e| format!("ffmpeg read: {e}"))?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
            if out.len() > max_out {
                return Err(too_long.to_string());
            }
        }
        let status = child.wait().await.map_err(|e| format!("ffmpeg: {e}"))?;
        if !status.success() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err).await;
            }
            return Err(format!("ffmpeg failed: {}", err.trim()));
        }
        Ok(out)
    };
    let result = tokio::time::timeout(TIMEOUT, work)
        .await
        .map_err(|_| "ffmpeg timed out".to_string())?;
    writer.abort();
    result
}

/// ffmpeg writing WAV to a pipe can't seek back, so the RIFF and `data`
/// sizes stay `0xFFFFFFFF`. Strict readers reject that; patch both from
/// the real length.
pub fn fix_wav_sizes(mut wav: Vec<u8>) -> Vec<u8> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return wav;
    }
    let total = wav.len();
    let riff = u32::try_from(total - 8).unwrap_or(u32::MAX);
    wav[4..8].copy_from_slice(&riff.to_le_bytes());
    let mut pos = 12;
    while pos + 8 <= total {
        let id = [wav[pos], wav[pos + 1], wav[pos + 2], wav[pos + 3]];
        if &id == b"data" {
            let size = u32::try_from(total - pos - 8).unwrap_or(u32::MAX);
            wav[pos + 4..pos + 8].copy_from_slice(&size.to_le_bytes());
            break;
        }
        let size =
            u32::from_le_bytes([wav[pos + 4], wav[pos + 5], wav[pos + 6], wav[pos + 7]]) as usize;
        // Chunks are word-aligned.
        pos += 8 + size + (size & 1);
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_wav_sizes_are_patched() {
        let mut wav = b"RIFF\xff\xff\xff\xffWAVE".to_vec();
        wav.extend_from_slice(b"fmt \x02\x00\x00\x00ab");
        wav.extend_from_slice(b"LIST\x03\x00\x00\x00xyz\x00");
        wav.extend_from_slice(b"data\xff\xff\xff\xff");
        wav.extend_from_slice(&[7u8; 10]);
        let fixed = fix_wav_sizes(wav.clone());
        let len = fixed.len() as u32;
        assert_eq!(u32::from_le_bytes(fixed[4..8].try_into().unwrap()), len - 8);
        let data_at = fixed.windows(4).position(|w| w == b"data").unwrap();
        assert_eq!(
            u32::from_le_bytes(fixed[data_at + 4..data_at + 8].try_into().unwrap()),
            10
        );
        assert_eq!(
            fix_wav_sizes(b"OggS".to_vec()),
            b"OggS".to_vec(),
            "non-WAV untouched"
        );
    }

    #[tokio::test]
    async fn real_ffmpeg_output_gets_consistent_sizes() {
        // Skips on hosts without ffmpeg (CI images may lack it).
        let tone = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "libopus",
                "-f",
                "ogg",
                "pipe:1",
            ])
            .output();
        let Ok(tone) = tone else { return };
        if !tone.status.success() || tone.stdout.is_empty() {
            return;
        }
        let wav = ogg_to_wav(&tone.stdout).await.unwrap();
        let riff = u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff, wav.len() - 8);
        assert!(wav.len() > 30_000, "~1 s of 16 kHz mono s16: {}", wav.len());
    }

    #[tokio::test]
    async fn wav_round_trips_through_a_voice_ogg() {
        let Ok(tone) = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .args(["sine=frequency=440:duration=1", "-f", "wav", "pipe:1"])
            .output()
        else {
            return;
        };
        if !tone.status.success() || tone.stdout.is_empty() {
            return;
        }
        let ogg = to_voice_ogg(&tone.stdout).await.unwrap();
        assert_eq!(&ogg[..4], b"OggS");
        assert!(ogg.windows(8).any(|w| w == b"OpusHead"), "not Opus");
        let back = ogg_to_wav(&ogg).await.unwrap();
        assert!(back.len() > 30_000, "{}", back.len());
    }

    #[tokio::test]
    async fn garbage_input_is_an_error_not_a_hang() {
        // Whether or not ffmpeg is installed, junk never yields audio.
        let err = ogg_to_wav(b"not an ogg file").await.unwrap_err();
        assert!(err.contains("ffmpeg"), "{err}");
    }
}
