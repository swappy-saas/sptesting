//! In-memory mailbox of a test (SMTP).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Email sent by the code under test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mail {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    /// Plain text body.
    pub text: Option<String>,
    /// HTML body.
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
    /// Additional headers (name → value).
    pub headers: BTreeMap<String, String>,
}

impl Mail {
    /// `true` if `address` is one of the recipients (`to`, `cc` or `bcc`).
    pub fn is_addressed_to(&self, address: &str) -> bool {
        self.to
            .iter()
            .chain(&self.cc)
            .chain(&self.bcc)
            .any(|recipient| recipient == address)
    }
}

/// File attached to a [`Mail`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Refusal of an email by the SMTP server: its reply code (`4xx` transient, `5xx` permanent)
/// and message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("SMTP error {code}: {message}")]
pub struct MailFailure {
    pub code: u16,
    pub message: String,
}

impl MailFailure {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Default)]
struct Outbox {
    sent: Vec<Mail>,
    rejected: Vec<(Mail, MailFailure)>,
    failing_recipients: BTreeMap<String, MailFailure>,
    next_failures: VecDeque<MailFailure>,
}

/// In-memory mailbox of a test: records every email the code under test sends, and refuses the
/// ones the test asked to fail.
///
/// Every test gets its own mailbox (`ctx.mail()`). Clones share the same content, so the code
/// under test can hold a clone (behind the application's own mailer trait) while the test
/// asserts on what it sent. No SMTP server is involved.
#[derive(Debug, Clone, Default)]
pub struct Mailbox {
    outbox: Arc<Mutex<Outbox>>,
}

impl Mailbox {
    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `mail`, or returns the failure set by [`Mailbox::fail_next`] or, for the first of
    /// its recipients that has one, by [`Mailbox::fail_recipient`], in that order of
    /// precedence.
    pub fn send(&self, mail: Mail) -> Result<(), MailFailure> {
        let mut outbox = self.outbox();
        let failure = outbox.next_failures.pop_front().or_else(|| {
            mail.to
                .iter()
                .chain(&mail.cc)
                .chain(&mail.bcc)
                .find_map(|recipient| outbox.failing_recipients.get(recipient).cloned())
        });
        match failure {
            Some(failure) => {
                outbox.rejected.push((mail, failure.clone()));
                Err(failure)
            }
            None => {
                outbox.sent.push(mail);
                Ok(())
            }
        }
    }

    /// Every later email with `address` among its recipients fails with `failure` (an unknown
    /// or full mailbox).
    pub fn fail_recipient(&self, address: &str, failure: MailFailure) {
        self.outbox()
            .failing_recipients
            .insert(address.to_owned(), failure);
    }

    /// The next email, whatever its recipients, fails with `failure` (e.g. the server is
    /// unreachable). Successive calls queue failures for the emails that follow.
    pub fn fail_next(&self, failure: MailFailure) {
        self.outbox().next_failures.push_back(failure);
    }

    /// Emails accepted, in the order they were sent.
    pub fn sent(&self) -> Vec<Mail> {
        self.outbox().sent.clone()
    }

    /// Emails accepted with `address` among their recipients (`to`, `cc` or `bcc`), in the order
    /// they were sent.
    pub fn sent_to(&self, address: &str) -> Vec<Mail> {
        self.outbox()
            .sent
            .iter()
            .filter(|mail| mail.is_addressed_to(address))
            .cloned()
            .collect()
    }

    /// Emails refused, with their failure, in the order they were sent.
    pub fn rejected(&self) -> Vec<(Mail, MailFailure)> {
        self.outbox().rejected.clone()
    }

    /// Forgets the emails sent and refused so far (the failures still to come are kept).
    pub fn clear(&self) {
        let mut outbox = self.outbox();
        outbox.sent.clear();
        outbox.rejected.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(to: &str, cc: &[&str], subject: &str) -> Mail {
        Mail {
            from: "library@example.test".to_owned(),
            to: vec![to.to_owned()],
            cc: cc.iter().map(|address| (*address).to_owned()).collect(),
            subject: subject.to_owned(),
            ..Mail::default()
        }
    }

    #[test]
    fn emails_are_recorded_and_failures_simulated() {
        let mailbox = Mailbox::default();
        let shared = mailbox.clone();
        let bounce = MailFailure::new(550, "mailbox unavailable");
        let down = MailFailure::new(421, "service not available");
        assert_eq!(mailbox.send(mail("a@example.test", &[], "1")), Ok(()));
        mailbox.fail_recipient("gone@example.test", bounce.clone());
        mailbox.fail_next(down.clone());
        assert_eq!(
            mailbox.send(mail("a@example.test", &[], "2")),
            Err(down.clone())
        );
        assert_eq!(
            mailbox.send(mail("a@example.test", &["gone@example.test"], "3")),
            Err(bounce.clone())
        );
        assert_eq!(
            mailbox.send(mail("b@example.test", &["a@example.test"], "4")),
            Ok(())
        );
        assert_eq!(
            shared.sent_to("a@example.test"),
            [
                mail("a@example.test", &[], "1"),
                mail("b@example.test", &["a@example.test"], "4"),
            ]
        );
        assert!(shared.sent_to("gone@example.test").is_empty());
        assert_eq!(
            shared.rejected(),
            [
                (mail("a@example.test", &[], "2"), down),
                (mail("a@example.test", &["gone@example.test"], "3"), bounce),
            ]
        );
        assert_eq!(
            MailFailure::new(550, "mailbox unavailable").to_string(),
            "SMTP error 550: mailbox unavailable"
        );
        shared.clear();
        assert!(mailbox.sent().is_empty() && mailbox.rejected().is_empty());
    }
}
