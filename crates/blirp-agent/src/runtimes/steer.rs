//! Shared async steering queue for delivering mid-turn user prompts to
//! running headless runtime adapters.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSteerMessage {
    pub text: String,
    pub attachments: Vec<String>,
}

#[derive(Debug, Default)]
struct Inner {
    queue: Mutex<VecDeque<RuntimeSteerMessage>>,
    notify: Notify,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeSteerQueue {
    inner: Arc<Inner>,
}

impl RuntimeSteerQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, msg: RuntimeSteerMessage) {
        {
            let mut q = self
                .inner
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            q.push_back(msg);
        }
        self.inner.notify.notify_one();
    }

    pub fn push_front(&self, msg: RuntimeSteerMessage) {
        {
            let mut q = self
                .inner
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            q.push_front(msg);
        }
        self.inner.notify.notify_one();
    }

    pub fn try_pop(&self) -> Option<RuntimeSteerMessage> {
        let mut q = self
            .inner
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        q.pop_front()
    }

    pub async fn recv(&self) -> RuntimeSteerMessage {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(msg) = self.try_pop() {
                return msg;
            }
            notified.await;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn push_before_recv_resolves_immediately() {
        let queue = RuntimeSteerQueue::new();
        assert!(queue.is_empty());

        let msg = RuntimeSteerMessage {
            text: "pivot to tests".into(),
            attachments: vec!["/tmp/a.txt".into()],
        };
        queue.push(msg.clone());
        assert!(!queue.is_empty());

        let received = tokio::time::timeout(Duration::from_secs(1), queue.recv())
            .await
            .expect("recv should resolve immediately");
        assert_eq!(received, msg);
        assert!(queue.is_empty());
        assert_eq!(queue.try_pop(), None);
    }

    #[tokio::test]
    async fn push_while_awaiting_recv_wakes_waiter() {
        let queue = RuntimeSteerQueue::new();
        let producer = queue.clone();

        let waiter = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(2), queue.recv())
                .await
                .expect("waiter should wake up")
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let msg = RuntimeSteerMessage {
            text: "stop and summarize".into(),
            attachments: Vec::new(),
        };
        producer.push(msg.clone());

        let received = waiter.await.expect("waiter task should succeed");
        assert_eq!(received, msg);
    }
}
