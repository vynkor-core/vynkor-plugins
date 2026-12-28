//! What code decides without the model: numbers, times and hard stops.
//!
//! A stop only hands the phrase to the big model, so a false stop is cheap
//! and a missed one is not. `assets/rules.tsv` is the contract; the training
//! repository checks its own copy of these rules against the same file.

use std::sync::OnceLock;

use fancy_regex::Regex;

const NUMBERS: &[(&str, i64)] = &[
    ("ноль", 0),
    ("один", 1),
    ("два", 2),
    ("три", 3),
    ("четыре", 4),
    ("пять", 5),
    ("шесть", 6),
    ("семь", 7),
    ("восемь", 8),
    ("девять", 9),
    ("десять", 10),
    ("одиннадцать", 11),
    ("двенадцать", 12),
    ("тринадцать", 13),
    ("четырнадцать", 14),
    ("пятнадцать", 15),
    ("шестнадцать", 16),
    ("семнадцать", 17),
    ("восемнадцать", 18),
    ("девятнадцать", 19),
    ("zero", 0),
    ("one", 1),
    ("two", 2),
    ("three", 3),
    ("four", 4),
    ("five", 5),
    ("six", 6),
    ("seven", 7),
    ("eight", 8),
    ("nine", 9),
    ("ten", 10),
    ("eleven", 11),
    ("twelve", 12),
    ("thirteen", 13),
    ("fourteen", 14),
    ("fifteen", 15),
    ("sixteen", 16),
    ("seventeen", 17),
    ("eighteen", 18),
    ("nineteen", 19),
    ("двадцать", 20),
    ("тридцать", 30),
    ("сорок", 40),
    ("пятьдесят", 50),
    ("шестьдесят", 60),
    ("семьдесят", 70),
    ("восемьдесят", 80),
    ("девяносто", 90),
    ("twenty", 20),
    ("thirty", 30),
    ("forty", 40),
    ("fifty", 50),
    ("sixty", 60),
    ("seventy", 70),
    ("eighty", 80),
    ("ninety", 90),
    ("двадцати", 20),
    ("тридцати", 30),
    ("сорока", 40),
    ("пятидесяти", 50),
    ("шестидесяти", 60),
    ("семидесяти", 70),
    ("восьмидесяти", 80),
    ("девяноста", 90),
    ("одну", 1),
    ("две", 2),
    ("десяти", 10),
    ("пяти", 5),
    ("сто", 100),
    ("ста", 100),
    ("hundred", 100),
    ("пару", 2),
    ("пара", 2),
    ("couple", 2),
];

