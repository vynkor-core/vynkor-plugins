//! Action dispatch over a [`Backend`]. Mutations re-read the window list
//! afterwards and return the window as the compositor now reports it, so a
//! caller sees the real outcome instead of an echo of its request.

use std::time::Duration;

use serde_json::{json, Value};

use crate::backend::Backend;
use crate::model::{Window, WindowError};
use crate::request::WindowRequest;
use crate::resolve::{resolve, Selector};

/// How many times to re-read state after a maximize/fullscreen change
/// before declaring that the compositor ignored it.
const VERIFY_ATTEMPTS: u32 = 5;
const VERIFY_DELAY: Duration = Duration::from_millis(60);

/// The backend, or why there is none (reported by every action).
pub type BackendSlot<'a> = Result<&'a dyn Backend, &'a WindowError>;

pub async fn handle(slot: BackendSlot<'_>, req: WindowRequest) -> Result<Value, WindowError> {
    if let WindowRequest::Status = req {
        return Ok(match slot {
            Ok(b) => {
                let mut v = json!({ "available": true, "backend": b.name() });
                if let (Some(obj), Value::Object(extra)) = (v.as_object_mut(), b.details().await) {
                    obj.extend(extra);
                }
                v
            }
            Err(e) => json!({ "available": false, "backend": null, "reason": e.to_string() }),
        });
    }
    let backend = slot.map_err(Clone::clone)?;

    match req {
        WindowRequest::List {
            query,
            include_minimized,
        } => {
            let q = query.map(|q| q.to_lowercase());
            let windows: Vec<Window> = backend
                .list()
                .await?
                .into_iter()
                .filter(|w| include_minimized || !w.minimized)
                .filter(|w| {
                    q.as_ref().is_none_or(|q| {
                        w.app.to_lowercase().contains(q) || w.title.to_lowercase().contains(q)
                    })
                })
                .collect();
            Ok(json!({ "backend": backend.name(), "count": windows.len(), "windows": windows }))
        }
        WindowRequest::Active => {
            let active = backend.list().await?.into_iter().find(|w| w.focused);
            Ok(json!({ "window": active }))
        }
        WindowRequest::Focus(sel) => {
            let w = target(backend, &sel, true).await?;
            backend.focus(&w).await?;
            refreshed(backend, &w).await
        }
        WindowRequest::Close(sel) => {
            let w = target(backend, &sel, false).await?;
            backend.close(&w).await?;
            // Closing is a request to the app (it may ask to save first),
            // so report what was asked, not a final state.
            Ok(json!({ "requested": true, "window": w }))
        }
        WindowRequest::Minimize(sel) => {
            let w = target(backend, &sel, true).await?;
            if !w.minimized {
                backend.minimize(&w).await?;
            }
            refreshed(backend, &w).await
        }
        WindowRequest::Restore(sel) => {
            let w = target(backend, &sel, true).await?;
            backend.restore(&w).await?;
            refreshed(backend, &w).await
        }
        WindowRequest::Maximize(sel, toggle) => {
            let w = target(backend, &sel, true).await?;
            let want = toggle.target(w.maximized);
            backend.set_maximized(&w, want).await?;
            verified(backend, &w, |w| w.maximized == want, "maximize").await
        }
        WindowRequest::Fullscreen(sel, toggle) => {
            let w = target(backend, &sel, true).await?;
            let want = toggle.target(w.fullscreen);
            backend.set_fullscreen(&w, want).await?;
            verified(backend, &w, |w| w.fullscreen == want, "fullscreen").await
        }
        WindowRequest::MoveWorkspace(sel, ws) => {
            let w = target(backend, &sel, false).await?;
            backend.move_to_workspace(&w, &ws).await?;
            refreshed(backend, &w).await
        }
        WindowRequest::Status => unreachable!("handled above"),
    }
}

async fn target(
    backend: &dyn Backend,
    sel: &Selector,
    pick_recent: bool,
) -> Result<Window, WindowError> {
    let windows = backend.list().await?;
    resolve(&windows, sel, pick_recent)
}

async fn refreshed(backend: &dyn Backend, w: &Window) -> Result<Value, WindowError> {
    let now = backend.list().await?.into_iter().find(|x| x.id == w.id);
    Ok(json!({ "ok": true, "window": now }))
}

