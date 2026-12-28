//! "What time is it" is answered from the clock of this computer.

use chrono::{Datelike, NaiveDateTime};
use serde_json::{json, Value};

const DAYS_RU: [&str; 7] = [
    "понедельник",
    "вторник",
    "среда",
    "четверг",
    "пятница",
    "суббота",
    "воскресенье",
];
const MONTHS_RU: [&str; 12] = [
    "января",
    "февраля",
    "марта",
    "апреля",
    "мая",
    "июня",
    "июля",
    "августа",
    "сентября",
    "октября",
    "ноября",
    "декабря",
];

pub fn time(now: NaiveDateTime) -> Value {
    let t = now.format("%H:%M");
    json!({"ru": format!("Сейчас {t}."), "en": format!("It is {t}.")})
}

pub fn date(now: NaiveDateTime) -> Value {
    let day = DAYS_RU[now.weekday().num_days_from_monday() as usize];
    let month = MONTHS_RU[now.month0() as usize];
    json!({
        "ru": format!("Сегодня {day}, {} {month} {}.", now.day(), now.year()),
        "en": now.format("Today is %A, %B %-d, %Y.").to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_the_time_and_the_date() {
        let now = NaiveDateTime::parse_from_str("2026-12-26 09:05", "%Y-%m-%d %H:%M").unwrap();
        assert_eq!(time(now)["ru"], "Сейчас 09:05.");
        assert_eq!(date(now)["ru"], "Сегодня суббота, 26 декабря 2026.");
        assert_eq!(date(now)["en"], "Today is Saturday, December 26, 2026.");
    }
}