const STOPS: &[(&str, &str)] = &[
    (
        "ban",
        r#"\bне (?:надо )?(?:смей |вздумай )?(?:включ|выключ|врубa?|вруб|выруб|став|постав|дела|сдела|трога|трон|убав|прибав|увелич|уменьш|гас|пога|зажиг|зажг|блокир|заблокир|перемат|перемот|останав|останов|глуш|заглуш|пауз|переключ|запуск|запуст|показыв|покаж|открыв|откр|закрыв|закр|прибавл|убавл|мен|поме|шуми|ор)\w*\b(?! (?:беспокоить))|\b(?:don't|do not|never|dont) (?:you )?(?:dare )?(?:turn|make|set|play|pause|skip|show|open|close|lock|mute|unmute|raise|lower|stop|start|put|touch|dim|change|rewind|switch|hit|kill|cut|resume|go|do)\b"#,
    ),
    (
        "question",
        r#"^(?:а |ну |слушай )?(?:почему|зачем|отчего)\b|^(?:а |ну |слушай )?как (?:мне |можно |тут |правильно )?\w+(?:ть|ти|чь|ться)\b|^(?:and |so )?(?:why|how (?:to|do i|can i|does|did))\b|\bчто (?:значит|будет если|такое)\b|\bwhat (?:does .* mean|happens if)\b"#,
    ),
    (
        "retold",
        r#"\b(?:сказал\w*|говорил\w*|просил\w*|крикнул\w*|said|told|asked)\b|^(?:переведи|напиши|отправь|скажи \w+ чтобы|translate|text|write|tell \w+ to)\b"#,
    ),
    (
        "condition",
        r#"^(?:если|когда|как только|if|when|once|after|as soon as)\b|(?<!check)(?<!see)(?<!tell me)(?<!know)(?<!узнай)(?<!проверь) (?:если|когда|как только|if|when|once|as soon as)\b"#,
    ),
    (
        "delay",
        r#"\b(?:завтра|послезавтра|вчера|потом|позже|tomorrow|yesterday|later|tonight)\b|\bчерез (?!дорогу)\w+|\bin (?:an?|half|\d+|\w+) (?:\w+ )?(?:hours?|minutes?|seconds?)\b|\bв (?:\d+|\w+) (?:час\w*|утра|вечера)\b|\bat (?:\d+|\w+) (?:o'clock|am|pm)\b"#,
    ),
    (
        "two",
        r#"\b(?:и|а потом|потом|затем) (?:еще )?(?:включ|выключ|врубa?|вруб|выруб|став|постав|дела|сдела|трога|трон|убав|прибав|увелич|уменьш|гас|пога|зажиг|зажг|блокир|заблокир|перемат|перемот|останав|останов|глуш|заглуш|пауз|переключ|запуск|запуст|показыв|покаж|открыв|откр|закрыв|закр|прибавл|убавл|мен|поме|шуми|ор)\w*\b|(?<!ahead)(?<!try) and (?:then )?(?:turn|make|set|play|pause|skip|show|open|close|lock|mute|unmute|raise|lower|stop|start|put|touch|dim|change|rewind|switch|hit|kill|cut|resume|go|do)\b|\bthen (?:turn|make|set|play|pause|skip|show|open|close|lock|mute|unmute|raise|lower|stop|start|put|touch|dim|change|rewind|switch|hit|kill|cut|resume|go|do)\b"#,
    ),
];

