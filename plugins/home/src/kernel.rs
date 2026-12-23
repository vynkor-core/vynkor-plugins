//! Calls to other plugins. The binary implements [`Kernel`] over its serve
//! loop; tests script [`fake::FakeKernel`].

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::broadcast;
pub use vynkor_plugin_runtime::Event;

#[async_trait]
pub trait Kernel: Send + Sync {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String>;

    fn publish(&self, _kind: &str, _payload: &Value) {}

    /// Events delivered to the plugin from now on (`plugin.mqtt.message`
    /// among them), or `None` when this kernel delivers none.
    fn events(&self) -> Option<broadcast::Receiver<Arc<Event>>> {
        None
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Records every call and answers from `replies` (action → value).
    /// With `bus` set it also delivers events (see [`FakeKernel::on_call`]).
    #[derive(Default)]
    pub struct FakeKernel {
        pub calls: Mutex<Vec<(String, Value)>>,
        pub replies: Mutex<HashMap<String, Result<Value, String>>>,
        pub bus: Option<broadcast::Sender<Arc<Event>>>,
        /// Event sent on the bus right after a call to this action.
        pub on_call: Mutex<HashMap<String, Event>>,
        pub published: Mutex<Vec<(String, Value)>>,
    }

    impl FakeKernel {
        pub fn with_bus() -> Self {
            Self {
                bus: Some(broadcast::channel(16).0),
                ..Self::default()
            }
        }

        pub fn emit_after(&self, action: &str, e: Event) {
            self.on_call.lock().unwrap().insert(action.into(), e);
        }

        pub fn reply(&self, action: &str, r: Result<Value, String>) {
            self.replies.lock().unwrap().insert(action.into(), r);
        }
    }

    #[async_trait]
    impl Kernel for FakeKernel {
        async fn call(&self, action: &str, p: Value, _t: u32) -> Result<Value, String> {
            self.calls.lock().unwrap().push((action.into(), p));
            let r = self
                .replies
                .lock()
                .unwrap()
                .get(action)
                .cloned()
                .unwrap_or_else(|| Err(format!("fake: no {action}")));
            if let (Some(bus), Some(e)) = (&self.bus, self.on_call.lock().unwrap().get(action)) {
                let _ = bus.send(Arc::new(e.clone()));
            }
            r
        }

        fn events(&self) -> Option<broadcast::Receiver<Arc<Event>>> {
            self.bus.as_ref().map(|b| b.subscribe())
        }

        fn publish(&self, kind: &str, payload: &Value) {
            self.published
                .lock()
                .unwrap()
                .push((kind.to_owned(), payload.clone()));
        }
    }
}
