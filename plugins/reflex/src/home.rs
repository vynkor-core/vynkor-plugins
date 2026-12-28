//! Which lamp or device a phrase means, by the live list of the `home` plugin.
//!
//! Strict on purpose: every word has to be understood. "The light in the
//! garage" when no garage is known goes to the big model, never to whatever
//! lamp happens to exist.

use serde_json::{json, Value};

use crate::rules::words;

/// More lamps than this at once is worth a second look.
const MAX_AT_ONCE: usize = 12;
const DIM_STEP: i64 = 25;

/// Beginnings of words that name neither a place nor a particular thing.
const PLAIN_RU: &[&str] = &[
    "включ",
    "выключ",
    "вруб",
    "выруб",
    "зажг",
    "зажиг",
    "зажеч",
    "погас",
    "гаси",
    "потуш",
    "туши",
    "свет",
    "ламп",
    "люстр",
    "освещен",
    "пожалуйст",
    "можешь",
    "сдела",
    "сейчас",
    "помощ",
    "ярч",
    "ярк",
    "тускл",
    "темн",
    "светл",
    "убав",
    "прибав",
    "приглуш",
    "горит",
    "провер",
    "скаж",
    "немног",
    "чуть",
    "весь",
    "всё",
    "все",
    "везде",
    "дома",
    "доме",
];
const PLAIN: &[&str] = &[
    "в",
    "во",
    "на",
    "у",
    "и",
    "а",
    "ли",
    "ты",
    "мне",
    "ка",
    "ну",
    "там",
    "по",
    "поставь",
    "эй",
    "слушай",
    "винкор",
    "алиса",
    "олли",
    "сири",
    "окей",
    "гугл",
    "turn",
    "switch",
    "put",
    "shut",
    "make",
    "on",
    "off",
    "out",
    "up",
    "down",
    "the",
    "a",
    "in",
    "at",
    "of",
    "to",
    "my",
    "me",
    "for",
    "is",
    "are",
    "it",
    "light",
    "lights",
    "lamp",
    "lamps",
    "lighting",
    "please",
    "can",
    "could",
    "you",
    "dim",
    "dimmer",
    "brighter",
    "bright",
    "darker",
    "brighten",
    "lower",
    "raise",
    "bit",
    "little",
    "all",
    "every",
    "everywhere",
    "whole",
    "house",
    "home",
    "room",
    "комнате",
    "комната",
    "комнату",
    "hey",
    "ok",
    "okay",
    "google",
    "vynkor",
    "alexa",
    "olly",
    "siri",
    "listen",
    "now",
    "check",
    "if",
    "tell",
    "still",
];

fn plain(w: &str) -> bool {
    PLAIN.contains(&w) || PLAIN_RU.iter().any(|p| w.starts_with(p))
}

/// The beginning that survives Russian endings: "кухня", "на кухне".
fn stem(w: &str) -> String {
    let n = w.chars().count();
    w.chars().take(3.max(n.saturating_sub(2))).collect()
}

/// Every word of `name` is in the phrase, up to its ending. Returns which
/// words of the phrase it used.
fn named(said: &[String], name: &str) -> Option<Vec<usize>> {
    let parts = words(name);
    if parts.is_empty() {
        return None;
    }
    parts
        .iter()
        .map(|p| {
            let stem = stem(p);
            said.iter()
                // a longer word that only begins the same is another word
                .position(|s| s.starts_with(&stem) && s.chars().count() <= p.chars().count() + 3)
        })
        .collect()
}

fn text<'a>(d: &'a Value, key: &str) -> Option<&'a str> {
    d[key].as_str().filter(|s| !s.trim().is_empty())
}

/// Things this may touch: no locks, nothing that wants a confirmation.
fn usable(home: &Value, light: bool) -> Vec<&Value> {
    let list = home["devices"].as_array().map(Vec::as_slice);
    list.unwrap_or_default()
        .iter()
        .filter(|d| {
            d["sensitive"] == false
                && d["read_only"] == false
                && (d["device_type"] == "light") == light
                && d["commands"]
                    .as_array()
                    .is_some_and(|c| ["on", "off"].iter().all(|x| c.contains(&json!(x))))
        })
        .collect()
}

/// The one room named, and the words that name it. `Err` when there are two.
fn room_in(said: &[String], home: &Value) -> Result<Option<(String, Vec<usize>)>, &'static str> {
    let rooms = home["rooms"].as_array().map(Vec::as_slice);
    let mut hit = rooms
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|r| named(said, r).map(|used| (r.to_string(), used)));
    match (hit.next(), hit.next()) {
        (Some(_), Some(_)) => Err("two rooms"),
        (one, _) => Ok(one),
    }
}

fn understood(said: &[String], used: &[usize]) -> bool {
    said.iter()
        .enumerate()
        .all(|(i, w)| used.contains(&i) || plain(w))
}

fn set(d: &Value, command: &str) -> Value {
    json!({"action": "home_set", "params": {"device": d["id"], "command": command}})
}

