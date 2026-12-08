//! In-memory Slack outbox of a test (`chat.postMessage` and `chat.update`).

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

/// Modification of a published message (`chat.update`), as recorded by the [`SlackOutbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackUpdateRecord {
    pub channel: String,
    /// Timestamp of the message that was modified.
    pub ts: String,
    /// Text of the message before the modification.
    pub previous_text: String,
    /// Text of the message after the modification.
    pub text: String,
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
    updates: Vec<SlackUpdateRecord>,
    rejected: Vec<(SlackMessage, SlackFailure)>,
    failing_channels: BTreeMap<String, SlackFailure>,
    next_failures: VecDeque<SlackFailure>,
}

impl Outbox {
    /// Failure the test asked for the next call on `channel`: the queued one, otherwise the
    /// one of the channel.
    fn simulated_failure(&mut self, channel: &str) -> Option<SlackFailure> {
        self.next_failures
            .pop_front()
            .or_else(|| self.failing_channels.get(channel).cloned())
    }
}

/// In-memory Slack outbox of a test: records every message the code under test posts or
/// modifies, and refuses the ones the test asked to fail.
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
        if let Some(failure) = outbox.simulated_failure(&message.channel) {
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

    /// Modifies the message `ts` of `channel` (`chat.update`): replaces its text and, when
    /// `blocks` is given, its Block Kit blocks (without `blocks`, the message keeps its
    /// current ones, as the Slack API does). The message keeps its timestamp and its thread.
    ///
    /// Fails with the failure set by [`SlackOutbox::fail_next`] or
    /// [`SlackOutbox::fail_channel`], in that order of precedence, then with
    /// `message_not_found` when `channel` holds no message `ts`. A refused modification is
    /// listed by [`SlackOutbox::rejected`] as a [`SlackMessage`] holding the new `text` and
    /// `blocks`, and changes nothing.
    pub fn update(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
        blocks: Option<Value>,
    ) -> Result<(), SlackFailure> {
        let mut outbox = self.outbox();
        let failure = outbox.simulated_failure(channel).or_else(|| {
            let found = outbox
                .posted
                .iter()
                .any(|post| post.ts == ts && post.message.channel == channel);
            (!found).then(|| SlackFailure::new("message_not_found"))
        });
        if let Some(failure) = failure {
            let refused = SlackMessage {
                channel: channel.to_owned(),
                text: text.to_owned(),
                blocks,
                thread_ts: None,
            };
            outbox.rejected.push((refused, failure.clone()));
            return Err(failure);
        }
        let Outbox {
            posted, updates, ..
        } = &mut *outbox;
        if let Some(post) = posted
            .iter_mut()
            .find(|post| post.ts == ts && post.message.channel == channel)
        {
            let previous_text = std::mem::replace(&mut post.message.text, text.to_owned());
            if blocks.is_some() {
                post.message.blocks = blocks;
            }
            updates.push(SlackUpdateRecord {
                channel: channel.to_owned(),
                ts: ts.to_owned(),
                previous_text,
                text: text.to_owned(),
            });
        }
        Ok(())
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

    /// Messages accepted, in the order they were posted, in their current state (the text and
    /// blocks of a message modified by [`SlackOutbox::update`] are the new ones).
    pub fn posted(&self) -> Vec<SlackPost> {
        self.outbox().posted.clone()
    }

    /// Messages accepted in `channel`, in the order they were posted, in their current state.
    pub fn posted_in(&self, channel: &str) -> Vec<SlackPost> {
        self.outbox()
            .posted
            .iter()
            .filter(|post| post.message.channel == channel)
            .cloned()
            .collect()
    }

    /// Modifications accepted by [`SlackOutbox::update`], in the order they were made.
    pub fn updates(&self) -> Vec<SlackUpdateRecord> {
        self.outbox().updates.clone()
    }

    /// Messages and modifications refused, with their failure, in the order they were attempted.
    pub fn rejected(&self) -> Vec<(SlackMessage, SlackFailure)> {
        self.outbox().rejected.clone()
    }

    /// Forgets the messages posted, modified and refused so far (the failures still to come
    /// are kept, and timestamps keep increasing).
    pub fn clear(&self) {
        let mut outbox = self.outbox();
        outbox.posted.clear();
        outbox.updates.clear();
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

    fn record(ts: &str, previous_text: &str, text: &str) -> SlackUpdateRecord {
        SlackUpdateRecord {
            channel: "#loans".to_owned(),
            ts: ts.to_owned(),
            previous_text: previous_text.to_owned(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn an_update_replaces_the_text_and_the_blocks_of_the_message() -> Result<(), SlackFailure> {
        let outbox = SlackOutbox::default();
        let original = SlackMessage {
            blocks: Some(json!([{ "type": "divider" }])),
            thread_ts: Some("1000000000.000001".to_owned()),
            ..message("#loans", "2 loans")
        };
        outbox.post(message("#loans", "root"))?;
        let ts = outbox.post(original)?;
        outbox.post(message("#other", "elsewhere"))?;

        let blocks = json!([{ "type": "section" }]);
        outbox.update("#loans", &ts, "1 loan", Some(blocks.clone()))?;
        let posted = outbox.posted_in("#loans");
        assert_eq!(posted.len(), 2);
        assert_eq!(posted[1].ts, ts);
        assert_eq!(posted[1].message.text, "1 loan");
        assert_eq!(posted[1].message.blocks, Some(blocks));
        assert_eq!(
            posted[1].message.thread_ts.as_deref(),
            Some("1000000000.000001")
        );
        assert_eq!(posted[0].message.text, "root");
        assert_eq!(outbox.posted()[2].message.text, "elsewhere");
        assert_eq!(outbox.updates(), [record(&ts, "2 loans", "1 loan")]);
        assert!(outbox.rejected().is_empty());

        // Without blocks, the message keeps its current ones.
        outbox.update("#loans", &ts, "no loan", None)?;
        assert_eq!(outbox.posted()[1].message.text, "no loan");
        assert!(outbox.posted()[1].message.blocks.is_some());
        Ok(())
    }

    #[test]
    fn two_successive_updates_are_journaled_in_order() -> Result<(), SlackFailure> {
        let outbox = SlackOutbox::default();
        let ts = outbox.post(message("#loans", "v1"))?;
        outbox.update("#loans", &ts, "v2", None)?;
        outbox.update("#loans", &ts, "v3", None)?;
        assert_eq!(
            outbox.updates(),
            [record(&ts, "v1", "v2"), record(&ts, "v2", "v3")]
        );
        assert_eq!(outbox.posted()[0].message.text, "v3");
        outbox.clear();
        assert!(outbox.updates().is_empty());
        Ok(())
    }

    #[test]
    fn updating_an_unknown_message_is_refused() -> Result<(), SlackFailure> {
        let outbox = SlackOutbox::default();
        let ts = outbox.post(message("#loans", "v1"))?;
        let unknown = Err(SlackFailure::new("message_not_found"));
        assert_eq!(outbox.update("#loans", "1.000001", "v2", None), unknown);
        // The timestamp of a message of another channel is not found either.
        assert_eq!(outbox.update("#other", &ts, "v2", None), unknown);
        assert_eq!(outbox.posted()[0].message.text, "v1");
        assert!(outbox.updates().is_empty());
        let rejected = outbox.rejected();
        assert_eq!(rejected.len(), 2);
        assert_eq!(rejected[0].0, message("#loans", "v2"));
        assert_eq!(rejected[0].1, SlackFailure::new("message_not_found"));
        Ok(())
    }

    #[test]
    fn updates_follow_the_simulated_failures() -> Result<(), SlackFailure> {
        let outbox = SlackOutbox::default();
        let ts = outbox.post(message("#loans", "v1"))?;
        outbox.fail_next(SlackFailure::new("ratelimited"));
        assert_eq!(
            outbox.update("#loans", &ts, "v2", None),
            Err(SlackFailure::new("ratelimited"))
        );
        outbox.fail_channel("#loans", SlackFailure::new("is_archived"));
        assert_eq!(
            outbox.update("#loans", &ts, "v3", None),
            Err(SlackFailure::new("is_archived"))
        );
        assert_eq!(outbox.posted()[0].message.text, "v1");
        assert!(outbox.updates().is_empty());
        let failures: Vec<_> = outbox
            .rejected()
            .into_iter()
            .map(|(message, failure)| (message.text, failure.error))
            .collect();
        assert_eq!(
            failures,
            [
                ("v2".to_owned(), "ratelimited".to_owned()),
                ("v3".to_owned(), "is_archived".to_owned()),
            ]
        );
        Ok(())
    }
}
