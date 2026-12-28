//! Hearing a name in the live stream, without transcribing anything.
//!
//! A `names` stream (`stt_listen_start {names: [...]}`) feeds a small
//! streaming model that searches for the given words only. It answers a few
//! hundred milliseconds after the word itself, with no pause needed, so a
//! client can play its "listening" sound at once. Compared to `wake`
//! ([`crate::live`]), which transcribes whole utterances after a silence:
//!
//! - the names come with the call, so a renamed assistant needs no restart;
//! - audio is dropped as soon as it is searched, and the event carries only
//!   which name was heard, never what else was said.
//!
//! Event (namespaced `plugin.<id>.`): `stt_name_heard {stream_id, name, at_ms, end_ms}`:
//! `name` is the caller's own id for it, `at_ms` how much audio of the stream
//! was searched by then, `end_ms` where in it the name ended: up to a second
//! earlier, so what was said since is the start of the request.
//!
//! The model is a streaming transducer in `STT_PLUGIN_NAMES_MODEL_DIR`
//! (`encoder*.onnx`, `decoder*.onnx`, `joiner*.onnx`, `tokens.txt`). Any word
//! its tokens can spell works.

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, LazyLock, Mutex};

use sherpa_onnx::{KeywordSpotter, KeywordSpotterConfig};
use tokio::sync::mpsc;

pub const NAME_EVENT_TYPE: &str = "stt_name_heard";
pub const ENV_NAMES_MODEL_DIR: &str = "STT_PLUGIN_NAMES_MODEL_DIR";
pub const ENV_NAMES_THRESHOLD: &str = "STT_PLUGIN_NAMES_THRESHOLD";
/// Lower hears more and errs more.
pub const DEFAULT_THRESHOLD: f32 = 0.10;
const SCORE: f32 = 2.0;
/// For a Russian model. The engine keeps 4 readings of the sound at once, and a rare word
/// is lost from them before it is over, whatever the threshold; with 16 a name is heard
/// about twice as often. The English model was made for this search and needs neither.
const RUSSIAN_PATHS: i32 = 16;
const RUSSIAN_SCORE: f32 = 1.5;
/// The engine tells when it wrote the last sound of a name; the request may start this much
/// later. With more its first letters are lost, with less the name's last ones are kept.
const LAST_SOUND_MS: u64 = 40;
/// One saying of a name is one event.
const REFRACTORY_MS: u64 = 1_500;
pub const MAX_NAMES: usize = 16;
pub const MAX_SPELLINGS: usize = 8;
pub const NAME_MAX_CHARS: usize = 40;
/// Ways to split one spelling into the model's tokens.
const MAX_SPLITS: usize = 12;
/// Names shorter than this are heard in every other word.
pub const NAME_MIN_LETTERS: usize = 4;

/// One name to listen for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Name {
    /// The caller's handle, returned in the event.
    pub id: String,
    /// How it is said; each spelling counts as the name.
    pub spellings: Vec<String>,
}

/// Bounds and shape; the spelling itself is checked against the model later.
pub fn check_names(names: &[Name]) -> Result<(), String> {
    if names.is_empty() || names.len() > MAX_NAMES {
        return Err(format!("names must hold 1..={MAX_NAMES} entries"));
    }
    for n in names {
        if n.id.is_empty()
            || n.id.len() > 64
            || !n
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
        {
            return Err("names[].id must be 1..=64 of a-z, 0-9, - and _".into());
        }
        if n.spellings.is_empty() || n.spellings.len() > MAX_SPELLINGS {
            return Err(format!(
                "names[].spellings must hold 1..={MAX_SPELLINGS} entries"
            ));
        }
        for s in &n.spellings {
            let letters = s.chars().filter(|c| c.is_alphabetic()).count();
            if letters < NAME_MIN_LETTERS || s.chars().count() > NAME_MAX_CHARS {
                return Err(format!(
                    "the name \"{s}\" must have {NAME_MIN_LETTERS} letters or more, \
                     {NAME_MAX_CHARS} characters at most"
                ));
            }
        }
    }
    Ok(())
}

