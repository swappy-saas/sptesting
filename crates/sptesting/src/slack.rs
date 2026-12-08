//! In-memory Slack outbox of a test (`chat.postMessage`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;

/// Message posted to Slack by the code under test.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SlackMessage {
    /// Channel id or name.
    pub channel: String,
    pub text: String,
    /// Block Kit blocks, as sent to the API.
    pub blocks: Option<Value>,
    /// Timestamp of the parent message, for a reply in a thread.
    pub thread_ts: Option<String>,
}

/// Message accepted by the [`SlackOutbox`], with the timestamp it was given.
#[derive(Debug, Clone, PartialEq)]
pub struct SlackPost {
    pub ts: String,
    pub message: SlackMessage,
}

/// Refusal of a message by the Slack API: its error code, e.g. `channel_not_found`,
/// `not_in_channel`, `is_archived` or `ratelimited`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Slack API error: {error}")]
pub struct SlackFailure {
    pub error: String,
}

impl SlackFailure {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
        }
    }
}

#[derive(Debug, Default)]
struct Outbox {
    /// Messages accepted so far (cleared ones included), which numbers the timestamps.
    accepted: u64,
    posted: Vec<SlackPost>,
    rejected: Vec<(SlackMessage, SlackFailure)>,
    failing_channels: BTreeMap<String, SlackFailure>,
    next_failures: VecDeque<SlackFailure>,
}

/// In-memory Slack outbox of a test: records every message the code under test posts, and
/// refuses the ones the test asked to fail.
///
/// Every test gets its own outbox (`ctx.slack()`). Clones share the same content, so the code
/// under test can hold a clone (behind the application's own Slack client trait) while the test
/// asserts on what it posted. No server is involved.
#[derive(Debug, Clone, Default)]
pub struct SlackOutbox {
    outbox: Arc<Mutex<Outbox>>,
}

impl SlackOutbox {
    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Posts `message`: returns its timestamp, or the failure set by
    /// [`SlackOutbox::fail_next`] or [`SlackOutbox::fail_channel`], in that order of
    /// precedence.
    ///
    /// Timestamps are deterministic and increase with each accepted message:
    /// `1000000000.000001`, `1000000000.000002`…
    pub fn post(&self, message: SlackMessage) -> Result<String, SlackFailure> {
        let mut outbox = self.outbox();
        let failure = outbox
            .next_failures
            .pop_front()
            .or_else(|| outbox.failing_channels.get(&message.channel).cloned());
        if let Some(failure) = failure {
            outbox.rejected.push((message, failure.clone()));
            return Err(failure);
        }
        outbox.accepted += 1;
        let ts = format!(
            "{}.{:06}",
            1_000_000_000 + outbox.accepted / 1_000_000,
            outbox.accepted % 1_000_000
        );
        outbox.posted.push(SlackPost {
            ts: ts.clone(),
            message,
        });
        Ok(ts)
    }

    /// Every later message to `channel` fails with `failure` (e.g. `channel_not_found`).
    pub fn fail_channel(&self, channel: &str, failure: SlackFailure) {
        self.outbox()
            .failing_channels
            .insert(channel.to_owned(), failure);
    }

    /// The next message, whatever its channel, fails with `failure` (e.g. `ratelimited`).
    /// Successive calls queue failures for the messages that follow.
    pub fn fail_next(&self, failure: SlackFailure) {
        self.outbox().next_failures.push_back(failure);
    }

    /// Messages accepted, in the order they were posted.
    pub fn posted(&self) -> Vec<SlackPost> {
        self.outbox().posted.clone()
    }

    /// Messages accepted in `channel`, in the order they were posted.
    pub fn posted_in(&self, channel: &str) -> Vec<SlackPost> {
        self.outbox()
            .posted
            .iter()
            .filter(|post| post.message.channel == channel)
            .cloned()
            .collect()
    }

    /// Messages refused, with their failure, in the order they were posted.
    pub fn rejected(&self) -> Vec<(SlackMessage, SlackFailure)> {
        self.outbox().rejected.clone()
    }

    /// Forgets the messages posted and refused so far (the failures still to come are kept,
    /// and timestamps keep increasing).
    pub fn clear(&self) {
        let mut outbox = self.outbox();
        outbox.posted.clear();
        outbox.rejected.clear();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn message(channel: &str, text: &str) -> SlackMessage {
        SlackMessage {
            channel: channel.to_owned(),
            text: text.to_owned(),
            ..SlackMessage::default()
        }
    }

    #[test]
    fn messages_are_recorded_with_timestamps_and_failures_simulated() {
        let outbox = SlackOutbox::default();
        let shared = outbox.clone();
        let first = outbox.post(message("#loans", "1"));
        assert_eq!(first, Ok("1000000000.000001".to_owned()));
        outbox.fail_channel("#gone", SlackFailure::new("channel_not_found"));
        outbox.fail_next(SlackFailure::new("ratelimited"));
        assert_eq!(
            outbox.post(message("#loans", "2")),
            Err(SlackFailure::new("ratelimited"))
        );
        assert_eq!(
            outbox.post(message("#gone", "3")),
            Err(SlackFailure::new("channel_not_found"))
        );
        let reply = SlackMessage {
            blocks: Some(json!([{ "type": "divider" }])),
            thread_ts: Some("1000000000.000001".to_owned()),
            ..message("#loans", "4")
        };
        assert_eq!(
            outbox.post(reply.clone()),
            Ok("1000000000.000002".to_owned())
        );
        assert_eq!(
            shared.posted_in("#loans"),
            [
                SlackPost {
                    ts: "1000000000.000001".to_owned(),
                    message: message("#loans", "1"),
                },
                SlackPost {
                    ts: "1000000000.000002".to_owned(),
                    message: reply,
                },
            ]
        );
        assert_eq!(shared.rejected().len(), 2);
        assert_eq!(
            SlackFailure::new("is_archived").to_string(),
            "Slack API error: is_archived"
        );
        shared.clear();
        assert!(outbox.posted().is_empty() && outbox.rejected().is_empty());
        assert_eq!(
            outbox.post(message("#loans", "5")),
            Ok("1000000000.000003".to_owned())
        );
    }
}
