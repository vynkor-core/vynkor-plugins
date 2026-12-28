use crate::error::SystemError;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Suspend,
    Hibernate,
    Reboot,
    Shutdown,
}

#[async_trait::async_trait]
pub trait Backend: Send + Sync {
    async fn can(&self, action: Action) -> Result<String, SystemError>;
    async fn execute(&self, action: Action) -> Result<(), SystemError>;
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    impl Action {
        fn method(self) -> &'static str {
            match self {
                Self::Suspend => "Suspend",
                Self::Hibernate => "Hibernate",
                Self::Reboot => "Reboot",
                Self::Shutdown => "PowerOff",
            }
        }
    }
    async fn manager(bus: &zbus::Connection) -> zbus::Result<zbus::Proxy<'_>> {
        zbus::Proxy::new(
            bus,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await
    }
    fn failed(_: zbus::Error) -> SystemError {
        SystemError::Backend("check systemd-logind and session permissions".into())
    }
    #[async_trait::async_trait]
    impl Backend for zbus::Connection {
        async fn can(&self, a: Action) -> Result<String, SystemError> {
            manager(self)
                .await
                .map_err(failed)?
                .call(format!("Can{}", a.method()).as_str(), &())
                .await
                .map_err(failed)
        }
        async fn execute(&self, a: Action) -> Result<(), SystemError> {
            manager(self)
                .await
                .map_err(failed)?
                .call(a.method(), &(false,))
                .await
                .map_err(failed)
        }
    }
}

struct Pending {
    action: Action,
    due: Instant,
    task: tokio::task::AbortHandle,
}
pub struct Power {
    backend: Arc<dyn Backend>,
    pending: Mutex<Option<Pending>>,
}
impl Power {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self {
            backend,
            pending: Mutex::new(None),
        }
    }

    async fn request(&self, a: Action, execute: bool) -> Result<(), SystemError> {
        tokio::time::timeout(Duration::from_secs(5), async {
            if self.backend.can(a).await? != "yes" {
                return Err(SystemError::Backend(
                    "logind requires authorization or lacks support; check session policy".into(),
                ));
            }
            if execute {
                self.backend.execute(a).await?;
            }
            Ok(())
        })
        .await
        .map_err(|_| {
            SystemError::Backend("logind timed out; check system state before retrying".into())
        })?
    }
    pub(crate) async fn schedule(
        self: &Arc<Self>,
        action: Action,
        minutes: u64,
    ) -> Result<Value, SystemError> {
        let mut slot = self.pending.lock().await;
        if slot.is_some() {
            return Err(SystemError::Backend(
                "pending power action; use sys_power_cancel first".into(),
            ));
        }
        self.request(action, minutes == 0).await?;
        if minutes > 0 {
            let due = Instant::now() + Duration::from_secs(minutes * 60);
            let weak = Arc::downgrade(self);
            let task = tokio::spawn(async move {
                tokio::time::sleep_until(due).await;
                let Some(power) = weak.upgrade() else { return };
                let mut slot = power.pending.lock().await;
                // Cancellation aborts the sleeper while holding this same lock.
                if slot
                    .as_ref()
                    .is_some_and(|p| p.task.id() == tokio::task::id())
                {
                    slot.take();
                    if let Err(e) = power.request(action, true).await {
                        eprintln!("{e}")
                    }
                }
            });
            *slot = Some(Pending {
                action,
                due,
                task: task.abort_handle(),
            });
        }
        Ok(json!({"action":action,"delay_minutes":minutes,"scheduled":minutes>0}))
    }
    pub async fn cancel(&self) -> Value {
        let pending = self.pending.lock().await.take();
        if let Some(p) = &pending {
            p.task.abort()
        }
        json!({"cancelled":pending.is_some()})
    }
    pub async fn status(&self) -> Value {
        let pending = self.pending.lock().await;
        let details = pending.as_ref().map(|p| {
            let left = p.due.saturating_duration_since(Instant::now());
            json!({"action":p.action,"remaining_seconds":left.as_secs_f64().ceil() as u64})
        });
        json!({"pending":details})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    #[derive(Default)]
    struct Fake {
        allowed: AtomicBool,
        calls: Mutex<Vec<Action>>,
    }
    #[async_trait::async_trait]
    impl Backend for Fake {
        async fn can(&self, _: Action) -> Result<String, SystemError> {
            Ok(if self.allowed.load(SeqCst) {
                "yes"
            } else {
                "challenge"
            }
            .into())
        }
        async fn execute(&self, a: Action) -> Result<(), SystemError> {
            self.calls.lock().await.push(a);
            Ok(())
        }
    }
    #[tokio::test(start_paused = true)]
    async fn checked_now_and_again_at_deadline() {
        use Action::*;
        let fake = Arc::new(Fake::default());
        let p = Arc::new(Power::new(fake.clone()));
        assert!(p.schedule(Reboot, 0).await.is_err());
        fake.allowed.store(true, SeqCst);
        p.schedule(Suspend, 0).await.unwrap();
        p.schedule(Shutdown, 1440).await.unwrap();
        assert_eq!(p.status().await["pending"]["remaining_seconds"], 86400);
        assert!(p.schedule(Reboot, 1).await.is_err());
        assert_eq!(p.cancel().await["cancelled"], true);
        assert_eq!(p.cancel().await["cancelled"], false);
        for allowed in [false, true] {
            p.schedule(Hibernate, 1).await.unwrap();
            tokio::task::yield_now().await;
            fake.allowed.store(allowed, SeqCst);
            tokio::time::advance(Duration::from_secs(61)).await;
            tokio::task::yield_now().await;
            assert!(p.status().await["pending"].is_null());
            fake.allowed.store(true, SeqCst);
        }
        tokio::time::advance(Duration::from_secs(86401)).await;
        tokio::task::yield_now().await;
        assert_eq!(*fake.calls.lock().await, [Suspend, Hibernate]);
    }
}