/// The model's tokens and the case they are written in.
pub struct Vocab {
    pieces: std::collections::HashSet<String>,
    upper: bool,
}

impl Vocab {
    pub fn parse(tokens_txt: &str) -> Vocab {
        let pieces: std::collections::HashSet<String> = tokens_txt
            .lines()
            .filter_map(|l| l.trim_end().rsplit_once(' ').map(|(t, _)| t.to_string()))
            .filter(|t| !t.starts_with('<'))
            .collect();
        let has = |f: fn(char) -> bool| pieces.iter().any(|p| p.chars().any(f));
        let upper = has(char::is_uppercase) && !has(char::is_lowercase);
        Vocab { pieces, upper }
    }

    fn russian(&self) -> bool {
        let cyrillic = |c: char| ('а'..='я').contains(&c.to_lowercase().next().unwrap_or(c));
        self.pieces.iter().any(|p| p.chars().any(cyrillic))
    }

    /// `phrase` in tokens, every way up to [`MAX_SPLITS`], the fewest tokens
    /// first; empty if the model lacks a letter of it. All of them are needed:
    /// a model was taught one way to split a word and often writes a name it
    /// never met in another ("▁ J AR V IS" is heard where "▁JA R V IS" is not).
    pub fn spell(&self, phrase: &str) -> Vec<String> {
        let text = crate::wake::normalize(phrase);
        let text = if self.upper {
            text.to_uppercase()
        } else {
            text
        };
        let mut out: Vec<Vec<String>> = Vec::new();
        for word in text.split(' ').filter(|w| !w.is_empty()) {
            let ways = self.split_word(word);
            out = if out.is_empty() {
                ways
            } else {
                let both = |a: &Vec<String>| {
                    let a = a.clone();
                    ways.iter().map(move |w| [a.clone(), w.clone()].concat())
                };
                shortest(out.iter().flat_map(both).collect())
            };
            if out.is_empty() {
                return Vec::new();
            }
        }
        out.iter().map(|t| t.join(" ")).collect()
    }

    fn split_word(&self, word: &str) -> Vec<Vec<String>> {
        let w: Vec<char> = std::iter::once('▁').chain(word.chars()).collect();
        // ways[i]: the shortest splits of the first i characters
        let mut ways: Vec<Vec<Vec<String>>> = vec![vec![Vec::new()]];
        for end in 1..=w.len() {
            let mut here = Vec::new();
            for from in 0..end {
                let piece: String = w[from..end].iter().collect();
                if self.pieces.contains(&piece) {
                    here.extend(ways[from].iter().map(|a| {
                        let mut a = a.clone();
                        a.push(piece.clone());
                        a
                    }));
                }
            }
            ways.push(shortest(here));
        }
        ways.pop().unwrap_or_default()
    }
}

fn shortest(mut ways: Vec<Vec<String>>) -> Vec<Vec<String>> {
    ways.sort_by_key(Vec::len);
    ways.truncate(MAX_SPLITS);
    ways
}

/// `word` and what a Russian model writes for it when it is said fast, far away or by a
/// voice it knows less well; found in its transcripts of names. Only Russian has these.
fn sounds_like(word: &str) -> Vec<String> {
    const CONSONANTS: &str = "бвгджзклмнпрстфхцчшщ";
    let word = crate::wake::normalize(word);
    let mut out = vec![word.clone()];
    let mut add = |w: String| {
        if w.chars().filter(|c| c.is_alphabetic()).count() >= NAME_MIN_LETTERS && !out.contains(&w)
        {
            out.push(w);
        }
    };
    let c: Vec<char> = word.chars().collect();
    let without = |i: usize| -> String { [&c[..i], &c[i + 1..]].concat().iter().collect() };
    let short = word.replace("дж", "ж");
    add(short.clone());
    add(word.replace("дж", "ч"));
    // "р" and a consonant: either is swallowed
    let pair = (1..c.len().saturating_sub(1))
        .find(|&i| c[i] == 'р' && c[i + 1] != 'р' && CONSONANTS.contains(c[i + 1]));
    if let Some(i) = pair {
        add(without(i));
        add(without(i + 1));
        add(without(i + 1).replace("дж", "ж"));
    }
    // vowels next to the stress
    if let Some(i) = c.iter().rposition(|&x| x == 'и').filter(|&i| i > 0) {
        let mut v = c.clone();
        v[i] = 'е';
        add(v.iter().collect());
    }
    add(word.replacen("джа", "дже", 1));
    out
}

