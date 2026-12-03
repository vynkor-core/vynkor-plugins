//! Wake-phrase matching on transcripts.
//!
//! There is no keyword-spotting model for most languages (sherpa's KWS
//! models are English/Chinese), so wake listening reuses the operator's ASR
//! model: each short utterance on a wake stream is transcribed and its
//! start is compared with the configured phrases. Matching is forgiving
//! about case, punctuation, `ё`/`е` and small recognition slips (an edit
//! distance budget per phrase), strict about position: the phrase must open
//! the utterance.

/// Lowercase, `ё` → `е`, every non-alphanumeric run → one space, trimmed.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        let c = if c == 'ё' { 'е' } else { c };
        if c.is_alphanumeric() {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        } else {
            space = true;
        }
    }
    out
}

/// Parse `STT_PLUGIN_WAKE_PHRASES`: comma/semicolon separated, normalized,
/// empty entries dropped.
pub fn parse_phrases(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(normalize)
        .filter(|p| !p.is_empty())
        .collect()
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Edits allowed for a phrase of `len` letters (spaces not counted): none up
/// to 3, then one per 4 (`эй вин` → 1, `привет ассистент` → 3).
fn budget(len: usize) -> usize {
    if len <= 3 {
        0
    } else {
        len / 4
    }
}

/// A wake phrase opening `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeMatch {
    /// The configured phrase that matched (normalized).
    pub phrase: String,
    /// What was said after the phrase, normalized; empty if nothing.
    pub rest: String,
}

/// Does `text` open with one of `phrases` (already normalized)? Compares
/// the phrase against the first as many words of the utterance, and one
/// word more or fewer (ASR splits and joins words), within the edit budget.
/// The closest match wins.
pub fn find(text: &str, phrases: &[String]) -> Option<WakeMatch> {
    let norm = normalize(text);
    let words: Vec<&str> = norm.split(' ').filter(|w| !w.is_empty()).collect();
    let mut best: Option<(usize, WakeMatch)> = None;
    for phrase in phrases {
        // Spaces don't count: ASR splits and joins words ("эйвин").
        let p: Vec<char> = phrase.chars().filter(|c| *c != ' ').collect();
        let n = phrase.split(' ').count();
        for take in [n, n + 1, n.saturating_sub(1)] {
            if take == 0 || take > words.len() {
                continue;
            }
            let head: Vec<char> = words[..take].concat().chars().collect();
            let d = edit_distance(&head, &p);
            if d <= budget(p.len()) && best.as_ref().is_none_or(|(bd, _)| d < *bd) {
                best = Some((
                    d,
                    WakeMatch {
                        phrase: phrase.clone(),
                        rest: words[take..].join(" "),
                    },
                ));
            }
        }
    }
    best.map(|(_, m)| m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phrases() -> Vec<String> {
        parse_phrases("Эй Вин; hey vyn")
    }

    #[test]
    fn normalizes_case_punctuation_and_yo() {
        assert_eq!(normalize("  Эй,  ВИН!! Ёлка… "), "эй вин елка");
        assert_eq!(phrases(), vec!["эй вин", "hey vyn"]);
        assert!(parse_phrases(" , ;").is_empty());
    }

    #[test]
    fn matches_at_the_start_with_the_rest_as_command() {
        let m = find("Эй вин, какая погода?", &phrases()).unwrap();
        assert_eq!(m.phrase, "эй вин");
        assert_eq!(m.rest, "какая погода");
        let m = find("hey vyn", &phrases()).unwrap();
        assert_eq!((m.phrase.as_str(), m.rest.as_str()), ("hey vyn", ""));
    }

    #[test]
    fn tolerates_small_slips_and_split_words() {
        // one substitution
        assert_eq!(
            find("эй вен включи свет", &phrases()).unwrap().rest,
            "включи свет"
        );
        // joined by the recognizer
        assert_eq!(
            find("эйвин включи свет", &phrases()).unwrap().rest,
            "включи свет"
        );
    }

    #[test]
    fn rejects_other_speech_and_mid_sentence_phrases() {
        assert_eq!(find("какая погода", &phrases()), None);
        assert_eq!(find("скажи эй вин", &phrases()), None);
        assert_eq!(find("", &phrases()), None);
        assert_eq!(find("эй", &phrases()), None);
        // short phrases get no edit budget
        assert_eq!(find("кот", &parse_phrases("кит")), None);
    }
}
