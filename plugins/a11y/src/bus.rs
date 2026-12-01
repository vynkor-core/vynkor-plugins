//! The AT-SPI calls the handler needs, behind a trait so tests can run
//! against an in-memory tree.
//!
//! [`DbusBus`] asks the session bus for the accessibility bus address
//! (`org.a11y.Bus.GetAddress`) and talks to applications there. Proxies are
//! built without property caching: a cached proxy would `GetAll` and add a
//! match rule per node, which a tree walk of hundreds of nodes can't afford.
//! Every call has its own timeout, so one hung application can't stall a
//! walk.

use std::time::Duration;

use async_trait::async_trait;
use zbus::proxy::CacheProperties;
use zbus::Connection;
use zvariant::OwnedObjectPath;

use crate::model::{A11yError, NodeInfo, NodeRef, States};

pub const REGISTRY: &str = "org.a11y.atspi.Registry";
pub const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

#[async_trait]
pub trait Bus: Send + Sync {
    /// The desktop root; its children are the applications.
    fn root(&self) -> NodeRef {
        NodeRef::new(REGISTRY, ROOT_PATH)
    }
    /// `org.a11y.Status.IsEnabled` — whether toolkits are asked to expose
    /// their UI (GTK 3 and Qt only do when it is true; GTK 4, Chromium and
    /// Firefox register regardless).
    async fn enabled(&self) -> Result<bool, A11yError>;
    async fn set_enabled(&self, on: bool) -> Result<(), A11yError>;
    async fn children(&self, n: &NodeRef) -> Result<Vec<NodeRef>, A11yError>;
    async fn info(&self, n: &NodeRef) -> Result<NodeInfo, A11yError>;
    async fn actions(&self, n: &NodeRef) -> Result<Vec<String>, A11yError>;
    async fn do_action(&self, n: &NodeRef, index: i32) -> Result<bool, A11yError>;
    /// Up to `max_chars` of the node's text (Text interface).
    async fn text(&self, n: &NodeRef, max_chars: i32) -> Result<(String, i32), A11yError>;
    async fn value(&self, n: &NodeRef) -> Result<f64, A11yError>;
    async fn set_text(&self, n: &NodeRef, text: &str) -> Result<bool, A11yError>;
    async fn grab_focus(&self, n: &NodeRef) -> Result<bool, A11yError>;
}

pub struct DbusBus {
    session: Connection,
    a11y: Connection,
}

fn map_err(n: &NodeRef, e: zbus::Error) -> A11yError {
    let s = e.to_string();
    if s.contains("UnknownObject")
        || s.contains("UnknownMethod")
        || s.contains("ServiceUnknown")
        || s.contains("NameHasNoOwner")
        || s.contains("UnknownInterface")
    {
        A11yError::Gone(format!("{}: {s}", n.id()))
    } else if s.contains("NotSupported") {
        A11yError::Unsupported(format!("{}: the application doesn't support this", n.id()))
    } else {
        A11yError::Failed(format!("{}: {s}", n.id()))
    }
}

impl DbusBus {
    pub async fn connect() -> Result<Self, A11yError> {
        let session = vynkor_dbus_connect::session()
            .await
            .map_err(|e| A11yError::Unavailable(format!("session bus: {e}")))?;
        let addr: String =
            zbus::Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
                .await
                .map_err(|e| A11yError::Unavailable(format!("org.a11y.Bus: {e}")))?
                .call("GetAddress", &())
                .await
                .map_err(|e| {
                    A11yError::Unavailable(format!(
                        "org.a11y.Bus.GetAddress: {e} (is at-spi2-core installed?)"
                    ))
                })?;
        let a11y = vynkor_dbus_connect::address(&addr)
            .await
            .map_err(|e| A11yError::Unavailable(format!("accessibility bus {addr}: {e}")))?;
        Ok(Self { session, a11y })
    }