/// The search list in the model's own format, one split a line. A tag is
/// `<number>` of the name, since an id may hold characters the format uses.
fn keyword_list(names: &[Name], vocab: &Vocab) -> Result<String, String> {
    let mut lines = Vec::new();
    for (i, n) in names.iter().enumerate() {
        for s in &n.spellings {
            let ways = vocab.spell(s);
            if ways.is_empty() {
                return Err(format!(
                    "the model cannot hear \"{s}\": write the name in the letters of its language"
                ));
            }
            lines.extend(ways.iter().map(|tokens| format!("{tokens} @{i}")));
            for near in sounds_like(s).iter().skip(1) {
                // another assistant's own name stays theirs
                let taken = names.iter().flat_map(|n| &n.spellings);
                if taken.map(|t| crate::wake::normalize(t)).any(|t| t == *near) {
                    continue;
                }
                let ways = vocab.spell(near);
                lines.extend(ways.iter().map(|tokens| format!("{tokens} @{i}")));
            }
        }
    }
    Ok(lines.join("/"))
}

/// How much sound the model takes at once, ms: found out by feeding it silence.
fn piece_ms(spotter: &KeywordSpotter) -> u64 {
    const SILENCE_MS: u64 = 4_000;
    let stream = spotter.create_stream();
    stream.accept_waveform(16_000, &vec![0.0; 16 * SILENCE_MS as usize]);
    let mut pieces = 0;
    while spotter.is_ready(&stream) {
        spotter.decode(&stream);
        pieces += 1;
    }
    let about = SILENCE_MS / pieces.max(1);
    let near = |ms: &u64| ms.abs_diff(about);
    [160, 320, 640, 1_280]
        .into_iter()
        .min_by_key(near)
        .unwrap_or(640)
}

/// Where in the stream a find ended, given the engine's time of its last sound. That clock
/// starts anew after a silence, at the border of a piece, so only the place within a piece
/// can be trusted. The name is told in the piece it ends in, unless it ends with the piece.
fn end_in_stream(last_ms: u64, pieces: u64, piece: u64) -> u64 {
    let at = last_ms % piece;
    let whole = pieces.saturating_sub(if at + 80 >= piece { 2 } else { 1 });
    whole * piece + at
}

struct Engine {
    /// see [`piece_ms`]
    piece: u64,
    spotter: KeywordSpotter,
    vocab: Vocab,
}

fn model_file(dir: &Path, stem: &str) -> Result<String, String> {
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            n.starts_with(stem) && n.ends_with(".onnx")
        })
        .collect();
    found.sort_by_key(|p| (!p.to_string_lossy().contains(".int8."), p.clone()));
    found
        .first()
        .map(|p| p.to_string_lossy().into_owned())
        .ok_or_else(|| format!("no {stem}*.onnx in {}", dir.display()))
}

fn threshold() -> f32 {
    std::env::var(ENV_NAMES_THRESHOLD)
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_THRESHOLD)
        .clamp(0.01, 0.9)
}

