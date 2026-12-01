//! Calls to other plugins. The binary implements [`Kernel`] over its serve
//! loop; tests script [`fake::FakeKernel`].

use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait Kernel: Send + Sync {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String>;
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Records every call and answers from `replies` (action → value).
    #[derive(Default)]
    pub struct FakeKernel {
        pub calls: Mutex<Vec<(String, Value)>>,
        pub replies: Mutex<HashMap<String, Result<Value, String>>>,
    }

    impl FakeKernel {
        pub fn reply(&self, action: &str, r: Result<Value, String>) {
            self.replies.lock().unwrap().insert(action.into(), r);
        }
    }

    #[async_trait]
    impl Kernel for FakeKernel {
        async fn call(&self, action: &str, p: Value, _t: u32) -> Result<Value, String> {
            self.calls.lock().unwrap().push((action.into(), p));
            self.replies
                .lock()
                .unwrap()
                .get(action)
                .cloned()
                .unwrap_or_else(|| Err(format!("fake: no {action}")))
        }
    }
}