async fn verified(
    backend: &dyn Backend,
    w: &Window,
    done: impl Fn(&Window) -> bool,
    what: &str,
) -> Result<Value, WindowError> {
    for attempt in 0..VERIFY_ATTEMPTS {
        let now = backend.list().await?.into_iter().find(|x| x.id == w.id);
        match now {
            Some(now) if done(&now) => return Ok(json!({ "ok": true, "window": now })),
            None => {
                return Err(WindowError::NotFound(format!(
                    "window {} disappeared",
                    w.id
                )))
            }
            Some(_) if attempt + 1 < VERIFY_ATTEMPTS => tokio::time::sleep(VERIFY_DELAY).await,
            Some(_) => {}
        }
    }
    Err(WindowError::Backend(format!(
        "{what} was sent but the compositor still reports the old state for {}",
        w.id
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypr::{fake::FakeHypr, Hyprland};
    use crate::model::Toggle;
    use std::sync::Arc;

    const CLIENTS: &str = r#"[
      {"address": "0xa1", "workspace": {"name": "1"}, "class": "firefox", "title": "Docs",
       "pid": 10, "fullscreen": 0, "focusHistoryID": 1},
      {"address": "0xa2", "workspace": {"name": "1"}, "class": "firefox", "title": "Mail",
       "pid": 11, "fullscreen": 0, "focusHistoryID": 0},
      {"address": "0xa3", "workspace": {"name": "special:minimized"}, "class": "kitty",
       "title": "shell", "pid": 12, "fullscreen": 0, "focusHistoryID": 2}
    ]"#;

    fn hypr(lua: bool) -> (Arc<FakeHypr>, Hyprland) {
        let fake = Arc::new(FakeHypr::new(lua, CLIENTS, r#"{"address": "0xa2"}"#));
        (fake.clone(), Hyprland::new(fake))
    }

    #[tokio::test]
    async fn list_filters_by_query_and_minimized() {
        let (_, h) = hypr(true);
        let all = handle(
            Ok(&h),
            WindowRequest::List {
                query: None,
                include_minimized: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(all["count"], 3);
        let ff = handle(
            Ok(&h),
            WindowRequest::List {
                query: Some("FIRE".into()),
                include_minimized: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(ff["count"], 2);
        let visible = handle(
            Ok(&h),
            WindowRequest::List {
                query: None,
                include_minimized: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(visible["count"], 2);
        assert!(
            visible["windows"][0].get("focus_rank").is_none(),
            "internal field stays off the wire"
        );
    }

    #[tokio::test]
    async fn focus_by_query_picks_most_recent_but_close_refuses_to_guess() {
        let (fake, h) = hypr(true);
        let out = handle(
            Ok(&h),
            WindowRequest::Focus(Selector::Query("firefox".into())),
        )
        .await
        .unwrap();
        assert_eq!(out["window"]["id"], "0xa2");
        assert!(fake.dispatches()[0].contains("0xa2"));
        let err = handle(
            Ok(&h),
            WindowRequest::Close(Selector::Query("firefox".into())),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, WindowError::Ambiguous(_)));
        assert_eq!(fake.dispatches().len(), 1, "nothing closed");
    }

    #[tokio::test]
    async fn maximize_reports_when_the_compositor_ignores_it() {
        let (_, h) = hypr(true);
        // The fake never changes its client list, so the state never flips.
        let err = handle(
            Ok(&h),
            WindowRequest::Maximize(Selector::Active, Toggle::On),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("old state"), "{err}");
        // Already in the wanted state: no dispatch, immediate success.
        let ok = handle(
            Ok(&h),
            WindowRequest::Maximize(Selector::Active, Toggle::Off),
        )
        .await
        .unwrap();
        assert_eq!(ok["window"]["maximized"], false);
    }

    #[tokio::test]
    async fn minimize_is_idempotent() {
        let (fake, h) = hypr(true);
        handle(Ok(&h), WindowRequest::Minimize(Selector::Id("0xa3".into())))
            .await
            .unwrap();
        assert!(fake.dispatches().is_empty());
    }

    #[tokio::test]
    async fn missing_backend_reports_on_every_action_but_status_answers() {
        let why = WindowError::NoBackend("no session".into());
        let err = handle(Err(&why), WindowRequest::Active).await.unwrap_err();
        assert_eq!(err, why);
        let status = handle(Err(&why), WindowRequest::Status).await.unwrap();
        assert_eq!(status["available"], false);
        assert!(status["reason"]
            .as_str()
            .unwrap()
            .contains("ERR_WINDOW_NO_BACKEND"));
    }

    #[tokio::test]
    async fn status_merges_backend_details() {
        let (_, h) = hypr(true);
        let s = handle(Ok(&h), WindowRequest::Status).await.unwrap();
        assert_eq!(s["backend"], "hyprland");
        assert_eq!(s["compositor_version"], "0.57.2");
        assert_eq!(s["lua_dispatch"], true);
    }
}
