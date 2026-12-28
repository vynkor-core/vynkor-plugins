//! Answers to the plainest requests without a second call to the model: "какой
//! заряд?" is answered from the result of `sys_battery`, which the model would
//! only put into words. On unless `AGENT_PLUGIN_QUICK_ANSWERS=off`.
//!
//! It must never answer something else than what was asked, so everything has to
//! fit: a short request for one thing, its first tool call, a word of the
//! request that names the subject, no word that asks for more, a known language
//! and a plain result. Otherwise the model answers as always.

use serde_json::Value;

pub const ENV: &str = "AGENT_PLUGIN_QUICK_ANSWERS";

pub fn on() -> bool {
    !std::env::var(ENV).is_ok_and(|v| matches!(v.trim(), "off" | "0" | "false"))
}

/// Beginnings of words that ask for more than the bare fact.
const MORE: &[&str] = &[
    "почему",
    "зачем",
    "когда",
    "если",
    "можеш",
    "можно",
    "умееш",
    "блок",
    "виджет",
    "совет",
    "хватит",
    "долго",
    "быстро",
    "нормал",
    "хорош",
    "плох",
    "истори",
    "график",
    "вчера",
    "сегодня",
    "завтра",
    "проверь",
    "сравни",
    "why",
    "when",
    "if",
    "can",
    "could",
    "widget",
    "block",
    "how long",
    "last",
    "history",
    "yesterday",
    "today",
    "tomorrow",
    "should",
    "enough",
    "compare",
    "check",
];

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    Ru,
    En,
}

fn lang(goal: &str) -> Option<Lang> {
    let cyrillic = goal.chars().any(|c| ('а'..='я').contains(&c) || c == 'ё');
    if cyrillic {
        // Uzbek, Ukrainian and others have letters Russian does not
        let other = goal.chars().any(|c| "ўқғҳіїєґәөүұһң".contains(c));
        return (!other).then_some(Lang::Ru);
    }
    const EN: &[&str] = &[
        "the", "what", "what's", "is", "my", "set", "turn", "how", "much", "make", "to", "add",
        "show", "start",
    ];
    goal.split_whitespace()
        .any(|w| EN.contains(&w))
        .then_some(Lang::En)
}

fn has(goal: &str, stems: &[&str]) -> bool {
    let padded = format!(" {goal}");
    stems.iter().any(|s| padded.contains(&format!(" {s}")))
}

fn whole(v: &Value) -> Option<i64> {
    v.as_f64().map(|f| f.round() as i64)
}