    async fn proxy(&self, n: &NodeRef, iface: &str) -> Result<zbus::Proxy<'static>, A11yError> {
        zbus::proxy::Builder::<zbus::Proxy<'static>>::new(&self.a11y)
            .destination(n.bus.clone())
            .and_then(|b| b.path(n.path.clone()))
            .and_then(|b| b.interface(format!("org.a11y.atspi.{iface}")))
            .map_err(|e| A11yError::BadParams(e.to_string()))?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(|e| map_err(n, e))
    }

    async fn call<B, R>(
        &self,
        n: &NodeRef,
        iface: &str,
        method: &str,
        body: &B,
    ) -> Result<R, A11yError>
    where
        B: serde::ser::Serialize + zvariant::DynamicType + Sync,
        R: for<'d> zvariant::DynamicDeserialize<'d>,
    {
        let p = self.proxy(n, iface).await?;
        match tokio::time::timeout(CALL_TIMEOUT, p.call(method, body)).await {
            Ok(r) => r.map_err(|e| map_err(n, e)),
            Err(_) => Err(A11yError::Timeout(format!("{} {iface}.{method}", n.id()))),
        }
    }

    async fn prop<T>(&self, n: &NodeRef, iface: &str, name: &str) -> Result<T, A11yError>
    where
        T: TryFrom<zvariant::OwnedValue>,
        <T as TryFrom<zvariant::OwnedValue>>::Error: Into<zbus::Error>,
    {
        let p = self.proxy(n, iface).await?;
        match tokio::time::timeout(CALL_TIMEOUT, p.get_property::<T>(name)).await {
            Ok(r) => r.map_err(|e| map_err(n, e)),
            Err(_) => Err(A11yError::Timeout(format!("{} {iface}.{name}", n.id()))),
        }
    }

    async fn status(&self) -> Result<zbus::Proxy<'static>, A11yError> {
        zbus::proxy::Builder::<zbus::Proxy<'static>>::new(&self.session)
            .destination("org.a11y.Bus")
            .and_then(|b| b.path("/org/a11y/bus"))
            .and_then(|b| b.interface("org.a11y.Status"))
            .map_err(|e| A11yError::Failed(e.to_string()))?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(|e| A11yError::Unavailable(e.to_string()))
    }
}

#[async_trait]
impl Bus for DbusBus {
    async fn enabled(&self) -> Result<bool, A11yError> {
        self.status()
            .await?
            .get_property::<bool>("IsEnabled")
            .await
            .map_err(|e| A11yError::Unavailable(e.to_string()))
    }

    async fn set_enabled(&self, on: bool) -> Result<(), A11yError> {
        self.status()
            .await?
            .set_property("IsEnabled", on)
            .await
            .map_err(|e| A11yError::Failed(e.to_string()))
    }

    async fn children(&self, n: &NodeRef) -> Result<Vec<NodeRef>, A11yError> {
        let kids: Vec<(String, OwnedObjectPath)> =
            self.call(n, "Accessible", "GetChildren", &()).await?;
        Ok(kids
            .into_iter()
            .filter(|(bus, path)| !bus.is_empty() && path.as_str() != "/org/a11y/atspi/null")
            .map(|(bus, path)| NodeRef::new(bus, path.as_str()))
            .collect())
    }

    async fn info(&self, n: &NodeRef) -> Result<NodeInfo, A11yError> {
        let name: String = self.prop(n, "Accessible", "Name").await?;
        let description: String = self
            .prop(n, "Accessible", "Description")
            .await
            .unwrap_or_default();
        let child_count: i32 = self.prop(n, "Accessible", "ChildCount").await.unwrap_or(0);
        let role: String = self.call(n, "Accessible", "GetRoleName", &()).await?;
        let words: Vec<u32> = self.call(n, "Accessible", "GetState", &()).await?;
        let interfaces: Vec<String> = self
            .call(n, "Accessible", "GetInterfaces", &())
            .await
            .unwrap_or_default();
        Ok(NodeInfo {
            name,
            description,
            role,
            states: States::from_words(&words),
            interfaces,
            child_count,
        })
    }

    async fn actions(&self, n: &NodeRef) -> Result<Vec<String>, A11yError> {
        let list: Vec<(String, String, String)> = self.call(n, "Action", "GetActions", &()).await?;
        Ok(list.into_iter().map(|(name, _, _)| name).collect())
    }

    async fn do_action(&self, n: &NodeRef, index: i32) -> Result<bool, A11yError> {
        self.call(n, "Action", "DoAction", &(index,)).await
    }

    async fn text(&self, n: &NodeRef, max_chars: i32) -> Result<(String, i32), A11yError> {
        let total: i32 = self.prop(n, "Text", "CharacterCount").await?;
        let end = if max_chars < 0 {
            total
        } else {
            total.min(max_chars)
        };
        let s: String = self.call(n, "Text", "GetText", &(0i32, end)).await?;
        Ok((s, total))
    }

