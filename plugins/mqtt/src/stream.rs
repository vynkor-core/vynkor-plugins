//! Stream manager for MQTT subscriptions (R6 streaming)

use crate::client::MqttMessage;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};

/// Stream subscription
#[derive(Debug)]
pub struct Subscription {
    pub topic: String,
    pub qos: rumqttc::QoS,
    pub stream: bool,
    pub sender: mpsc::Sender<MqttMessage>,
}

/// Stream manager for subscriptions
#[derive(Clone)]
pub struct StreamManager {
    /// Active subscriptions: topic -> subscription
    subscriptions: Arc<RwLock<HashMap<String, Subscription>>>,
}

/// MQTT topic filter matching (`+` = one level, `#` = rest).
fn topic_matches(pattern: &str, topic: &str) -> bool {
    let pattern_parts: Vec<&str> = pattern.split('/').collect();
    let topic_parts: Vec<&str> = topic.split('/').collect();

    for (i, part) in pattern_parts.iter().enumerate() {
        match *part {
            "#" => return true,
            "+" => {
                if i >= topic_parts.len() {
                    return false;
                }
            }
            literal => {
                if topic_parts.get(i) != Some(&literal) {
                    return false;
                }
            }
        }
    }

    pattern_parts.len() == topic_parts.len()
}

impl StreamManager {
    /// Create a new stream manager
    pub fn new() -> Self {
        Self {
            subscriptions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Add a subscription
    pub async fn add_subscription(
        &self,
        topic: &str,
        qos: rumqttc::QoS,
        stream: bool,
    ) -> mpsc::Receiver<MqttMessage> {
        let (tx, rx) = mpsc::channel(1000);

        let sub = Subscription {
            topic: topic.to_string(),
            qos,
            stream,
            sender: tx,
        };

        self.subscriptions
            .write()
            .await
            .insert(topic.to_string(), sub);

        rx
    }

    /// Remove a subscription
    pub async fn remove_subscription(&self, topic: &str) -> bool {
        self.subscriptions.write().await.remove(topic).is_some()
    }

    /// Dispatch incoming message to matching subscription
    pub async fn dispatch(&self, msg: &MqttMessage) {
        let subs = self.subscriptions.read().await;
        for sub in subs
            .values()
            .filter(|s| s.stream && topic_matches(&s.topic, &msg.topic))
        {
            let _ = sub.sender.send(msg.clone()).await;
        }
    }

    /// Non-blocking dispatch, callable from synchronous plugin hooks.
    ///
    /// Skips delivery (and logs) instead of awaiting when a subscriber is
    /// full; a slow stream consumer must not stall the device command path.
    pub fn dispatch_sync(&self, msg: &MqttMessage) {
        let Ok(subs) = self.subscriptions.try_read() else {
            tracing::debug!(topic = %msg.topic, "stream table busy, dropping dispatch");
            return;
        };
        for sub in subs
            .values()
            .filter(|s| s.stream && topic_matches(&s.topic, &msg.topic))
        {
            if let Err(e) = sub.sender.try_send(msg.clone()) {
                tracing::warn!(topic = %msg.topic, "stream subscriber unavailable: {e}");
            }
        }
    }

    /// Get active subscription count
    pub async fn subscription_count(&self) -> usize {
        self.subscriptions.read().await.len()
    }

    /// Get all subscribed topics
    pub async fn subscribed_topics(&self) -> Vec<String> {
        self.subscriptions.read().await.keys().cloned().collect()
    }

    pub async fn subscriptions(&self) -> Vec<(String, rumqttc::QoS, bool)> {
        self.subscriptions
            .read()
            .await
            .values()
            .map(|s| (s.topic.clone(), s.qos, s.stream))
            .collect()
    }
}

impl Default for StreamManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn test_add_subscription() {
        let manager = StreamManager::new();
        let mut rx = manager
            .add_subscription("test/topic", rumqttc::QoS::AtMostOnce, true)
            .await;

        assert_eq!(manager.subscription_count().await, 1);
        assert!(manager
            .subscribed_topics()
            .await
            .contains(&"test/topic".to_string()));

        let msg = MqttMessage {
            topic: "test/topic".to_string(),
            payload: b"hello".to_vec(),
            qos: rumqttc::QoS::AtMostOnce,
            retained: false,
            received_at_ms: crate::unix_millis(),
        };

        manager.dispatch(&msg).await;

        let received = rx.recv().await.unwrap();
        assert_eq!(received.topic, "test/topic");
        assert_eq!(received.payload, b"hello");
    }

    #[tokio::test]
    async fn test_remove_subscription() {
        let manager = StreamManager::new();
        let _rx = manager
            .add_subscription("test/topic", rumqttc::QoS::AtMostOnce, true)
            .await;

        assert_eq!(manager.subscription_count().await, 1);

        let removed = manager.remove_subscription("test/topic").await;
        assert!(removed);
        assert_eq!(manager.subscription_count().await, 0);
    }

    #[tokio::test]
    async fn test_remove_nonexistent_subscription() {
        let manager = StreamManager::new();
        let removed = manager.remove_subscription("nonexistent").await;
        assert!(!removed);
    }

    #[tokio::test]
    async fn test_dispatch_wildcard_hash() {
        let manager = StreamManager::new();
        let mut rx = manager
            .add_subscription("vynkor/+/telemetry", rumqttc::QoS::AtMostOnce, true)
            .await;

        let msg = MqttMessage {
            topic: "vynkor/esp-kitchen/telemetry".to_string(),
            payload: b"temp=23.5".to_vec(),
            qos: rumqttc::QoS::AtMostOnce,
            retained: false,
            received_at_ms: crate::unix_millis(),
        };

        manager.dispatch(&msg).await;

        let received = rx.recv().await.unwrap();
        assert_eq!(received.topic, "vynkor/esp-kitchen/telemetry");
    }

    #[tokio::test]
    async fn test_dispatch_no_match() {
        let manager = StreamManager::new();
        let mut rx = manager
            .add_subscription("test/topic", rumqttc::QoS::AtMostOnce, true)
            .await;

        let msg = MqttMessage {
            topic: "other/topic".to_string(),
            payload: b"hello".to_vec(),
            qos: rumqttc::QoS::AtMostOnce,
            retained: false,
            received_at_ms: crate::unix_millis(),
        };

        manager.dispatch(&msg).await;

        let result = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_multiple_subscriptions() {
        let manager = StreamManager::new();
        let mut rx1 = manager
            .add_subscription("topic1", rumqttc::QoS::AtMostOnce, true)
            .await;
        let mut rx2 = manager
            .add_subscription("topic2", rumqttc::QoS::AtMostOnce, true)
            .await;

        assert_eq!(manager.subscription_count().await, 2);

        let msg1 = MqttMessage {
            topic: "topic1".to_string(),
            payload: b"msg1".to_vec(),
            qos: rumqttc::QoS::AtMostOnce,
            retained: false,
            received_at_ms: crate::unix_millis(),
        };

        let msg2 = MqttMessage {
            topic: "topic2".to_string(),
            payload: b"msg2".to_vec(),
            qos: rumqttc::QoS::AtMostOnce,
            retained: false,
            received_at_ms: crate::unix_millis(),
        };

        manager.dispatch(&msg1).await;
        manager.dispatch(&msg2).await;

        let received1 = rx1.recv().await.unwrap();
        let received2 = rx2.recv().await.unwrap();

        assert_eq!(received1.topic, "topic1");
        assert_eq!(received2.topic, "topic2");
    }
}