fn load() -> Result<Engine, String> {
    let dir = std::env::var(ENV_NAMES_MODEL_DIR)
        .ok()
        .filter(|d| !d.trim().is_empty())
        .ok_or_else(|| format!("listening for a name needs {ENV_NAMES_MODEL_DIR}"))?;
    let dir = Path::new(dir.trim());
    let tokens = dir.join("tokens.txt");
    let vocab = Vocab::parse(
        &std::fs::read_to_string(&tokens).map_err(|e| format!("{}: {e}", tokens.display()))?,
    );
    let mut cfg = KeywordSpotterConfig::default();
    cfg.model_config.transducer.encoder = Some(model_file(dir, "encoder")?);
    cfg.model_config.transducer.decoder = Some(model_file(dir, "decoder")?);
    cfg.model_config.transducer.joiner = Some(model_file(dir, "joiner")?);
    cfg.model_config.tokens = Some(tokens.to_string_lossy().into_owned());
    cfg.model_config.num_threads = 1;
    cfg.keywords_score = SCORE;
    if vocab.russian() {
        cfg.max_active_paths = RUSSIAN_PATHS;
        cfg.keywords_score = RUSSIAN_SCORE;
    }
    cfg.keywords_threshold = threshold();
    // the engine refuses to start with no word at all; every stream brings its own
    let any = vocab
        .pieces
        .iter()
        .filter(|p| p.starts_with('▁') && p.chars().count() > 1)
        .min()
        .ok_or("tokens.txt holds no words")?;
    cfg.keywords_buf = Some(format!("{any} @none"));
    let spotter = KeywordSpotter::create(&cfg)
        .ok_or_else(|| format!("the name model in {} did not load", dir.display()))?;
    let piece = piece_ms(&spotter);
    Ok(Engine {
        piece,
        spotter,
        vocab,
    })
}

/// Loaded while a `names` stream runs; the last one to stop frees it.
static ENGINE: LazyLock<Mutex<std::sync::Weak<Engine>>> = LazyLock::new(Default::default);

