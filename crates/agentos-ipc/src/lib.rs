//! Async IPC & Message Bus supporting point-to-point agent mailboxes and topic pub/sub.

use agentos_core::{AgentId, IpcMessage, KernelError, Result};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast, mpsc};
use tracing::debug;

const DEFAULT_PUBSUB_CAPACITY: usize = 128;

/// Shared, thread-safe IPC bus for AgentOS.
#[derive(Clone, Default)]
pub struct IpcBus {
    mailboxes: Arc<RwLock<HashMap<AgentId, mpsc::Sender<IpcMessage>>>>,
    topics: Arc<RwLock<HashMap<String, broadcast::Sender<IpcMessage>>>>,
}

impl IpcBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a mailbox for `agent_id` and return its receiving end.
    pub async fn register_agent(
        &self,
        agent_id: AgentId,
        buffer: usize,
    ) -> mpsc::Receiver<IpcMessage> {
        let (tx, rx) = mpsc::channel(buffer.max(1));
        self.mailboxes.write().await.insert(agent_id, tx);
        debug!(%agent_id, "registered IPC mailbox");
        rx
    }

    /// Remove an agent's mailbox when it terminates.
    pub async fn unregister_agent(&self, agent_id: AgentId) {
        self.mailboxes.write().await.remove(&agent_id);
        debug!(%agent_id, "unregistered IPC mailbox");
    }

    /// Send a point-to-point message to `msg.to`.
    pub async fn send(&self, msg: IpcMessage) -> Result<()> {
        let target = msg
            .to
            .ok_or_else(|| KernelError::IpcError("direct IPC message missing `to`".into()))?;
        let tx = {
            let guard = self.mailboxes.read().await;
            guard.get(&target).cloned()
        }
        .ok_or(KernelError::AgentNotFound(target))?;

        tx.send(msg)
            .await
            .map_err(|_| KernelError::IpcError(format!("mailbox closed for agent {target}")))?;
        Ok(())
    }

    /// Publish a message to all subscribers of `topic`. Returns the number of active receivers.
    pub async fn publish(&self, topic: impl Into<String>, mut msg: IpcMessage) -> Result<usize> {
        let topic = topic.into();
        msg.topic = Some(topic.clone());

        let tx = {
            let guard = self.topics.read().await;
            guard.get(&topic).cloned()
        };

        let Some(tx) = tx else {
            return Ok(0);
        };

        // `send` returns Err only when there are 0 active receivers.
        match tx.send(msg) {
            Ok(count) => Ok(count),
            Err(_) => Ok(0),
        }
    }

    /// Subscribe to a pub/sub topic, creating the topic channel if needed.
    pub async fn subscribe(&self, topic: impl Into<String>) -> broadcast::Receiver<IpcMessage> {
        let topic = topic.into();
        let mut guard = self.topics.write().await;
        let tx = guard
            .entry(topic)
            .or_insert_with(|| broadcast::channel(DEFAULT_PUBSUB_CAPACITY).0);
        tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn direct_and_pubsub_messaging() {
        let bus = IpcBus::new();
        let a = AgentId::new();
        let b = AgentId::new();

        let mut rx_a = bus.register_agent(a, 16).await;
        let mut rx_b = bus.register_agent(b, 16).await;

        bus.send(IpcMessage::direct(a, b, json!({"hello": "world"})))
            .await
            .unwrap();
        let received = rx_b.recv().await.unwrap();
        assert_eq!(received.from, a);
        assert_eq!(received.payload["hello"], "world");

        let mut sub_a = bus.subscribe("events").await;
        let count = bus
            .publish("events", IpcMessage::broadcast(b, "events", json!({"tick": 1})))
            .await
            .unwrap();
        assert_eq!(count, 1);
        let ev = sub_a.recv().await.unwrap();
        assert_eq!(ev.payload["tick"], 1);

        // Ensure rx_a didn't receive b's direct message.
        assert!(rx_a.try_recv().is_err());

        bus.unregister_agent(b).await;
        let err = bus
            .send(IpcMessage::direct(a, b, json!({})))
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::AgentNotFound(_)));
    }
}
