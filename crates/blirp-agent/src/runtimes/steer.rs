//! Shared async steering queue for delivering mid-turn user prompts to
//! running headless runtime adapters.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SteerKind {
    #[default]
    User,
    SystemNotice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSteerMessage {
    pub text: String,
    pub attachments: Vec<String>,
    pub kind: SteerKind,
    pub already_emitted: bool,
    pub already_persisted: bool,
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

    pub fn try_pop_matching(&self, allow_system_notice: bool) -> Option<RuntimeSteerMessage> {
        let mut q = self
            .inner
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let idx = q
            .iter()
            .position(|msg| allow_system_notice || msg.kind == SteerKind::User)?;
        q.remove(idx)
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

    pub async fn recv_matching(&self, allow_system_notice: bool) -> RuntimeSteerMessage {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(msg) = self.try_pop_matching(allow_system_notice) {
                return msg;
            }
            notified.await;
        }
    }

    pub fn drain_system_notices(&self) -> Vec<RuntimeSteerMessage> {
        let mut q = self
            .inner
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut notices = Vec::new();
        let mut remaining = VecDeque::with_capacity(q.len());
        while let Some(msg) = q.pop_front() {
            if msg.kind == SteerKind::SystemNotice {
                notices.push(msg);
            } else {
                remaining.push_back(msg);
            }
        }
        *q = remaining;
        notices
    }

    pub fn has_pending_system_notice(&self) -> bool {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|msg| msg.kind == SteerKind::SystemNotice)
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
            kind: SteerKind::User,
            already_emitted: false,
            already_persisted: false,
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
            kind: SteerKind::User,
            already_emitted: false,
            already_persisted: false,
        };
        producer.push(msg.clone());

        let received = waiter.await.expect("waiter task should succeed");
        assert_eq!(received, msg);
    }

    #[tokio::test]
    async fn recv_matching_defers_system_notice_but_delivers_user_steer() {
        let queue = RuntimeSteerQueue::new();
        let notice = RuntimeSteerMessage {
            text: "background subagent done".into(),
            attachments: Vec::new(),
            kind: SteerKind::SystemNotice,
            already_emitted: true,
            already_persisted: true,
        };
        let user = RuntimeSteerMessage {
            text: "please check auth".into(),
            attachments: Vec::new(),
            kind: SteerKind::User,
            already_emitted: false,
            already_persisted: false,
        };
        queue.push(notice.clone());
        queue.push(user.clone());
        assert!(queue.has_pending_system_notice());

        let received_user =
            tokio::time::timeout(Duration::from_secs(1), queue.recv_matching(false))
                .await
                .expect("recv_matching(false) should deliver user steer");
        assert_eq!(received_user, user);
        assert!(queue.has_pending_system_notice());

        let received_notice =
            tokio::time::timeout(Duration::from_secs(1), queue.recv_matching(true))
                .await
                .expect("recv_matching(true) should deliver deferred system notice");
        assert_eq!(received_notice, notice);
        assert!(!queue.has_pending_system_notice());
        assert!(queue.is_empty());
    }

    #[test]
    fn drain_system_notices_preserves_user_order() {
        let queue = RuntimeSteerQueue::new();
        let make = |text: &str, kind: SteerKind| RuntimeSteerMessage {
            text: text.into(),
            attachments: Vec::new(),
            kind,
            already_emitted: false,
            already_persisted: false,
        };

        queue.push(make("u1", SteerKind::User));
        queue.push(make("s1", SteerKind::SystemNotice));
        queue.push(make("u2", SteerKind::User));
        queue.push(make("s2", SteerKind::SystemNotice));

        assert!(queue.has_pending_system_notice());
        let drained: Vec<String> = queue
            .drain_system_notices()
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(drained, vec!["s1".to_string(), "s2".to_string()]);
        assert!(!queue.has_pending_system_notice());

        let mut remaining = Vec::new();
        while let Some(msg) = queue.try_pop() {
            assert_eq!(msg.kind, SteerKind::User);
            remaining.push(msg.text);
        }
        assert_eq!(remaining, vec!["u1".to_string(), "u2".to_string()]);
    }
}
