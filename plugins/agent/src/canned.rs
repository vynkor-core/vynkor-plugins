//! Canned small talk: a bare greeting, thanks or goodbye answered from a
//! fixed set of replies, with no LLM call at all.
//!
//! Sits in front of the small-talk fast path ([`crate::smalltalk`]) and uses
//! the same closed-vocabulary detection, so it can only fire on goals that
//! path would have taken. It never fires when the session has history: a
//! "спасибо" or "привет" there may answer a pending question, and that needs
//! the model.
//!
//! Opt-in: `AGENT_PLUGIN_SMALL_TALK_CANNED=on` (small talk must be on too).
//! `AGENT_PLUGIN_SMALL_TALK_REPLIES` may name a JSON file
//! `{"greeting": [...], "thanks": [...], "bye": [...], "how": [...]}` that
//! replaces the built-in replies per kind (a missing kind keeps the default).

use std::collections::BTreeMap;

pub const CANNED_ENV: &str = "AGENT_PLUGIN_SMALL_TALK_CANNED";
pub const REPLIES_ENV: &str = "AGENT_PLUGIN_SMALL_TALK_REPLIES";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Greeting,
    Thanks,
    Bye,
    How,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::Greeting => "greeting",
            Kind::Thanks => "thanks",
            Kind::Bye => "bye",
            Kind::How => "how",
        }
    }
}

const GREETING: &[&str] = &[
    "Привет! Что нужно?",
    "Привет. Слушаю.",
    "Здравствуй! Чем займёмся?",
];
const THANKS: &[&str] = &["Пожалуйста!", "Обращайся.", "Всегда рад."];
const BYE: &[&str] = &["Пока!", "До связи.", "Хорошего дня!"];
const HOW: &[&str] = &[
    "Всё штатно, работаю. Что нужно?",
    "Нормально, все системы в порядке. Чем помочь?",
    "Хорошо. Что делаем?",
];

const THANKS_WORDS: &[&str] = &[
    "спасибо",
    "спс",
    "благодарю",
    "пасиб",
    "мерси",
    "thanks",
    "thank",
    "thx",
];
const BYE_WORDS: &[&str] = &[
    "пока",
    "покеда",
    "бывай",
    "свидания",
    "встречи",
    "спокойной",
    "bye",
    "goodbye",
    "later",
];
const HOW_WORDS: &[&str] = &["дела", "жизнь", "how", "going"];

pub fn enabled() -> bool {
    matches!(
        std::env::var(CANNED_ENV)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "on" | "true" | "1" | "yes"
    )
}

/// What a small-talk goal is. Thanks and goodbye win over a greeting
/// ("привет и спасибо" thanks), a how-are-you wins over a bare greeting.
/// Call only on goals [`crate::smalltalk::is_small_talk`] accepted.
pub fn kind(goal: &str) -> Kind {
    let normalized = crate::smalltalk::normalize(goal);
    let words: Vec<&str> = normalized.split_whitespace().collect();
    let has = |set: &[&str]| words.iter().any(|w| set.contains(w));
    if has(THANKS_WORDS) {
        Kind::Thanks
    } else if has(BYE_WORDS) {
        Kind::Bye
    } else if has(HOW_WORDS) {
        Kind::How
    } else {
        Kind::Greeting
    }
}

fn builtin(kind: Kind) -> Vec<String> {
    let set = match kind {
        Kind::Greeting => GREETING,
        Kind::Thanks => THANKS,
        Kind::Bye => BYE,
        Kind::How => HOW,
    };
    set.iter().map(|s| s.to_string()).collect()
}

/// Replies from the operator's file, or `None` when unset or unusable
/// (logged once per call; a broken file never breaks small talk).
fn from_file() -> Option<BTreeMap<String, Vec<String>>> {
    let path = std::env::var(REPLIES_ENV).ok()?;
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    match std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|raw| serde_json::from_str(&raw).map_err(|e| e.to_string()))
    {
        Ok(map) => Some(map),
        Err(e) => {
            eprintln!("[agent] {REPLIES_ENV}={path}: {e}; using built-in replies");
            None
        }
    }
}

/// Replies for one kind: the operator's non-empty list, else the built-in one.
pub fn replies_for(kind: Kind, file: Option<&BTreeMap<String, Vec<String>>>) -> Vec<String> {
    file.and_then(|m| m.get(kind.key()))
        .map(|v| {
            v.iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| builtin(kind))
}

/// Pick one reply; `seed` rotates through the list (the caller passes the
/// clock so consecutive greetings rarely repeat).
pub fn pick(replies: &[String], seed: u64) -> Option<String> {
    if replies.is_empty() {
        None
    } else {
        Some(replies[(seed % replies.len() as u64) as usize].clone())
    }
}

/// The canned answer for a small-talk goal, or `None` when canned replies
/// are off or the session has history.
pub fn answer(goal: &str, has_history: bool, seed: u64) -> Option<String> {
    if !enabled() || has_history {
        return None;
    }
    let file = from_file();
    pick(&replies_for(kind(goal), file.as_ref()), seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_follow_the_words() {
        assert_eq!(kind("Привет!"), Kind::Greeting);
        assert_eq!(kind("доброе утро"), Kind::Greeting);
        assert_eq!(kind("спасибо большое"), Kind::Thanks);
        assert_eq!(kind("привет и спасибо"), Kind::Thanks);
        assert_eq!(kind("пока"), Kind::Bye);
        assert_eq!(kind("до свидания"), Kind::Bye);
        assert_eq!(kind("привет, как дела?"), Kind::How);
        assert_eq!(kind("how are you"), Kind::How);
        assert_eq!(kind("how is it going"), Kind::How);
    }

    #[test]
    fn operator_replies_replace_a_kind_and_keep_the_rest() {
        let mut m = BTreeMap::new();
        m.insert(
            "greeting".to_string(),
            vec!["  Йо  ".to_string(), " ".to_string()],
        );
        m.insert("thanks".to_string(), vec![]);
        assert_eq!(
            replies_for(Kind::Greeting, Some(&m)),
            vec!["Йо".to_string()]
        );
        assert_eq!(replies_for(Kind::Thanks, Some(&m)), builtin(Kind::Thanks));
        assert_eq!(replies_for(Kind::Bye, None), builtin(Kind::Bye));
    }

    #[test]
    fn pick_rotates_and_handles_empty() {
        let r = vec!["a".to_string(), "b".to_string()];
        assert_eq!(pick(&r, 0).as_deref(), Some("a"));
        assert_eq!(pick(&r, 3).as_deref(), Some("b"));
        assert_eq!(pick(&[], 1), None);
    }

    #[test]
    fn history_means_no_canned_answer() {
        assert!(answer("привет", true, 0).is_none());
    }
}
