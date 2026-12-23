//! The [`Bus`] of macOS: `AXUIElement` instead of AT-SPI.
//!
//! macOS elements have no names of their own, so each one handed to a caller
//! gets an id `mac.<pid>/<number>` that stays valid while the element exists
//! and is remembered here. Roles keep their macOS names in lower case
//! (`button`, `text field`), actions lose the `AX` prefix (`press`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vynkor_mac_native::ax::{AxError, Element};
use vynkor_mac_native::{permission, windows};

use crate::bus::{Bus, REGISTRY};
use crate::model::{A11yError, NodeInfo, NodeRef, States};

/// Elements remembered at once; the oldest ids are dropped first.
const MAX_NODES: usize = 20_000;

const ACTIVE: u32 = 1;
const CHECKED: u32 = 4;
const EDITABLE: u32 = 7;
const ENABLED: u32 = 8;
const EXPANDED: u32 = 10;
const FOCUSABLE: u32 = 11;
const FOCUSED: u32 = 12;
const MULTI_LINE: u32 = 17;
const SELECTED: u32 = 23;
const SENSITIVE: u32 = 24;
const SHOWING: u32 = 25;
const VISIBLE: u32 = 30;
const MANAGES_DESCENDANTS: u32 = 31;

#[derive(Default)]
struct Nodes {
    next: u64,
    by_id: HashMap<String, Element>,
    ids: HashMap<Element, String>,
    order: VecDeque<String>,
}

impl Nodes {
    fn id(&mut self, pid: i32, e: &Element) -> NodeRef {
        if let Some(id) = self.ids.get(e) {
            return NodeRef::parse(id).expect("own ids parse");
        }
        if self.order.len() >= MAX_NODES {
            if let Some(old) = self.order.pop_front() {
                if let Some(e) = self.by_id.remove(&old) {
                    self.ids.remove(&e);
                }
            }
        }
        self.next += 1;
        let node = NodeRef::new(format!("mac.{pid}"), format!("/{}", self.next));
        self.by_id.insert(node.id(), e.clone());
        self.ids.insert(e.clone(), node.id());
        self.order.push_back(node.id());
        node
    }
}

#[derive(Default)]
pub struct MacBus {
    nodes: Arc<Mutex<Nodes>>,
}

fn map_err(n: &NodeRef, e: AxError) -> A11yError {
    match e {
        AxError::NotAllowed => A11yError::Unavailable(permission::ACCESSIBILITY_HELP.into()),
        AxError::Gone => A11yError::Gone(n.id()),
        AxError::Unsupported => {
            A11yError::Unsupported(format!("{}: the application doesn't support this", n.id()))
        }
        AxError::Timeout => A11yError::Timeout(n.id()),
        AxError::Other(_) => A11yError::Failed(format!("{}: {e}", n.id())),
    }
}