    async fn value(&self, n: &NodeRef) -> Result<f64, A11yError> {
        self.prop(n, "Value", "CurrentValue").await
    }

    async fn set_text(&self, n: &NodeRef, text: &str) -> Result<bool, A11yError> {
        self.call(n, "EditableText", "SetTextContents", &(text,))
            .await
    }

    async fn grab_focus(&self, n: &NodeRef) -> Result<bool, A11yError> {
        self.call(n, "Component", "GrabFocus", &()).await
    }
}

#[cfg(test)]
pub mod fake {
    //! An in-memory accessibility tree.
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Debug, Clone, Default)]
    pub struct FakeNode {
        pub info: NodeInfo,
        pub children: Vec<NodeRef>,
        pub actions: Vec<String>,
        pub text: Option<String>,
        pub value: Option<f64>,
    }

    #[derive(Default)]
    pub struct FakeBus {
        pub nodes: Mutex<HashMap<NodeRef, FakeNode>>,
        pub enabled: Mutex<bool>,
        pub done: Mutex<Vec<(String, String)>>,
        /// Nodes whose calls hang (to test the walk deadline).
        pub slow: Mutex<Vec<NodeRef>>,
    }

    impl FakeBus {
        pub fn add(&self, n: &NodeRef, node: FakeNode) {
            self.nodes.lock().unwrap().insert(n.clone(), node);
        }

        fn get(&self, n: &NodeRef) -> Result<FakeNode, A11yError> {
            self.nodes
                .lock()
                .unwrap()
                .get(n)
                .cloned()
                .ok_or_else(|| A11yError::Gone(n.id()))
        }

        async fn maybe_hang(&self, n: &NodeRef) {
            if self.slow.lock().unwrap().contains(n) {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
    }

    #[async_trait]
    impl Bus for FakeBus {
        async fn enabled(&self) -> Result<bool, A11yError> {
            Ok(*self.enabled.lock().unwrap())
        }
        async fn set_enabled(&self, on: bool) -> Result<(), A11yError> {
            *self.enabled.lock().unwrap() = on;
            Ok(())
        }
        async fn children(&self, n: &NodeRef) -> Result<Vec<NodeRef>, A11yError> {
            self.maybe_hang(n).await;
            Ok(self.get(n)?.children)
        }
        async fn info(&self, n: &NodeRef) -> Result<NodeInfo, A11yError> {
            self.maybe_hang(n).await;
            Ok(self.get(n)?.info)
        }
        async fn actions(&self, n: &NodeRef) -> Result<Vec<String>, A11yError> {
            Ok(self.get(n)?.actions)
        }
        async fn do_action(&self, n: &NodeRef, index: i32) -> Result<bool, A11yError> {
            let a = self.get(n)?.actions;
            let name = a
                .get(index as usize)
                .cloned()
                .ok_or_else(|| A11yError::BadParams("index".into()))?;
            self.done.lock().unwrap().push((n.id(), name));
            Ok(true)
        }
        async fn text(&self, n: &NodeRef, max: i32) -> Result<(String, i32), A11yError> {
            let t = self
                .get(n)?
                .text
                .ok_or_else(|| A11yError::Unsupported("text".into()))?;
            let total = t.chars().count() as i32;
            let take = if max < 0 { total } else { total.min(max) };
            Ok((t.chars().take(take as usize).collect(), total))
        }
        async fn value(&self, n: &NodeRef) -> Result<f64, A11yError> {
            self.get(n)?
                .value
                .ok_or_else(|| A11yError::Unsupported("value".into()))
        }
        async fn set_text(&self, n: &NodeRef, text: &str) -> Result<bool, A11yError> {
            let mut nodes = self.nodes.lock().unwrap();
            let node = nodes.get_mut(n).ok_or_else(|| A11yError::Gone(n.id()))?;
            node.text = Some(text.to_string());
            self.done
                .lock()
                .unwrap()
                .push((n.id(), format!("set_text:{text}")));
            Ok(true)
        }
        async fn grab_focus(&self, n: &NodeRef) -> Result<bool, A11yError> {
            self.get(n)?;
            self.done.lock().unwrap().push((n.id(), "focus".into()));
            Ok(true)
        }
    }
}
