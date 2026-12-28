//! The fixed list of commands the model picks from, and what each one calls.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::rules;

const FILE: &str = include_str!("../assets/cards.json");
/// "skip ahead" without a length.
const SEEK_DEFAULT_S: i64 = 10;

#[derive(Debug, Deserialize)]
pub struct Deck {
    pub system: String,
    pub cards: Vec<Card>,
}

#[derive(Debug, Deserialize)]
pub struct Card {
    pub id: String,
    pub short: String,
    /// Empty: the command is recognised but still belongs to the big model
    /// (it needs a confirmation or words of its own), or, for lights,
    /// devices and the clock, that code makes the plan.
    #[serde(default)]
    pub steps: Vec<Value>,
    #[serde(default)]
    pub reply: Value,
    /// What to say when the list in `reply` is empty.
    #[serde(default)]
    pub empty: Value,
}

impl Deck {
    pub fn load() -> Self {
        serde_json::from_str(FILE).expect("assets/cards.json is checked by tests")
    }

    /// The system message exactly as the model saw it in training.
    pub fn prompt(&self) -> String {
        let list: Vec<String> = self
            .cards
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} {}", i + 1, c.short))
            .collect();
        format!("{}\n{}", self.system, list.join("\n"))
    }
}

impl Card {
    /// Needs the list of devices to know what is meant.
    pub fn is_home(&self) -> bool {
        self.id.starts_with("light.") || self.id.starts_with("device.")
    }

    /// Steps with the values from the phrase filled in, or why they cannot be.
    pub fn plan(&self, text: &str) -> Result<Vec<Value>, &'static str> {
        if self.steps.is_empty() {
            return Err("not wired");
        }
        // "louder by 20" and "raise it to 50" are not a plain step up
        if (self.id.ends_with(".up") || self.id.ends_with(".down"))
            && !rules::numbers(text).is_empty()
        {
            return Err("number in a step command");
        }
        let mut steps = self.steps.clone();
        for step in &mut steps {
            let Some(params) = step["params"].as_object_mut() else {
                return Err("broken card");
            };
            for v in params.values_mut() {
                let filled = match v.as_str() {
                    Some("$percent") => json!(rules::percent(text).ok_or("no level")?),
                    Some("$ms") => json!(seek(text)?),
                    Some("$ms|3600000") => json!(focus(text)?),
                    Some("$-ms") => json!(-seek(text)?),
                    _ => continue,
                };
                *v = filled;
            }
        }
        Ok(steps)
    }
}

/// An hour, unless the phrase names a time.
fn focus(text: &str) -> Result<i64, &'static str> {
    match rules::seconds(text) {
        Some(s @ 60..=86_400) => Ok(s * 1000),
        None if rules::numbers(text).is_empty() => Ok(3_600_000),
        _ => Err("unclear length"),
    }
}

fn seek(text: &str) -> Result<i64, &'static str> {
    match rules::seconds(text) {
        Some(s) => Ok(s * 1000),
        None if rules::numbers(text).is_empty() => Ok(SEEK_DEFAULT_S * 1000),
        None => Err("number without a unit"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(id: &str, text: &str) -> Result<Vec<Value>, &'static str> {
        let deck = Deck::load();
        deck.cards.iter().find(|c| c.id == id).unwrap().plan(text)
    }

    #[test]
    fn wired_cards_have_both_replies() {
        for c in Deck::load().cards {
            if !c.steps.is_empty() {
                assert!(c.reply["ru"].is_string(), "{}", c.id);
                assert!(c.reply["en"].is_string(), "{}", c.id);
            }
        }
    }

    #[test]
    fn values_come_from_the_phrase() {
        assert_eq!(
            plan("volume.set", "громкость сорок").unwrap()[0]["params"]["percent"],
            40
        );
        assert!(plan("volume.set", "поставь громкость").is_err());
        assert_eq!(
            plan("seek.back", "назад на минуту").unwrap()[0]["params"]["offset_ms"],
            -60_000
        );
        assert_eq!(
            plan("seek.forward", "перемотай вперёд").unwrap()[0]["params"]["offset_ms"],
            10_000
        );
        assert!(plan("seek.forward", "вперёд на 30").is_err());
    }

    #[test]
    fn a_step_command_with_a_number_is_passed_on() {
        assert_eq!(plan("volume.up", "сделай громче").unwrap().len(), 2);
        assert!(plan("volume.up", "громче на 20").is_err());
    }
}