/// `AXTextField` -> `text field`.
pub fn role_name(ax: &str) -> String {
    let mut out = String::new();
    for c in ax.strip_prefix("AX").unwrap_or(ax).chars() {
        if c.is_ascii_uppercase() && out.chars().last().is_some_and(|p| p.is_ascii_lowercase()) {
            out.push(' ');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// `AXPress` -> `press`; actions an application names itself arrive as
/// `Name:Archive\nTarget:...`, of which the name is what a person sees.
pub fn action_name(ax: &str) -> String {
    match ax.strip_prefix("Name:") {
        Some(rest) => rest.lines().next().unwrap_or(rest).trim().to_string(),
        None => role_name(ax),
    }
}

fn is_text(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
}

/// Whatever the application offers as a label, best first.
fn label(e: &Element) -> String {
    ["AXTitle", "AXDescription", "AXPlaceholderValue"]
        .iter()
        .filter_map(|a| e.string(a))
        .find(|s| !s.trim().is_empty())
        .or_else(|| e.element("AXTitleUIElement")?.string("AXValue"))
        // a label's own text is its value
        .or_else(|| {
            (e.string("AXRole").as_deref() == Some("AXStaticText"))
                .then(|| e.string("AXValue"))
                .flatten()
        })
        .unwrap_or_default()
}

fn describe(e: &Element) -> Result<NodeInfo, AxError> {
    let role = match e.attr("AXRole") {
        Ok(_) => e.string("AXRole").unwrap_or_default(),
        Err(AxError::Unsupported) => String::new(),
        Err(err) => return Err(err),
    };
    let secret = e.string("AXSubrole").as_deref() == Some("AXSecureTextField");
    let mut bits = 0u64;
    let mut on = |bit: u32, yes: bool| {
        if yes {
            bits |= 1 << bit;
        }
    };
    let enabled = e.boolean("AXEnabled").unwrap_or(true);
    on(ENABLED, enabled);
    on(SENSITIVE, enabled);
    let hidden = e.boolean("AXHidden").unwrap_or(false) || e.boolean("AXMinimized") == Some(true);
    on(SHOWING, !hidden);
    on(VISIBLE, !hidden);
    on(FOCUSED, e.boolean("AXFocused").unwrap_or(false));
    let focusable = e.settable("AXFocused");
    on(FOCUSABLE, focusable);
    on(SELECTED, e.boolean("AXSelected").unwrap_or(false));
    on(EXPANDED, e.boolean("AXExpanded").unwrap_or(false));
    on(
        ACTIVE,
        e.boolean("AXMain").unwrap_or(false) || e.boolean("AXFrontmost").unwrap_or(false),
    );
    let number = e.number("AXValue");
    on(
        CHECKED,
        matches!(role.as_str(), "AXCheckBox" | "AXRadioButton") && number == Some(1.0),
    );
    let text = is_text(&role);
    let editable = text && e.settable("AXValue");
    on(EDITABLE, editable);
    on(MULTI_LINE, role == "AXTextArea");
    on(
        MANAGES_DESCENDANTS,
        matches!(role.as_str(), "AXTable" | "AXOutline"),
    );

    let mut interfaces = vec!["Accessible"];
    if !e.actions().is_empty() {
        interfaces.push("Action");
    }
    if focusable {
        interfaces.push("Component");
    }
    // a password field answers with dots; its text is nobody's business
    if !secret && (text || role == "AXStaticText") {
        interfaces.push("Text");
    }
    if editable {
        interfaces.push("EditableText");
    }
    if number.is_some() {
        interfaces.push("Value");
    }
    Ok(NodeInfo {
        name: label(e),
        description: e.string("AXHelp").unwrap_or_default(),
        role: if secret {
            "password text".into()
        } else {
            role_name(&role)
        },
        states: States(bits),
        interfaces: interfaces
            .into_iter()
            .map(|i| format!("org.a11y.atspi.{i}"))
            .collect(),
        child_count: e
            .elements("AXChildren")
            .map(|c| c.len() as i32)
            .unwrap_or(0),
    })
}

impl MacBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `f` on the element behind `n`, off the async threads.
    async fn with<T: Send + 'static>(
        &self,
        n: &NodeRef,
        f: impl FnOnce(Element) -> Result<T, AxError> + Send + 'static,
    ) -> Result<T, A11yError> {
        let element = self
            .nodes
            .lock()
            .expect("node store poisoned")
            .by_id
            .get(&n.id())
            .cloned()
            .ok_or_else(|| A11yError::Gone(n.id()))?;
        tokio::task::spawn_blocking(move || f(element))
            .await
            .map_err(|e| A11yError::Failed(e.to_string()))?
            .map_err(|e| map_err(n, e))
    }

    fn name_all(&self, pid: impl Fn(&Element) -> i32, list: Vec<Element>) -> Vec<NodeRef> {
        let mut nodes = self.nodes.lock().expect("node store poisoned");
        list.iter().map(|e| nodes.id(pid(e), e)).collect()
    }
}

#[async_trait]
impl Bus for MacBus {
    /// There is no switch in the applications; what can be off is the
    /// permission.
    async fn enabled(&self) -> Result<bool, A11yError> {
        Ok(permission::accessibility(false))
    }

    async fn set_enabled(&self, on: bool) -> Result<(), A11yError> {
        if on && permission::accessibility(true) {
            return Ok(());
        }
        Err(A11yError::Unavailable(if on {
            permission::ACCESSIBILITY_HELP.into()
        } else {
            "only the user can take the permission back: System Settings > Privacy & Security > \
             Accessibility"
                .into()
        }))
    }

    async fn children(&self, n: &NodeRef) -> Result<Vec<NodeRef>, A11yError> {
        if n.bus == REGISTRY {
            if !permission::accessibility(false) {
                return Err(A11yError::Unavailable(
                    permission::ACCESSIBILITY_HELP.into(),
                ));
            }
            let mut pids: Vec<i32> = Vec::new();
            for w in windows::list(false) {
                if !pids.contains(&w.pid) {
                    pids.push(w.pid);
                }
            }
            let apps = pids.iter().map(|p| Element::application(*p)).collect();
            return Ok(self.name_all(|e| e.pid().unwrap_or(0), apps));
        }
        let app = n.path == "/" || self.is_app(n);
        let kids = self
            .with(n, move |e| {
                if !app {
                    return e.elements("AXChildren");
                }
                // an application's windows first; its menu bar comes last
                let mut kids = e.elements("AXWindows")?;
                kids.extend(e.element("AXMenuBar"));
                Ok(kids)
            })
            .await?;
        let pid = n
            .bus
            .rsplit('.')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        Ok(self.name_all(|_| pid, kids))
    }

    async fn info(&self, n: &NodeRef) -> Result<NodeInfo, A11yError> {
        if n.bus == REGISTRY {
            return Ok(NodeInfo {
                name: "desktop".into(),
                role: "desktop frame".into(),
                ..Default::default()
            });
        }
        self.with(n, |e| describe(&e)).await
    }

    async fn actions(&self, n: &NodeRef) -> Result<Vec<String>, A11yError> {
        self.with(n, |e| {
            Ok(e.actions().iter().map(|a| action_name(a)).collect())
        })
        .await
    }

    async fn do_action(&self, n: &NodeRef, index: i32) -> Result<bool, A11yError> {
        self.with(n, move |e| {
            let name = usize::try_from(index)
                .ok()
                .and_then(|i| e.actions().get(i).cloned())
                .ok_or(AxError::Unsupported)?;
            match e.perform(&name) {
                // a button that opens a modal dialog answers only after the
                // dialog closes: the press itself did happen
                Err(AxError::Timeout) => Ok(true),
                r => r.map(|_| true),
            }
        })
        .await
    }

    async fn text(&self, n: &NodeRef, max_chars: i32) -> Result<(String, i32), A11yError> {
        self.with(n, move |e| {
            let all = e.string("AXValue").ok_or(AxError::Unsupported)?;
            let total = all.chars().count();
            let take = usize::try_from(max_chars).unwrap_or(total);
            Ok((
                all.chars().take(take).collect(),
                i32::try_from(total).unwrap_or(i32::MAX),
            ))
        })
        .await
    }

    async fn value(&self, n: &NodeRef) -> Result<f64, A11yError> {
        self.with(n, |e| e.number("AXValue").ok_or(AxError::Unsupported))
            .await
    }

    async fn set_text(&self, n: &NodeRef, text: &str) -> Result<bool, A11yError> {
        let text = text.to_string();
        self.with(n, move |e| e.set_string("AXValue", &text).map(|_| true))
            .await
    }

    async fn grab_focus(&self, n: &NodeRef) -> Result<bool, A11yError> {
        self.with(n, |e| {
            e.set_bool("AXFocused", true)?;
            Ok(e.boolean("AXFocused").unwrap_or(true))
        })
        .await
    }
}

impl MacBus {
    fn is_app(&self, n: &NodeRef) -> bool {
        self.nodes
            .lock()
            .expect("node store poisoned")
            .by_id
            .get(&n.id())
            .is_some_and(|e| e.pid().is_some_and(|p| *e == Element::application(p)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_read_like_words() {
        assert_eq!(role_name("AXTextField"), "text field");
        assert_eq!(role_name("AXButton"), "button");
        assert_eq!(action_name("AXPress"), "press");
        assert_eq!(action_name("AXShowMenu"), "show menu");
        assert_eq!(action_name("Name:Archive\nTarget:0x0"), "Archive");
    }

    #[test]
    fn one_element_keeps_one_id() {
        let me = std::process::id() as i32;
        let mut nodes = Nodes::default();
        let a = nodes.id(me, &Element::application(me));
        let b = nodes.id(me, &Element::application(me));
        assert_eq!(a, b);
        assert_eq!(NodeRef::parse(&a.id()).unwrap(), a);
        assert_ne!(nodes.id(1, &Element::application(1)), a);
    }

    #[tokio::test]
    async fn an_unknown_id_is_gone() {
        let bus = MacBus::new();
        let n = NodeRef::parse("mac.1/99").unwrap();
        assert!(matches!(bus.info(&n).await, Err(A11yError::Gone(_))));
    }

    /// Writes into a real TextEdit document; needs the permission.
    #[tokio::test]
    #[ignore = "opens an application"]
    async fn live_text_edit() {
        use crate::handler::{handle, WALK_DEADLINE};
        use serde_json::json;
        let file = std::env::temp_dir().join("vynkor-a11y-live.txt");
        std::fs::write(&file, "before").unwrap();
        std::process::Command::new("open")
            .args(["-a", "TextEdit"])
            .arg(&file)
            .status()
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        let bus = MacBus::new();
        let call = |action: &'static str, p: serde_json::Value| {
            let bus = &bus;
            async move { handle(bus, action, p.to_string().as_bytes(), WALK_DEADLINE).await }
        };
        let apps = call("a11y_apps", json!({})).await.unwrap();
        println!("{apps:#}");
        let found = call("a11y_find", json!({"app": "TextEdit", "role": "text area"}))
            .await
            .unwrap();
        let id = found["matches"][0]["id"]
            .as_str()
            .expect("text area")
            .to_string();
        let read = call("a11y_read", json!({ "node": id })).await.unwrap();
        assert_eq!(read["text"], "before", "{read:#}");
        call("a11y_set_text", json!({ "node": id, "text": "после" }))
            .await
            .unwrap();
        let read = call("a11y_read", json!({ "node": id })).await.unwrap();
        assert_eq!(read["text"], "после");
    }
}
