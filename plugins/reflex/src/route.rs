//! From a phrase to a decision: stop rules, the model, the threshold, values.

use serde_json::{json, Value};

use crate::cards::{Card, Deck};
use crate::model::Pick;
use crate::{clock, home, rules};

/// Longer phrases are rarely one plain command.
const MAX_WORDS: usize = 15;

/// Why the model need not even be asked.
pub fn refuse(text: &str) -> Option<String> {
    match rules::words(text).len() {
        0 => Some("empty".into()),
        n if n > MAX_WORDS => Some("long".into()),
        _ => rules::stop(text, None),
    }
}

pub fn pass(reason: &str) -> Value {
    json!({"decision": "pass", "reason": reason})
}

fn card<'a>(deck: &'a Deck, pick: &Pick) -> Option<&'a Card> {
    let number = pick.answer.parse::<usize>().ok()?;
    deck.cards.get(number.checked_sub(1)?)
}

/// Lights and devices are found in the live list of the `home` plugin.
pub fn wants_home(deck: &Deck, pick: &Pick) -> bool {
    card(deck, pick).is_some_and(|c| c.is_home())
}

/// `act` with ready calls, or `pass` with the reason. `devices` is the answer
/// of `home_devices`, asked for only when [`wants_home`].
pub fn decide(deck: &Deck, text: &str, pick: &Pick, threshold: f64, devices: &Value) -> Value {
    let number = pick.answer.parse::<usize>().ok();
    let card = card(deck, pick);
    let mut out = match (number, card) {
        (Some(0), _) => pass("none fits"),
        (_, None) => pass("not a card"),
        (_, Some(card)) if pick.sure >= threshold => act(card, text, devices),
        // also when the sureness is not a number
        (_, Some(_)) => pass("not sure"),
    };
    out["sure"] = json!((pick.sure * 1e4).round() / 1e4);
    if let Some(card) = card {
        out["card"] = json!(card.id);
    }
    out
}

fn act(card: &Card, text: &str, devices: &Value) -> Value {
    if let Some(why) = rules::stop(text, Some(&card.id)) {
        return pass(&why);
    }
    let plan = match card.id.as_str() {
        "time.now" | "date.now" if !rules::numbers(text).is_empty() => Err("another day"),
        "time.now" => Ok((vec![], clock::time(chrono::Local::now().naive_local()))),
        "date.now" => Ok((vec![], clock::date(chrono::Local::now().naive_local()))),
        id if card.is_home() => home::plan(id, text, devices),
        _ => card.plan(text).map(|steps| (steps, card.reply.clone())),
    };
    match plan {
        Err(why) => pass(why),
        Ok((steps, reply)) => {
            let russian = text
                .chars()
                .any(|c| matches!(c, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё'));
            let lang = if russian { "ru" } else { "en" };
            let mut out = json!({"decision": "act", "steps": steps, "reply": reply[lang]});
            if card.empty.is_object() {
                out["empty"] = card.empty[lang].clone();
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decided(id: &str, sure: f64, text: &str) -> Value {
        let deck = Deck::load();
        let n = deck.cards.iter().position(|c| c.id == id).unwrap() + 1;
        let answer = n.to_string();
        decide(&deck, text, &Pick { answer, sure }, 0.95, &Value::Null)
    }

    #[test]
    fn sure_and_wired_acts() {
        let d = decided("volume.up", 0.99, "сделай громче");
        assert_eq!(d["decision"], "act");
        assert_eq!(d["steps"][1]["action"], "sys_volume_set");
        assert_eq!(d["reply"], "Громкость {percent}%.");
        assert_eq!(
            decided("battery.get", 0.99, "battery?")["reply"],
            "Battery {percent}%."
        );
    }

    #[test]
    fn doubt_and_unwired_cards_pass() {
        assert_eq!(
            decided("volume.up", 0.94, "сделай громче")["reason"],
            "not sure"
        );
        assert_eq!(
            decided("volume.up", f64::NAN, "сделай громче")["decision"],
            "pass"
        );
        assert_eq!(
            decided("lock.screen", 0.99, "заблокируй экран")["reason"],
            "not wired"
        );
        assert_eq!(
            decided("light.off", 0.99, "выключи свет")["decision"],
            "pass"
        );
    }

    #[test]
    fn the_clock_answers_at_once_but_only_for_now_and_here() {
        let d = decided("time.now", 0.99, "который час");
        assert_eq!(d["steps"], json!([]));
        assert!(d["reply"].as_str().unwrap().starts_with("Сейчас "));
        assert_eq!(
            decided("time.now", 0.99, "который час в токио")["reason"],
            "other place"
        );
        assert_eq!(
            decided("date.now", 0.99, "какой день недели 8 марта")["reason"],
            "another day"
        );
    }

    #[test]
    fn lists_say_when_they_are_empty() {
        let d = decided("tasks.list", 0.99, "покажи задачи");
        assert_eq!(d["empty"], "Задач нет.");
        assert_eq!(d["steps"][0]["params"]["status"], "pending");
    }

    #[test]
    fn odd_answers_pass() {
        let deck = Deck::load();
        for answer in ["0", "", "99", "-1", "1 2", "громче"] {
            let p = Pick {
                answer: answer.into(),
                sure: 1.0,
            };
            assert_eq!(
                decide(&deck, "сделай громче", &p, 0.95, &Value::Null)["decision"],
                "pass",
                "{answer}"
            );
        }
    }

    #[test]
    fn hard_stops_do_not_reach_the_model() {
        assert!(refuse("не выключай музыку").is_some());
        assert!(refuse("сделай громче и выключи свет").is_some());
        assert!(refuse("  ").is_some());
        assert!(refuse(&"громче ".repeat(16)).is_some());
        assert_eq!(refuse("сделай громче"), None);
    }
}
