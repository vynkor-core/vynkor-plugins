//! Pick one window from a list by exact id or fuzzy query.

use crate::model::{Window, WindowError};

/// How the caller named the target window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    Id(String),
    /// Case-insensitive: exact app id first, then substring of app or title.
    Query(String),
    /// The focused window.
    Active,
}

/// Resolve `sel` against `windows`.
///
/// A query that matches several windows is an error unless `pick_recent`
/// is set and every candidate has a focus rank — then the most recently
/// focused wins (the natural reading of "switch to firefox"). Destructive
/// actions pass `pick_recent = false` so they never guess.
pub fn resolve(
    windows: &[Window],
    sel: &Selector,
    pick_recent: bool,
) -> Result<Window, WindowError> {
    match sel {
        Selector::Id(id) => windows
            .iter()
            .find(|w| same_id(&w.id, id))
            .cloned()
            .ok_or_else(|| WindowError::NotFound(format!("no window with id '{id}'"))),
        Selector::Active => windows
            .iter()
            .find(|w| w.focused)
            .cloned()
            .ok_or_else(|| WindowError::NotFound("no focused window".into())),
        Selector::Query(q) => {
            let q = q.trim().to_lowercase();
            if q.is_empty() {
                return Err(WindowError::BadParams("query must not be empty".into()));
            }
            let exact: Vec<&Window> = windows
                .iter()
                .filter(|w| w.app.to_lowercase() == q)
                .collect();
            let candidates = if exact.is_empty() {
                windows
                    .iter()
                    .filter(|w| {
                        w.app.to_lowercase().contains(&q) || w.title.to_lowercase().contains(&q)
                    })
                    .collect()
            } else {
                exact
            };
            match candidates.len() {
                0 => Err(WindowError::NotFound(format!("no window matches '{q}'"))),
                1 => Ok(candidates[0].clone()),
                _ => {
                    if pick_recent && candidates.iter().all(|w| w.focus_rank.is_some()) {
                        let best = candidates
                            .iter()
                            .min_by_key(|w| w.focus_rank)
                            .expect("non-empty");
                        return Ok((*best).clone());
                    }
                    let listed: Vec<String> =
                        candidates.iter().take(10).map(|w| w.brief()).collect();
                    Err(WindowError::Ambiguous(format!(
                        "'{q}' matches {} windows, pass an id: {}",
                        candidates.len(),
                        listed.join("; ")
                    )))
                }
            }
        }
    }
}

/// X11 ids come back as `0x03a00003` from wmctrl but callers may drop the
/// zero padding; compare numerically when both sides parse as hex.
fn same_id(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (parse_hex(a), parse_hex(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

fn parse_hex(s: &str) -> Option<u64> {
    let digits = s
        .trim()
        .strip_prefix("0x")
        .or_else(|| s.trim().strip_prefix("0X"))?;
    u64::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: &str, app: &str, title: &str, rank: Option<u32>, focused: bool) -> Window {
        Window {
            id: id.into(),
            app: app.into(),
            title: title.into(),
            pid: None,
            workspace: None,
            focused,
            floating: false,
            fullscreen: false,
            maximized: false,
            minimized: false,
            focus_rank: rank,
        }
    }

    fn sample() -> Vec<Window> {
        vec![
            win("0x1", "firefox", "Docs — Mozilla Firefox", Some(2), false),
            win("0x2", "firefox", "Mail — Mozilla Firefox", Some(1), false),
            win("0x3", "kitty", "vim notes.md", Some(0), true),
            win("0x4", "org.telegram.desktop", "Telegram", Some(3), false),
        ]
    }

    #[test]
    fn id_and_active_resolve_exactly() {
        let w = sample();
        assert_eq!(
            resolve(&w, &Selector::Id("0x4".into()), false).unwrap().app,
            "org.telegram.desktop"
        );
        assert_eq!(resolve(&w, &Selector::Active, false).unwrap().id, "0x3");
        assert!(matches!(
            resolve(&w, &Selector::Id("0x9".into()), false),
            Err(WindowError::NotFound(_))
        ));
    }

    #[test]
    fn hex_ids_compare_numerically() {
        let w = vec![win("0x03a00003", "xterm", "t", None, false)];
        assert!(resolve(&w, &Selector::Id("0x3a00003".into()), false).is_ok());
    }

    #[test]
    fn exact_app_beats_title_substring() {
        let mut w = sample();
        w.push(win(
            "0x5",
            "kitty-helper",
            "firefox launcher",
            Some(9),
            false,
        ));
        // "kitty" is an exact app match for 0x3 only, despite 0x5 containing it.
        assert_eq!(
            resolve(&w, &Selector::Query("Kitty".into()), false)
                .unwrap()
                .id,
            "0x3"
        );
    }

    #[test]
    fn substring_matches_title() {
        let w = sample();
        assert_eq!(
            resolve(&w, &Selector::Query("telegram".into()), false)
                .unwrap()
                .id,
            "0x4"
        );
        assert_eq!(
            resolve(&w, &Selector::Query("notes.md".into()), false)
                .unwrap()
                .id,
            "0x3"
        );
    }

    #[test]
    fn ambiguous_query_picks_most_recent_only_when_allowed() {
        let w = sample();
        assert_eq!(
            resolve(&w, &Selector::Query("firefox".into()), true)
                .unwrap()
                .id,
            "0x2"
        );
        let err = resolve(&w, &Selector::Query("firefox".into()), false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.starts_with("ERR_WINDOW_AMBIGUOUS"), "{msg}");
        assert!(msg.contains("0x1") && msg.contains("0x2"), "{msg}");
    }

    #[test]
    fn ambiguous_without_ranks_is_an_error_even_when_picking() {
        let w = vec![
            win("a", "x", "1", None, false),
            win("b", "x", "2", None, false),
        ];
        assert!(matches!(
            resolve(&w, &Selector::Query("x".into()), true),
            Err(WindowError::Ambiguous(_))
        ));
    }

    #[test]
    fn empty_query_is_bad_params() {
        assert!(matches!(
            resolve(&sample(), &Selector::Query("  ".into()), true),
            Err(WindowError::BadParams(_))
        ));
    }
}
