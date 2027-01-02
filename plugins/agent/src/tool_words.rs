//! Tools for a goal by its words, for computers without an embedding model.
//!
//! Tool descriptions are English and goals are in any language, so words are
//! compared with this table and not with the descriptions. It only has to guess
//! well: what it misses the model opens by name (see [`crate::tool_shelf`]),
//! which costs one more request and not a wrong answer.

use crate::smalltalk::normalize;
use crate::tools::Catalog;

/// Tools every goal gets in full when `AGENT_PLUGIN_CORE_TOOLS` is not set:
/// small, asked for daily, and the same each time, so the provider caches them.
pub const CORE: [&str; 16] = [
    "task_list",
    "task_create",
    "task_done",
    "note_create",
    "note_list",
    "event_upcoming",
    "weather_now",
    "web_search",
    "timer_set",
    "sys_info",
    "sys_battery",
    "sys_volume_step",
    "media_status",
    "media_play_pause",
    "launch_list",
    "launch",
];

/// Most tools the words add.
const MAX: usize = 14;

/// Beginnings of words, and the tools of that subject, the likeliest first. A
/// beginning is matched against each word of the goal; `ё` is written `е`.
const TABLE: &[(&[&str], &[&str])] = &[
    (
        &["задач", "дела", "дело", "туду", "список", "task", "todo"],
        &[
            "task_list",
            "task_create",
            "task_done",
            "task_update",
            "task_delete",
            "task_get",
        ],
    ),
    (
        &["замет", "запиш", "note", "write"],
        &[
            "note_create",
            "note_list",
            "note_get",
            "note_append",
            "note_update",
            "note_delete",
        ],
    ),
    (
        &[
            "сегодня",
            "завтра",
            "послезавтра",
            "недел",
            "встреч",
            "событ",
            "календ",
            "расписан",
            "today",
            "tomorrow",
            "week",
            "meeting",
            "event",
            "calend",
            "agenda",
            "appointment",
        ],
        &[
            "event_list",
            "event_upcoming",
            "event_create",
            "event_update",
            "event_delete",
            "google_event_list",
            "google_event_create",
        ],
    ),
    (
        &["напомн", "напомин", "remind", "кажд", "every", "schedul"],
        &[
            "event_create",
            "schedule_set",
            "schedule_list",
            "schedule_delete",
            "timer_set",
        ],
    ),
    (
        &[
            "таймер",
            "будильн",
            "засек",
            "разбуд",
            "timer",
            "alarm",
            "wake",
        ],
        &[
            "timer_set",
            "alarm_set",
            "timer_list",
            "timer_cancel",
            "timer_stop",
            "timer_snooze",
        ],
    ),
    (
        &[
            "погод",
            "дожд",
            "снег",
            "температур",
            "градус",
            "зонт",
            "ветер",
            "weather",
            "rain",
            "snow",
            "forecast",
            "temperature",
            "umbrella",
        ],
        &["weather_now", "weather_forecast", "weather_hourly"],
    ),
    (
        &[
            "найди",
            "поищ",
            "загугл",
            "интернет",
            "новост",
            "сайт",
            "страниц",
            "ссылк",
            "статья",
            "статью",
            "кто",
            "search",
            "google",
            "find",
            "news",
            "site",
            "page",
            "who",
            "http",
            "https",
            "www",
        ],
        &["web_search", "web_read", "wiki_search", "wiki_read"],
    ),
    (
        &[
            "громк",
            "громч",
            "тише",
            "потише",
            "звук",
            "volume",
            "louder",
            "quieter",
            "mute",
            "sound",
        ],
        &[
            "sys_volume",
            "sys_volume_set",
            "sys_volume_step",
            "sys_volume_mute",
            "media_streams",
            "media_stream_volume",
        ],
    ),
    (
        &[
            "яркост",
            "ярче",
            "поярче",
            "темнее",
            "светлее",
            "bright",
            "dimm",
        ],
        &[
            "sys_brightness",
            "sys_brightness_set",
            "sys_brightness_step",
        ],
    ),
    (
        &["микрофон", "microph", "mic"],
        &["sys_mic", "sys_mic_mute"],
    ),
    (
        &[
            "музык",
            "песн",
            "трек",
            "плеер",
            "пауз",
            "включ",
            "music",
            "song",
            "track",
            "play",
            "pause",
            "player",
            "next",
        ],
        &[
            "media_play",
            "media_pause",
            "media_next",
            "media_prev",
            "media_list_players",
            "youtube_play",
        ],
    ),
    (
        &["ютуб", "видео", "ролик", "youtube", "video"],
        &[
            "youtube_search",
            "youtube_play",
            "youtube_info",
            "youtube_transcript",
        ],
    ),
    (
        &[
            "батаре",
            "заряд",
            "ноутбук",
            "компьютер",
            "процесс",
            "памят",
            "диск",
            "место",
            "нагруз",
            "тормоз",
            "batter",
            "charge",
            "laptop",
            "computer",
            "process",
            "memory",
            "ram",
            "cpu",
            "disk",
            "space",
            "slow",
        ],
        &[
            "sys_battery",
            "sys_info",
            "sys_top",
            "sys_disks",
            "sys_procs",
            "metrics_latest",
        ],
    ),
    (
        &[
            "выключ",
            "перезагр",
            "заблокир",
            "усыпи",
            "сон",
            "shut",
            "reboot",
            "restart",
            "lock",
            "sleep",
            "power",
        ],
        &[
            "sys_power",
            "sys_lock",
            "sys_power_status",
            "sys_power_cancel",
            "sys_power_profile_set",
        ],
    ),
    (
        &[
            "открой",
            "запуст",
            "приложен",
            "программ",
            "браузер",
            "закрой",
            "окно",
            "окна",
            "open",
            "launch",
            "start",
            "app",
            "close",
            "window",
            "browser",
        ],
        &[
            "launch",
            "launch_list",
            "window_list",
            "window_focus",
            "window_close",
            "sys_app_close",
            "browser_open",
            "browser_tabs",
        ],
    ),
    (
        &[
            "вайфай",
            "wifi",
            "wi",
            "сеть",
            "сети",
            "блютус",
            "bluetooth",
            "наушник",
            "headphone",
            "network",
            "подключ",
            "connect",
        ],
        &[
            "wifi_status",
            "wifi_scan",
            "wifi_connect",
            "wifi_radio",
            "bt_devices",
            "bt_connect",
            "bt_disconnect",
            "bt_power",
        ],
    ),
    (
        &["почт", "письм", "имейл", "email", "mail", "inbox", "letter"],
        &[
            "email_list",
            "email_read",
            "email_send",
            "email_reply",
            "email_draft",
        ],
    ),
    (
        &[
            "телег",
            "сообщен",
            "напиши",
            "чат",
            "диалог",
            "непрочит",
            "telegram",
            "message",
            "unread",
            "chat",
            "text",
        ],
        &[
            "tg_list_unread",
            "tg_list_dialogs",
            "tg_get_history",
            "tg_send_message",
            "tg_search",
            "chat_search",
        ],
    ),
    (
        &[
            "контакт",
            "номер",
            "телефон",
            "рожден",
            "contact",
            "phone",
            "number",
            "birthday",
        ],
        &[
            "contact_list",
            "contact_resolve",
            "contact_get",
            "contact_create",
            "contact_birthdays",
        ],
    ),
    (
        &[
            "лампа",
            "лампу",
            "лампы",
            "свет",
            "розетк",
            "датчик",
            "чайник",
            "кондиц",
            "комнат",
            "lamp",
            "light",
            "plug",
            "sensor",
            "heater",
            "room",
        ],
        &[
            "home_devices",
            "home_set",
            "home_state",
            "home_scenes",
            "home_scene_run",
            "mqtt_device_list",
            "mqtt_property_set",
        ],
    ),
    (
        &[
            "файл",
            "папк",
            "документ",
            "загрузк",
            "file",
            "folder",
            "document",
            "download",
        ],
        &[
            "fs_list",
            "fs_search",
            "fs_read",
            "fs_write",
            "fs_move",
            "fs_rename",
        ],
    ),
    (
        &["пдф", "pdf"],
        &[
            "pdf_info",
            "pdf_text",
            "pdf_merge",
            "pdf_split",
            "pdf_compress",
            "document_to_pdf",
        ],
    ),
    (
        &[
            "скриншот",
            "экран",
            "screenshot",
            "screen",
            "снимок",
            "запись",
        ],
        &[
            "capture_screenshot",
            "capture_ocr",
            "capture_record_start",
            "capture_record_stop",
        ],
    ),
    (
        &["буфер", "скопир", "clipboard", "copy"],
        &["clipboard_write", "clipboard_clear"],
    ),
    (
        &[
            "курс",
            "доллар",
            "евро",
            "рубл",
            "сум",
            "валют",
            "перевед",
            "сколько",
            "convert",
            "currency",
            "dollar",
            "euro",
            "exchange",
            "rate",
        ],
        &["currency_convert", "currency_rates", "unit_convert"],
    ),
    (
        &[
            "трат",
            "потрат",
            "расход",
            "бюджет",
            "деньг",
            "денег",
            "купил",
            "spent",
            "spend",
            "expense",
            "budget",
            "money",
            "bought",
        ],
        &[
            "expense_add",
            "expense_list",
            "expense_summary",
            "budget_status",
            "budget_set",
        ],
    ),
    (
        &[
            "доех",
            "доеду",
            "маршрут",
            "дорог",
            "где",
            "рядом",
            "ближайш",
            "адрес",
            "карт",
            "route",
            "way",
            "near",
            "address",
            "map",
            "where",
            "place",
        ],
        &["place_search", "places_nearby", "route_plan", "map_link"],
    ),
    (
        &["виджет", "блок", "блоки", "widget", "block"],
        &[
            "block_list",
            "block_guide",
            "block_get",
            "block_put",
            "block_presets",
            "block_add",
            "block_remove",
            "block_sources",
            "block_update",
            "home_get",
            "home_arrange",
        ],
    ),
    (
        &[
            "тема",
            "тему",
            "цвет",
            "оформлен",
            "внешн",
            "шрифт",
            "theme",
            "color",
            "colour",
            "look",
            "dark",
            "font",
        ],
        &["look_get", "look_change", "look_undo"],
    ),
    (
        &[
            "когда",
            "правил",
            "автоматиз",
            "when",
            "whenever",
            "rule",
            "automat",
        ],
        &[
            "rule_list",
            "rule_set",
            "rule_delete",
            "rule_enable",
            "automation_event_allow",
        ],
    ),
    (
        &["настройк", "настрой", "setting", "configure"],
        &["plugin_settings_get", "plugin_settings_set"],
    ),
    (
        &["докер", "контейнер", "docker", "container"],
        &[
            "docker_status",
            "container_list",
            "container_logs",
            "container_start",
            "container_stop",
            "container_restart",
        ],
    ),
    (
        &[
            "гитхаб",
            "github",
            "пулреквест",
            "issue",
            "pull",
            "репозитор",
            "repo",
        ],
        &[
            "gh_my_work",
            "gh_list_prs",
            "gh_list_issues",
            "gh_notifications",
            "gh_list_runs",
        ],
    ),
    (
        &["уведомл", "notif"],
        &["notify_list", "notify_feed", "notify_send", "notify_dnd"],
    ),
    (
        &["фильм", "сериал", "библиотек", "movie", "series", "library"],
        &["library_search", "library_random", "library_recent"],
    ),
];