const THINGS: &[(&str, &str)] = &[
    (
        "phone",
        r#"телефон\w*|смартфон\w*|айфон\w*|phone|iphone|smartphone"#,
    ),
    ("tv", r#"телевизор\w*|телек\w*|телик\w*|тв|tv|television"#),
    (
        "appliance",
        r#"чайник\w*|утюг\w*|пылесос\w*|вентилятор\w*|кондиционер\w*|обогревател\w*|отоплени\w*|духовк\w*|плит[уаые]|стиральн\w*|посудомо\w*|кофеварк\w*|микроволнов\w*|увлажнител\w*|розетк\w*|камин\w*|kettle|iron|vacuum|fan|air conditioner|heater|heating|oven|stove|washing machine|dishwasher|coffee (?:maker|machine)|microwave|humidifier|socket|boiler"#,
    ),
    (
        "door",
        r#"двер\w*|окн[оауе]|штор\w*|жалюзи|ворота|гараж\w*|doors?|windows?|curtains?|blinds?|gate|garage"#,
    ),
    (
        "computer",
        r#"комп(?:а|у|ом|е|ьютер\w*)?|ноут\w*|computer|laptop|pc"#,
    ),
];

/// Cards that may speak of the computer itself.
const COMPUTER: &[&str] = &[
    "battery.get",
    "brightness.down",
    "brightness.get",
    "brightness.set",
    "brightness.up",
    "bt.devices",
    "bt.off",
    "bt.on",
    "dnd.on",
    "lock.screen",
    "mute.off",
    "mute.on",
    "power.performance",
    "power.saver",
    "system.info",
    "system.load",
    "volume.down",
    "volume.get",
    "volume.set",
    "volume.up",
    "wifi.scan",
    "wifi.status",
];

const OTHER_PLACE: &str = r#"\b(?:в|во|на|in|at) (?!(?:улиц\w*|дворе|двор|окном|город\w*|нас|доме|данный|целом|outside|the city|general|town|here|there|the street|сегодня)\b)[a-zа-я]{3,}"#;
const AT_THE_DOOR: &str = r"\b(?:at the door|в дверь|за дверью|у двери)\b";
const RINGING: &str = r"\b(?:телефон звонит|звонит телефон|phone is ringing|phone's ringing|on the phone|по телефону)\b";
const DND: &str = r"\b(?:не (?:беспокоить|мешать|отвлекать)|do not disturb|don't disturb)\b";

struct Rules {
    stops: Vec<(&'static str, Regex)>,
    things: Vec<(&'static str, Regex)>,
    place: Regex,
    door: Regex,
    ringing: Regex,
    dnd: Regex,
}

fn re(p: &str) -> Regex {
    Regex::new(p).expect("patterns are checked by tests")
}

/// A pattern the engine gives up on counts as a hit: stopping is the safe side.
fn hit(r: &Regex, t: &str) -> bool {
    r.is_match(t).unwrap_or(true)
}

fn rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| Rules {
        stops: STOPS.iter().map(|(n, p)| (*n, re(p))).collect(),
        things: THINGS
            .iter()
            .map(|(n, p)| (*n, re(&format!(r"\b(?:{p})\b"))))
            .collect(),
        place: re(OTHER_PLACE),
        door: re(AT_THE_DOOR),
        ringing: re(RINGING),
        dnd: re(DND),
    })
}

/// Lowercase words and numbers; "don't" stays one word.
pub fn words(text: &str) -> Vec<String> {
    static W: OnceLock<Regex> = OnceLock::new();
    let t = text
        .to_lowercase()
        .replace('\u{2019}', "'")
        .replace('ё', "е");
    W.get_or_init(|| re(r"[0-9]+|[a-zа-я]+(?:'[a-z]+)?"))
        .find_iter(&t)
        .filter_map(Result::ok)
        .map(|m| m.as_str().to_string())
        .collect()
}

fn number(w: &str) -> Option<i64> {
    if w.starts_with(|c: char| c.is_ascii_digit()) {
        return w.parse().ok();
    }
    NUMBERS.iter().find(|(k, _)| *k == w).map(|(_, n)| *n)
}

/// Every whole number, digits or words: (value, index of the word after it).
pub fn numbers(text: &str) -> Vec<(i64, usize)> {
    let w = words(text);
    let (mut found, mut i) = (Vec::new(), 0);
    while i < w.len() {
        let start = i;
        i += 1;
        let Some(mut n) = number(&w[start]) else {
            continue;
        };
        let spelled = !w[start].starts_with(|c: char| c.is_ascii_digit());
        if spelled && (20..=90).contains(&n) && i < w.len() {
            // "thirty five"; a digit after a word is a new number
            let ones = NUMBERS.iter().find(|(k, _)| *k == w[i]).map(|(_, n)| *n);
            if let Some(ones @ 1..=9) = ones {
                n += ones;
                i += 1;
            }
        }
        found.push((n, i));
    }
    found
}

/// 0..100, or `None` when there is no level or more than one.
pub fn percent(text: &str) -> Option<i64> {
    let mut found: Vec<i64> = numbers(text).into_iter().map(|(n, _)| n).collect();
    let w = words(text);
    let any = |starts: &[&str], whole: &[&str]| {
        w.iter()
            .any(|x| whole.contains(&x.as_str()) || starts.iter().any(|s| x.starts_with(s)))
    };
    if any(&["половин"], &["наполовину", "half", "halfway"]) {
        found.push(50);
    }
    if any(
        &["максимум", "максимальн"],
        &["полную", "max", "maximum", "full"],
    ) {
        found.push(100);
    }
    if any(&["минимум", "минимальн"], &["min", "minimum"]) {
        found.push(0);
    }
    match found[..] {
        [n @ 0..=100] => Some(n),
        _ => None,
    }
}

fn unit(w: &str) -> Option<i64> {
    match w {
        "сек" | "second" | "seconds" | "sec" | "secs" => Some(1),
        "мин" | "minute" | "minutes" | "min" | "mins" => Some(60),
        "час" | "часа" | "часов" | "часик" | "hour" | "hours" => Some(3600),
        _ if w.starts_with("секунд") => Some(1),
        _ if w.starts_with("минут") => Some(60),
        _ => None,
    }
}

/// Length of time in seconds.
pub fn seconds(text: &str) -> Option<i64> {
    static FIXED: OnceLock<Vec<(Regex, i64)>> = OnceLock::new();
    let w = words(text);
    let t = w.join(" ");
    let fixed = FIXED.get_or_init(|| {
        vec![
            (re(r"\bполминут\w*|\bhalf a minute\b"), 30),
            (re(r"\bполтор\w+ минут\w*|\bminute and a half\b"), 90),
            (re(r"\bполчас\w*|\bhalf an hour\b"), 1800),
        ]
    });
    if let Some((_, s)) = fixed.iter().find(|(r, _)| hit(r, &t)) {
        return Some(*s);
    }
    let counted = numbers(text);
    let at = |i: usize| {
        counted
            .iter()
            .find(|(_, after)| *after == i)
            .map(|(n, _)| *n)
    };
    let mut total = None;
    for (i, x) in w.iter().enumerate() {
        if let Some(size) = unit(x) {
            // "two minutes", "a couple of minutes", and a bare "minute" is one
            let of = i > 0 && w[i - 1] == "of";
            let n = at(i).or(if of { at(i - 1) } else { None }).unwrap_or(1);
            total = Some(n.checked_mul(size)?.checked_add(total.unwrap_or(0))?);
        }
    }
    total
}

/// Why this must not run (as `card`, when one is given).
pub fn stop(text: &str, card: Option<&str>) -> Option<String> {
    let r = rules();
    // a reason, not a target: "someone's at the door", "the phone is ringing"
    let mut t = r.door.replace_all(&words(text).join(" "), "").into_owned();
    let ringing = hit(&r.ringing, &t);
    if card.is_none_or(|c| c == "dnd.on") {
        t = r.dnd.replace_all(&t, "").into_owned();
    }
    if let Some((name, _)) = r.stops.iter().find(|(_, p)| hit(p, &t)) {
        return Some((*name).to_string());
    }
    let card = card?;
    // devices are matched against the real list, word by word
    if card.starts_with("device.") {
        return None;
    }
    for (thing, p) in &r.things {
        let fits = match *thing {
            "computer" => COMPUTER.contains(&card),
            "phone" => ringing,
            _ => false,
        };
        if !fits && card != "home.list" && hit(p, &t) {
            return Some(format!("other {thing}"));
        }
    }
    (matches!(card, "weather.now" | "time.now" | "date.now") && hit(&r.place, &t))
        .then(|| "other place".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract() {
        let mut wrong = Vec::new();
        for line in include_str!("../assets/rules.tsv").lines() {
            let f: Vec<&str> = line.split('\t').collect();
            let show = |n: Option<i64>| n.map_or("None".into(), |n| n.to_string());
            let got = match f[0] {
                "percent" => show(percent(f[1])),
                "seconds" => show(seconds(f[1])),
                // rooms are not served yet
                "room" => continue,
                k => {
                    let card = k.strip_prefix("stop:").expect("known kind");
                    stop(f[1], Some(card)).unwrap_or("None".into())
                }
            };
            if got != f[2] {
                wrong.push(format!("{line} -> {got}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn huge_numbers_do_not_overflow() {
        assert_eq!(percent("громкость 99999999999999999999999"), None);
        assert_eq!(seconds("9223372036854775807 часов"), None);
    }
}