/// Steps and the answer template (Russian, English) for a home command.
pub type Plan = (Vec<Value>, Value);

pub fn plan(card: &str, phrase: &str, home: &Value) -> Result<Plan, &'static str> {
    match card.split_once('.') {
        Some(("light", what)) => light(what, phrase, home),
        Some(("device", what)) => device(what, phrase, home),
        _ => Err("not a home command"),
    }
}

/// A device's name and its aliases.
fn names(d: &Value) -> Vec<String> {
    let aliases = d["aliases"].as_array().map(Vec::as_slice);
    text(d, "name")
        .into_iter()
        .chain(aliases.unwrap_or_default().iter().filter_map(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn light(what: &str, phrase: &str, home: &Value) -> Result<Plan, &'static str> {
    let said = words(phrase);
    let all = usable(home, true);
    let room = room_in(&said, home)?;
    let everywhere = what == "all.off";
    let in_room = room.as_ref().map_or(&[][..], |(_, used)| used.as_slice());
    let mut called = None;
    let chosen: Vec<&Value> = if understood(&said, in_room) {
        match &room {
            Some((r, _)) => all.into_iter().filter(|d| d["room"] == json!(r)).collect(),
            None => all,
        }
    } else if everywhere {
        return Err("unknown place or thing");
    } else {
        // the words left over must be the name of exactly one light
        let mut hits = all.into_iter().filter_map(|d| {
            if room.as_ref().is_some_and(|(r, _)| d["room"] != json!(r)) {
                return None;
            }
            let name = names(d).into_iter().find(|n| {
                named(&said, n).is_some_and(|used| understood(&said, &[&used, in_room].concat()))
            })?;
            Some((d, name))
        });
        match (hits.next(), hits.next()) {
            (Some((d, name)), None) => {
                called = Some(name);
                vec![d]
            }
            (Some(_), Some(_)) => return Err("which light"),
            _ => return Err("unknown place or thing"),
        }
    };
    if chosen.is_empty() {
        return Err("no such light");
    }
    if chosen.len() > MAX_AT_ONCE {
        return Err("too many lights");
    }
    let first_room = &chosen[0]["room"];
    if room.is_none() && !everywhere && chosen.iter().any(|d| &d["room"] != first_room) {
        return Err("which room");
    }
    let place = called
        .or(room.map(|(r, _)| r))
        .map_or(String::new(), |x| format!(" ({x})"));
    let say =
        |ru: &str, en: &str| json!({"ru": format!("{ru}{place}."), "en": format!("{en}{place}.")});
    match (what, chosen.as_slice()) {
        ("on", _) => Ok((
            chosen.iter().map(|d| set(d, "on")).collect(),
            say("Свет включён", "Lights on"),
        )),
        ("off" | "all.off", _) => Ok((
            chosen.iter().map(|d| set(d, "off")).collect(),
            say("Свет выключен", "Lights off"),
        )),
        ("get", [one]) => Ok((
            vec![json!({"action": "home_state", "params": {"device": one["id"]}})],
            say(
                "Свет {state|on=включён|off=выключен}",
                "The light is {state|on=on|off=off}",
            ),
        )),
        ("dim" | "brighter", [one]) if one["dimmable"] == true => {
            let add = if what == "dim" { -DIM_STEP } else { DIM_STEP };
            let mut step = set(one, "on");
            step["params"]["brightness"] =
                json!({"$last": "brightness", "add": add, "min": 1, "max": 100});
            let read = json!({"action": "home_state", "params": {"device": one["id"]}});
            Ok((
                vec![read, step],
                say(
                    if what == "dim" {
                        "Приглушил свет"
                    } else {
                        "Сделал свет ярче"
                    },
                    if what == "dim" { "Dimmed" } else { "Brighter" },
                ),
            ))
        }
        ("get" | "dim" | "brighter", _) => Err("which light"),
        _ => Err("not wired"),
    }
}

fn device(what: &str, phrase: &str, home: &Value) -> Result<Plan, &'static str> {
    let said = words(phrase);
    let room = room_in(&said, home)?;
    let found: Vec<(&Value, String, Vec<usize>)> = usable(home, false)
        .into_iter()
        .filter(|d| room.as_ref().is_none_or(|(r, _)| d["room"] == json!(r)))
        .filter_map(|d| {
            names(d)
                .into_iter()
                .find_map(|n| named(&said, &n).map(|used| (d, n, used)))
        })
        .collect();
    let [(one, name, used)] = found.as_slice() else {
        return Err(if found.is_empty() {
            "no such device"
        } else {
            "which device"
        });
    };
    let mut used = used.clone();
    used.extend(room.iter().flat_map(|(_, u)| u));
    if !understood(&said, &used) {
        return Err("unknown place or thing");
    }
    let say = |ru: &str, en: &str| json!({"ru": format!("{name}: {ru}."), "en": format!("{name}: {en}.")});
    match what {
        "on" => Ok((vec![set(one, "on")], say("включено", "on"))),
        "off" => Ok((vec![set(one, "off")], say("выключено", "off"))),
        "get" => Ok((
            vec![json!({"action": "home_state", "params": {"device": one["id"]}})],
            say("{state|on=включено|off=выключено}", "{state|on=on|off=off}"),
        )),
        _ => Err("not wired"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str, room: Option<&str>, kind: &str) -> Value {
        json!({"id": id, "name": name, "room": room, "aliases": [], "device_type": kind,
               "sensitive": kind == "lock", "read_only": kind == "sensor", "dimmable": id == "k1",
               "commands": ["on", "off", "toggle"]})
    }

    fn home() -> Value {
        json!({"devices": [
            dev("k1", "Лампа", Some("кухня"), "light"),
            dev("b1", "Торшер", Some("спальня"), "light"),
            dev("b2", "Люстра", Some("спальня"), "light"),
            dev("kettle", "Чайник", Some("кухня"), "switch"),
            dev("fan", "Fan", Some("спальня"), "switch"),
            dev("door", "Входная дверь", None, "lock"),
        ], "rooms": ["кухня", "спальня"]})
    }

    fn ids(card: &str, say: &str) -> Result<Vec<String>, &'static str> {
        plan(card, say, &home()).map(|(steps, _)| {
            steps
                .iter()
                .map(|s| s["params"]["device"].as_str().unwrap().to_string())
                .collect()
        })
    }

    #[test]
    fn a_room_picks_its_lights() {
        assert_eq!(ids("light.on", "включи свет на кухне").unwrap(), ["k1"]);
        assert_eq!(
            ids("light.off", "погаси свет в спальне").unwrap(),
            ["b1", "b2"]
        );
        assert_eq!(ids("light.all.off", "выключи весь свет").unwrap().len(), 3);
    }

    #[test]
    fn a_light_goes_by_its_own_name_too() {
        let mut h = home();
        h["devices"][0]["aliases"] = json!(["kitchen light"]);
        let ids = |card, say| {
            plan(card, say, &h).map(|(s, _)| {
                assert_eq!(s.len(), 1);
                s[0]["params"]["device"].as_str().unwrap().to_string()
            })
        };
        assert_eq!(
            ids("light.off", "turn off the kitchen light").unwrap(),
            "k1"
        );
        assert_eq!(ids("light.on", "включи торшер").unwrap(), "b1");
        assert_eq!(ids("light.on", "включи торшер в спальне").unwrap(), "b1");
        // the name is known, the rest is not
        for (card, say) in [
            ("light.on", "включи торшер на кухне"),
            ("light.on", "включи торшер соседа"),
            ("light.off", "turn off the kitchen light and the garage"),
            ("light.all.off", "turn off every kitchen light"),
        ] {
            assert_eq!(ids(card, say), Err("unknown place or thing"), "{say}");
        }
    }

    #[test]
    fn doubt_is_passed_on() {
        assert_eq!(ids("light.on", "включи свет"), Err("which room"));
        assert_eq!(
            ids("light.on", "включи свет в гараже"),
            Err("unknown place or thing")
        );
        assert_eq!(
            ids("light.off", "turn office lights off"),
            Err("unknown place or thing")
        );
        assert_eq!(
            ids("light.on", "свет на кухне и в спальне"),
            Err("two rooms")
        );
        assert_eq!(
            ids("light.get", "горит ли свет в спальне"),
            Err("which light")
        );
        assert_eq!(
            plan(
                "light.on",
                "включи свет",
                &json!({"devices": [], "rooms": []})
            )
            .unwrap_err(),
            "no such light"
        );
    }

    #[test]
    fn one_known_room_needs_no_name() {
        let mut h = home();
        h["devices"].as_array_mut().unwrap().truncate(1);
        assert!(plan("light.on", "включи свет", &h).is_ok());
        assert!(plan("light.on", "включи свет в подвале", &h).is_err());
    }

    #[test]
    fn dimming_starts_from_the_present_level() {
        let (steps, _) = plan("light.dim", "приглуши свет на кухне", &home()).unwrap();
        assert_eq!(steps[1]["params"]["brightness"]["add"], -25);
        // two lamps there, and neither can be dimmed
        assert!(plan("light.dim", "приглуши свет в спальне", &home()).is_err());
    }

    #[test]
    fn devices_go_by_name_and_locks_never() {
        assert_eq!(ids("device.on", "включи чайник").unwrap(), ["kettle"]);
        assert_eq!(ids("device.off", "turn off the fan").unwrap(), ["fan"]);
        assert_eq!(
            ids("device.on", "включи чайник в спальне"),
            Err("no such device")
        );
        assert_eq!(ids("device.on", "включи пылесос"), Err("no such device"));
        assert_eq!(
            ids("device.on", "включи входную дверь"),
            Err("no such device")
        );
        assert!(ids("device.on", "включи чайник соседа").is_err());
    }
}