/// At most [`MAX`] tools of `catalog` for `goal`. Every subject that is named
/// gives its likeliest tools before any gives its rarer ones.
pub fn pick(catalog: &Catalog, goal: &str) -> Catalog {
    let goal = normalize(goal).replace('ё', "е");
    let words: Vec<&str> = goal.split_whitespace().collect();
    let named = |starts: &[&str]| {
        starts.iter().any(|s| {
            words.iter().any(|w| {
                // three letters are a word of their own, not the start of another
                w.starts_with(s) && (s.chars().count() > 3 || w.chars().count() <= 4)
            })
        })
    };
    let subjects: Vec<&[&str]> = TABLE
        .iter()
        .filter(|(starts, _)| named(starts))
        .map(|(_, tools)| *tools)
        .collect();
    let mut tools: Vec<crate::tools::ToolSpec> = Vec::new();
    let longest = subjects.iter().map(|s| s.len()).max().unwrap_or(0);
    for place in 0..longest {
        for name in subjects.iter().filter_map(|s| s.get(place)) {
            if tools.len() < MAX && !tools.iter().any(|t| t.name == *name) {
                tools.extend(catalog.get(name).cloned());
            }
        }
    }
    Catalog {
        tools,
        allowed_actions: catalog.allowed_actions.clone(),
        tools_file_set: catalog.tools_file_set,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn catalog(specs: &[Value]) -> Catalog {
        Catalog {
            tools: specs
                .iter()
                .filter_map(crate::discovery::spec_from_action_spec)
                .collect(),
            allowed_actions: Vec::new(),
            tools_file_set: false,
        }
    }

    fn everything() -> Catalog {
        let mut names: Vec<&str> = TABLE.iter().flat_map(|(_, t)| t.iter().copied()).collect();
        names.extend(CORE);
        names.sort();
        names.dedup();
        catalog(&names.iter().map(|n| json!({"name": n})).collect::<Vec<_>>())
    }

    #[test]
    fn words_of_both_languages_find_the_tool() {
        let all = everything();
        for (goal, tool) in [
            ("Что у меня сегодня?", "event_list"),
            ("what's on my calendar tomorrow", "event_list"),
            ("какие у меня задачи", "task_list"),
            ("сделай потише", "sys_volume_step"),
            ("turn the wi-fi off", "wifi_radio"),
            ("какая сейчас яркость", "sys_brightness"),
            ("Включи свет на кухне", "home_set"),
            ("сколько будет 100 долларов в сумах", "currency_convert"),
            ("прочитай последнее письмо", "email_read"),
            ("поставь будильник на семь", "alarm_set"),
            ("покажи ещё раз контейнеры", "container_list"),
        ] {
            let got = pick(&all, goal);
            assert!(got.get(tool).is_some(), "{goal}: {:?}", names(&got));
            assert!(got.tools.len() <= MAX);
        }
        assert!(pick(&all, "привет, как ты").tools.is_empty());
        // a short beginning is not the start of a longer word
        assert!(pick(&all, "whole thing").tools.is_empty());
    }

    fn names(c: &Catalog) -> Vec<&str> {
        c.tools.iter().map(|t| t.name.as_str()).collect()
    }

    /// What the switch saves and what it misses, on goals that really were:
    /// `[{"goal", "tools": [called]}]` and the specs of the plugins.
    #[test]
    #[ignore = "needs AGENT_GOALS=<goals.json> AGENT_SPECS=<specs.json>"]
    fn measure() {
        let read = |k: &str| -> Vec<Value> {
            serde_json::from_slice(&std::fs::read(std::env::var(k).unwrap()).unwrap()).unwrap()
        };
        let all = catalog(&read("AGENT_SPECS"));
        let core = CORE.map(String::from);
        let note = crate::tool_shelf::note(&all).chars().count();
        let size = |tools: Vec<Value>| json!(tools).to_string().chars().count();
        let (mut before, mut after, mut old_hit, mut hit, mut calls, mut goals) =
            (0, 0, 0, 0, 0, 0);
        let mut missed = std::collections::BTreeMap::<String, usize>::new();
        for g in read("AGENT_GOALS") {
            let goal = g["goal"].as_str().unwrap();
            let old =
                crate::engine::cap_native_tools(crate::llm::filtered_catalog(&all, goal, ""), goal);
            let (new, _) = crate::tool_shelf::split(pick(&all, goal), &all, &core);
            goals += 1;
            before += size(crate::llm::catalog_tools_param(&old));
            after += note
                + size(crate::tool_shelf::arrange(
                    crate::llm::catalog_tools_param(&new),
                    &core,
                ));
            for t in g["tools"].as_array().unwrap() {
                let t = t.as_str().unwrap();
                if all.get(t).is_none() {
                    continue;
                }
                calls += 1;
                old_hit += usize::from(old.get(t).is_some());
                if new.get(t).is_some() {
                    hit += 1;
                } else {
                    *missed.entry(t.to_string()).or_default() += 1;
                }
            }
        }
        println!(
            "{} tools, {goals} goals: {} -> {} characters a goal (names {note}); \
             declared {old_hit} -> {hit} of {calls} called; to open: {missed:?}",
            all.tools.len(),
            before / goals,
            after / goals
        );
    }
}