fn engine() -> Result<Arc<Engine>, String> {
    let mut slot = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = slot.upgrade() {
        return Ok(e);
    }
    let e = Arc::new(load()?);
    *slot = Arc::downgrade(&e);
    Ok(e)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heard {
    pub stream_id: u32,
    pub name: String,
    pub at_ms: u64,
    /// Where in the stream the name ended; what comes after it is the request.
    pub end_ms: u64,
}

struct Running {
    rate_hz: u32,
    channels: u16,
    audio: std_mpsc::SyncSender<Vec<f32>>,
}

/// About 10 s of audio: a stalled model loses sound instead of taking memory.
const QUEUE: usize = 100;

static RUNNING: LazyLock<Mutex<HashMap<u32, Running>>> = LazyLock::new(Default::default);

/// Blocking: loads the model on first use.
pub fn start(
    stream_id: u32,
    rate_hz: u32,
    channels: u16,
    names: &[Name],
    heard: mpsc::UnboundedSender<Heard>,
) -> Result<(), String> {
    check_names(names)?;
    if RUNNING.lock().unwrap().contains_key(&stream_id) {
        return Err(format!("listen stream {stream_id} is already active"));
    }
    let engine = engine()?;
    let list = keyword_list(names, &engine.vocab)?;
    let ids: Vec<String> = names.iter().map(|n| n.id.clone()).collect();
    let (audio, rx) = std_mpsc::sync_channel::<Vec<f32>>(QUEUE);
    std::thread::Builder::new()
        .name("names".into())
        .spawn(move || {
            let mut stream = engine.spotter.create_stream_with_keywords(&list);
            let mut at_ms = 0u64;
            let mut quiet_until = 0u64;
            // where this stream began, and the pieces of it that were searched
            let (mut since, mut pieces) = (0u64, 0u64);
            while let Ok(samples) = rx.recv() {
                at_ms += samples.len() as u64 * 1000 / u64::from(rate_hz);
                stream.accept_waveform(rate_hz as i32, &samples);
                while engine.spotter.is_ready(&stream) {
                    engine.spotter.decode(&stream);
                    pieces += 1;
                    let Some(r) = engine
                        .spotter
                        .get_result(&stream)
                        .filter(|r| !r.keyword.is_empty())
                    else {
                        continue;
                    };
                    let last = r.timestamps.last().copied().unwrap_or(0.0).max(0.0);
                    let last = (last * 1000.0).round() as u64;
                    let end_ms = since + end_in_stream(last, pieces, engine.piece) + LAST_SOUND_MS;
                    let end_ms = end_ms.min(at_ms);
                    // a new stream and not a reset, which leaves the clock unclear
                    stream = engine.spotter.create_stream_with_keywords(&list);
                    (since, pieces) = (at_ms, 0);
                    let name = r.keyword.trim_start_matches('@').parse::<usize>();
                    let Some(name) = name.ok().and_then(|i| ids.get(i)) else {
                        continue;
                    };
                    if at_ms < quiet_until {
                        continue;
                    }
                    quiet_until = at_ms + REFRACTORY_MS;
                    let event = Heard {
                        stream_id,
                        name: name.clone(),
                        at_ms,
                        end_ms,
                    };
                    if heard.send(event).is_err() {
                        return;
                    }
                }
            }
        })
        .map_err(|e| format!("could not start listening: {e}"))?;
    RUNNING.lock().unwrap().insert(
        stream_id,
        Running {
            rate_hz,
            channels,
            audio,
        },
    );
    Ok(())
}

/// Audio for a `names` stream; `false`: it is not one of them.
pub fn push(stream_id: u32, rate_hz: u32, channels: u16, data: &[u8]) -> Result<bool, String> {
    let running = RUNNING.lock().unwrap();
    let Some(r) = running.get(&stream_id) else {
        return Ok(false);
    };
    if rate_hz != r.rate_hz || channels != r.channels || !data.len().is_multiple_of(2) {
        return Err(format!(
            "stream {stream_id} must be 16-bit, {} Hz, {} channel(s)",
            r.rate_hz, r.channels
        ));
    }
    let samples: Vec<i16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect();
    let mono = crate::provider::sherpa::downmix(&samples, usize::from(channels));
    let _ = r
        .audio
        .try_send(mono.iter().map(|s| f32::from(*s) / 32768.0).collect());
    Ok(true)
}

/// `false`: no such `names` stream.
pub fn stop(stream_id: u32) -> bool {
    RUNNING.lock().unwrap().remove(&stream_id).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocab() -> Vocab {
        Vocab::parse("<blk> 0\n<unk> 2\n▁ 7\nд 1\nж 3\nа 24\nр 13\nв 17\nи 12\nс 8\n▁д 4\nар 5\nвис 6\n▁эй 9\n")
    }

    fn name(id: &str, s: &[&str]) -> Name {
        Name {
            id: id.into(),
            spellings: s.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn spells_every_way_the_fewest_pieces_first() {
        let ways = vocab().spell("Джарвис!");
        assert_eq!(ways[0], "▁д ж ар вис");
        // ▁д or ▁+д, ар or а+р, вис or в+и+с
        assert_eq!(ways.len(), 8);
        assert_eq!(ways.last().unwrap(), "▁ д ж а р в и с");
        assert_eq!(vocab().spell("Эй, Джарвис")[0], "▁эй ▁д ж ар вис");
        assert!(vocab().spell("jarvis").is_empty());
        assert!(vocab().spell("джарвис jarvis").is_empty());
        assert!(vocab().spell("  ").is_empty());
        assert_eq!(vocab().spell("джарвис джарвис").len(), MAX_SPLITS);
    }

    #[test]
    fn an_upper_case_model_gets_upper_case_words() {
        let v = Vocab::parse("<blk> 0\n▁JAR 1\nVIS 2\n");
        assert_eq!(v.spell("Jarvis"), ["▁JAR VIS"]);
        assert!(!v.russian() && vocab().russian());
    }

    #[test]
    fn the_list_points_back_at_the_names() {
        let l = keyword_list(
            &[
                name("a", &["джарвис", "эй джарвис"]),
                name("b", &["варвар"]),
            ],
            &vocab(),
        );
        let l = l.unwrap();
        let has = |line: &str| l.split('/').any(|x| x == line);
        assert!(has("▁д ж ар вис @0") && has("▁эй ▁д ж ар вис @0"), "{l}");
        // "варвар" needs a word mark of its own
        assert!(has("▁ в ар в ар @1") && has("▁ в а р в ар @1"), "{l}");
        let e = keyword_list(&[name("a", &["jarvis"])], &vocab()).unwrap_err();
        assert!(e.contains("jarvis"), "{e}");
    }

    #[test]
    fn a_name_is_also_heard_the_way_it_is_misheard() {
        assert_eq!(
            sounds_like("Джарвис"),
            [
                "джарвис",
                "жарвис",
                "чарвис",
                "джавис",
                "джарис",
                "жарис",
                "джарвес",
                "джервис"
            ]
        );
        assert_eq!(sounds_like("Пятница"), ["пятница", "пятнеца"]);
        assert_eq!(sounds_like("jarvis"), ["jarvis"]);
        // a near sound that is somebody's name belongs to them
        let l = keyword_list(&[name("a", &["джарвис"]), name("b", &["жарвис"])], &vocab()).unwrap();
        assert!(
            l.contains("▁ ж ар вис @1") && !l.contains("▁ ж ар вис @0"),
            "{l}"
        );
    }

    #[test]
    fn the_end_is_right_after_the_engine_restarts_its_clock() {
        // searched up to 5760 ms: the last sound at 5240, or at 1400 by a clock restarted at 3840
        assert_eq!(end_in_stream(5_240, 9, 640), 5_240);
        assert_eq!(end_in_stream(1_400, 9, 640), 5_240);
        // the last frame of a piece is told with the next one
        assert_eq!(end_in_stream(600, 2, 640), 600);
    }

    #[test]
    fn names_are_checked() {
        assert!(check_names(&[]).is_err());
        assert!(check_names(&[name("a b", &["джарвис"])]).is_err());
        assert!(check_names(&[name("a", &[])]).is_err());
        assert!(check_names(&[name("a", &["ян"])]).is_err());
        assert!(check_names(&[name("a", &["джарвис"])]).is_ok());
    }

    #[test]
    fn unknown_streams_are_not_ours() {
        assert_eq!(push(9_001, 16_000, 1, &[0, 0]), Ok(false));
        assert!(!stop(9_001));
    }

    /// `STT_PLUGIN_NAMES_MODEL_DIR=… NAMES_WAV=… cargo test -- --ignored hears`
    #[test]
    #[ignore = "needs a model and a 16 kHz mono recording with the name"]
    fn hears_the_name_in_a_recording() {
        let wav = std::fs::read(std::env::var("NAMES_WAV").unwrap()).unwrap();
        let (pcm, rate, ch) = crate::provider::sherpa::parse_wav(&wav).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let names = if std::env::var("NAMES_LANG").is_ok_and(|l| l == "en") {
            [name("friday", &["Friday"]), name("jarvis", &["Jarvis"])]
        } else {
            [name("friday", &["пятница"]), name("jarvis", &["джарвис"])]
        };
        start(77, rate, ch, &names, tx).unwrap();
        for c in pcm.chunks(1600) {
            let bytes: Vec<u8> = c.iter().flat_map(|s| s.to_le_bytes()).collect();
            assert_eq!(push(77, rate, ch, &bytes), Ok(true));
        }
        assert!(stop(77));
        let mut heard = Vec::new();
        while let Some(h) = rx.blocking_recv() {
            println!(
                "{} ended at {} ms, found at {} ms",
                h.name, h.end_ms, h.at_ms
            );
            heard.push(h.name);
        }
        assert_eq!(heard.join(","), std::env::var("NAMES_WANT").unwrap());
    }
}
