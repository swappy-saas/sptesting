//! In-memory push notification outbox of a test (Firebase Cloud Messaging).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Push notification sent to one device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushMessage {
    /// Registration token of the device.
    pub token: String,
    pub title: Option<String>,
    pub body: Option<String>,
    /// Data payload (FCM data values are strings).
    pub data: BTreeMap<String, String>,
}

/// Refusal of a push notification, named after the error codes of the FCM HTTP v1 API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PushFailure {
    /// `UNREGISTERED`: the token is no longer valid (application uninstalled, token expired).
    #[error("UNREGISTERED: the registration token is no longer valid")]
    Unregistered,
    /// `INVALID_ARGUMENT`: the token (or the message) is malformed.
    #[error("INVALID_ARGUMENT: the registration token or the message is invalid")]
    InvalidArgument,
    /// `SENDER_ID_MISMATCH`: the token belongs to another sender.
    #[error("SENDER_ID_MISMATCH: the registration token belongs to another sender")]
    SenderIdMismatch,
    /// `QUOTA_EXCEEDED`: too many messages, retry later.
    #[error("QUOTA_EXCEEDED: the sending quota is exceeded")]
    QuotaExceeded,
    /// `UNAVAILABLE`: the service is temporarily unavailable, retry later.
    #[error("UNAVAILABLE: the service is temporarily unavailable")]
    Unavailable,
    /// `INTERNAL`: unknown server error, retry later.
    #[error("INTERNAL: internal server error")]
    Internal,
    /// `THIRD_PARTY_AUTH_ERROR`: the APNs or Web Push credentials were refused.
    #[error("THIRD_PARTY_AUTH_ERROR: the APNs or Web Push credentials were refused")]
    ThirdPartyAuthError,
}

#[derive(Debug, Default)]
struct Outbox {
    /// Notifications sent so far, accepted or not (cleared ones included).
    calls: usize,
    sent: Vec<PushMessage>,
    rejected: Vec<(PushMessage, PushFailure)>,
    failing_tokens: BTreeMap<String, PushFailure>,
    next_failures: VecDeque<PushFailure>,
}

/// In-memory push notification outbox of a test: records every notification the code under
/// test sends, and refuses the ones the test asked to fail.
///
/// Every test gets its own outbox (`ctx.push()`). Clones share the same content, so the code
/// under test can hold a clone (behind the application's own push client trait) while the test
/// asserts on what it sent. No server is involved.
#[derive(Debug, Clone, Default)]
pub struct PushOutbox {
    outbox: Arc<Mutex<Outbox>>,
}

impl PushOutbox {
    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `message`: returns its message id (`message-<n>`, numbered from 1 in the order of
    /// the calls), or the failure set by [`PushOutbox::fail_next`] or
    /// [`PushOutbox::fail_token`], in that order of precedence.
    pub fn send(&self, message: PushMessage) -> Result<String, PushFailure> {
        let mut outbox = self.outbox();
        outbox.calls += 1;
        let failure = outbox
            .next_failures
            .pop_front()
            .or_else(|| outbox.failing_tokens.get(&message.token).copied());
        if let Some(failure) = failure {
            outbox.rejected.push((message, failure));
            return Err(failure);
        }
        outbox.sent.push(message);
        Ok(format!("message-{}", outbox.calls))
    }

    /// Every later notification to `token` fails with `failure` (an expired or invalid token).
    pub fn fail_token(&self, token: &str, failure: PushFailure) {
        self.outbox()
            .failing_tokens
            .insert(token.to_owned(), failure);
    }

    /// The next notification, whatever its token, fails with `failure` (a transient error).
    /// Successive calls queue failures for the notifications that follow.
    pub fn fail_next(&self, failure: PushFailure) {
        self.outbox().next_failures.push_back(failure);
    }

    /// Notifications accepted, in the order they were sent.
    pub fn sent(&self) -> Vec<PushMessage> {
        self.outbox().sent.clone()
    }

    /// Notifications accepted for `token`, in the order they were sent.
    pub fn sent_to(&self, token: &str) -> Vec<PushMessage> {
        self.outbox()
            .sent
            .iter()
            .filter(|message| message.token == token)
            .cloned()
            .collect()
    }

    /// Notifications refused, with their failure, in the order they were sent.
    pub fn rejected(&self) -> Vec<(PushMessage, PushFailure)> {
        self.outbox().rejected.clone()
    }

    /// Forgets the notifications sent and refused so far (the failures still to come are kept).
    pub fn clear(&self) {
        let mut outbox = self.outbox();
        outbox.sent.clear();
        outbox.rejected.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(token: &str, title: &str) -> PushMessage {
        PushMessage {
            token: token.to_owned(),
            title: Some(title.to_owned()),
            ..PushMessage::default()
        }
    }

    #[test]
    fn notifications_are_recorded_and_failures_simulated() {
        let outbox = PushOutbox::default();
        let shared = outbox.clone();
        assert_eq!(outbox.send(message("a", "1")), Ok("message-1".to_owned()));
        outbox.fail_token("b", PushFailure::Unregistered);
        outbox.fail_next(PushFailure::Unavailable);
        assert_eq!(
            outbox.send(message("a", "2")),
            Err(PushFailure::Unavailable)
        );
        assert_eq!(
            outbox.send(message("b", "3")),
            Err(PushFailure::Unregistered)
        );
        assert_eq!(outbox.send(message("a", "4")), Ok("message-4".to_owned()));
        assert_eq!(shared.sent(), [message("a", "1"), message("a", "4")]);
        assert!(shared.sent_to("b").is_empty());
        assert_eq!(
            shared.rejected(),
            [
                (message("a", "2"), PushFailure::Unavailable),
                (message("b", "3"), PushFailure::Unregistered),
            ]
        );
        shared.clear();
        assert!(outbox.sent().is_empty() && outbox.rejected().is_empty());
        assert_eq!(
            outbox.send(message("b", "5")),
            Err(PushFailure::Unregistered)
        );
        assert_eq!(outbox.send(message("a", "6")), Ok("message-6".to_owned()));
    }
}