/// "5 мин", "1 ч 30 мин", "45 с"
fn span(secs: i64, l: Lang) -> String {
    let (h, m, s) = match l {
        Lang::Ru => ("ч", "мин", "с"),
        Lang::En => ("h", "min", "s"),
    };
    // a second or two went by since it was set
    let secs = if secs % 60 >= 57 {
        secs + 60 - secs % 60
    } else {
        secs
    };
    [(secs / 3600, h), (secs % 3600 / 60, m), (secs % 60, s)]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, u)| format!("{n} {u}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn answer(goal: &str, tool: &str, r: &Value) -> Option<String> {
    if !crate::templates::simple_goal(goal) {
        return None;
    }
    let goal = crate::smalltalk::normalize(goal);
    if has(&goal, MORE) {
        return None;
    }
    let l = lang(&goal)?;
    let say = |ru: String, en: String| Some(if l == Lang::Ru { ru } else { en });
    let phone = has(&goal, &["телефон", "смартфон", "pixel", "phone"]);
    match tool.rsplit('.').next()? {
        "sys_battery"
            if !phone && has(&goal, &["заряд", "батаре", "процент", "battery", "charge"]) =>
        {
            let p = whole(&r["percent"])?;
            match r["state"].as_str()? {
                "charging" => say(format!("{p}%, заряжается."), format!("{p}%, charging.")),
                "discharging" => say(format!("{p}%, от батареи."), format!("{p}%, on battery.")),
                "full" => say(format!("{p}%, от сети."), format!("{p}%, plugged in.")),
                _ => None,
            }
        }
        "battery" if phone && has(&goal, &["заряд", "батаре", "процент", "battery", "charge"]) =>
        {
            let p = whole(&r["level_percent"])?;
            if r["is_charging"].as_bool()? {
                say(
                    format!("На телефоне {p}%, заряжается."),
                    format!("The phone is at {p}%, charging."),
                )
            } else {
                say(
                    format!("На телефоне {p}%."),
                    format!("The phone is at {p}%."),
                )
            }
        }
        "sys_volume_set" | "sys_volume_step"
            if r["muted"] == false
                && has(
                    &goal,
                    &[
                        "громк",
                        "громч",
                        "тиш",
                        "потиш",
                        "погромч",
                        "звук",
                        "volume",
                        "louder",
                        "quieter",
                    ],
                ) =>
        {
            let p = whole(&r["percent"])?;
            say(format!("Громкость {p}%."), format!("Volume {p}%."))
        }
        "sys_brightness_set" | "sys_brightness_step"
            if !phone
                && has(
                    &goal,
                    &[
                        "ярк",
                        "ярч",
                        "темн",
                        "поярч",
                        "потемн",
                        "светл",
                        "brightness",
                        "brighter",
                        "dimmer",
                    ],
                ) =>
        {
            let p = whole(&r["percent"])?;
            say(format!("Яркость {p}%."), format!("Brightness {p}%."))
        }
        "flashlight" if has(&goal, &["включ", "выключ", "вкл", "выкл", "turn"]) => {
            if r["on"].as_bool()? {
                say("Фонарик включён.".into(), "The flashlight is on.".into())
            } else {
                say("Фонарик выключен.".into(), "The flashlight is off.".into())
            }
        }
        "timer_set" if has(&goal, &["таймер", "timer"]) => {
            let t = span(r["remaining_seconds"].as_i64().filter(|s| *s > 0)?, l);
            say(
                format!("Таймер на {t} запущен."),
                format!("The timer is set for {t}."),
            )
        }
        "task_list"
            if has(
                &goal,
                &["какие", "покажи", "список", "что", "what", "show", "list"],
            ) && has(&goal, &["задач", "дел", "tasks", "to do"]) =>
        {
            let tasks = r["tasks"].as_array()?;
            if tasks.is_empty() {
                return say("Открытых задач нет.".into(), "No open tasks.".into());
            }
            // a deadline, a mark or a long list is worth the model's words
            let plain = tasks.len() <= 5
                && r["total"].as_u64() == Some(tasks.len() as u64)
                && tasks
                    .iter()
                    .all(|t| t["due_ms"].is_null() && t["done"] == false);
            let titles: Option<Vec<&str>> = tasks.iter().map(|t| t["title"].as_str()).collect();
            let titles = titles.filter(|_| plain)?.join("; ");
            say(format!("Задачи: {titles}."), format!("Tasks: {titles}."))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_requests_are_answered_in_their_language() {
        let b = json!({"percent": 97.89, "state": "discharging"});
        let say = |g: &str, t: &str, r: &Value| answer(g, t, r);
        assert_eq!(
            say("Какой заряд?", "sys_battery", &b).unwrap(),
            "98%, от батареи."
        );
        assert_eq!(
            say("what is my battery at", "sys_battery", &b).unwrap(),
            "98%, on battery."
        );
        let v = json!({"percent": 40, "muted": false});
        assert_eq!(
            say("сделай потише", "sys_volume_step", &v).unwrap(),
            "Громкость 40%."
        );
        let t = json!({"remaining_seconds": 299});
        assert_eq!(
            say("поставь таймер на 5 минут", "timer_set", &t).unwrap(),
            "Таймер на 5 мин запущен."
        );
        let p = json!({"is_charging": false, "level_percent": 100});
        assert_eq!(
            say(
                "сколько заряда на телефоне?",
                "pixel-6-pro-tail.battery",
                &p
            )
            .unwrap(),
            "На телефоне 100%."
        );
        assert_eq!(span(5400, Lang::Ru), "1 ч 30 мин");
    }

    #[test]
    fn anything_that_asks_for_more_goes_to_the_model() {
        let b = json!({"percent": 97, "state": "full"});
        for g in [
            "почему батарея садится",
            "на сколько хватит заряда",
            "можешь добавить блок с зарядом",
            "какой заряд и какая погода",
            "сколько заряда на телефоне",
            "как дела у ноутбука",
            "батарея",
            "batareya qancha",
            "заряд қанча",
        ] {
            let got = answer(g, "sys_battery", &b);
            assert!(got.is_none() || g == "батарея", "{g}: {got:?}");
        }
        assert!(answer("какой заряд", "sys_battery", &json!({"state": "full"})).is_none());
        assert!(answer(
            "сделай громче",
            "sys_volume_step",
            &json!({"percent": 5, "muted": true})
        )
        .is_none());
        let due = json!({"total": 1, "tasks": [{"title": "a", "due_ms": 5, "done": false}]});
        assert!(answer("какие у меня задачи", "task_list", &due).is_none());
    }
}
