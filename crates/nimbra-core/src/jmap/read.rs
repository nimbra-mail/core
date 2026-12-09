//! Reading: a thread's messages and a draft, each from its raw message (its blob) through
//! `mime.rs`, as IMAP reads them, so what is checked of a message (its sender's
//! authenticity, its links and images) is the same whichever way it came. A message's key,
//! for its attachments, is its email id.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::{Result, anyhow};

use super::mapping;
use super::{Client, Email, RAW_KEPT, RAW_KEPT_BYTES, checked, gone};
use crate::mail::{Draft, DraftGone, Message};

/// What reading a message needs besides its blob.
const META: &[&str] = &[
    "id",
    "threadId",
    "blobId",
    "mailboxIds",
    "keywords",
    "receivedAt",
    "messageId",
];

/// Adds a message to those kept in memory, dropping the oldest past the count or the size.
fn keep_raw(kept: &mut VecDeque<(String, Arc<Vec<u8>>)>, key: &str, raw: Arc<Vec<u8>>) {
    kept.retain(|(k, _)| k != key);
    kept.push_back((key.to_string(), raw));
    let mut size: usize = kept.iter().map(|(_, raw)| raw.len()).sum();
    while kept.len() > RAW_KEPT || (kept.len() > 1 && size > RAW_KEPT_BYTES) {
        if let Some((_, dropped)) = kept.pop_front() {
            size -= dropped.len();
        }
    }
}

impl Client {
    /// A thread's messages with what reading them needs. Blocking (network: one request).
    fn thread_emails(&self, id: &str) -> Result<Vec<Email>> {
        self.thread_messages(id, META)
    }

    /// A message's raw content, from memory or the server: its blob, found by its id.
    /// Blocking (network, unless kept).
    pub(super) fn raw(&self, id: &str) -> Result<Arc<Vec<u8>>> {
        checked(id, "message")?;
        if let Some((_, raw)) = self.raw.lock().unwrap().iter().find(|(k, _)| k == id) {
            return Ok(raw.clone());
        }
        let email = self
            .emails(&[id.to_string()], META)?
            .pop()
            .ok_or_else(|| gone("message"))?;
        self.raw_of(&email)
    }

    /// A message's raw content, from memory or its blob. Blocking (network, unless kept).
    fn raw_of(&self, email: &Email) -> Result<Arc<Vec<u8>>> {
        if let Some((_, raw)) = self
            .raw
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == email.id)
        {
            return Ok(raw.clone());
        }
        let raw = Arc::new(self.download_blob(&email.blob_id, "message.eml", "message/rfc822")?);
        keep_raw(&mut self.raw.lock().unwrap(), &email.id, raw.clone());
        Ok(raw)
    }

    /// A thread's messages, oldest first (`Provider::thread`). Blocking (network: the
    /// thread, then each message's blob not kept in memory).
    pub(super) fn read_thread(&self, id: &str) -> Result<Vec<Message>> {
        let emails = self.thread_emails(id)?;
        let mailboxes = self.mailboxes()?;
        let receiver = self.receiver();
        let mut messages = Vec::new();
        // One message for each Message-ID (`by_message`): the account's own when any copy
        // of it is.
        for copies in super::by_message(&emails, mailboxes.role_id("trash")) {
            let email = copies[0];
            let raw = self.raw_of(email)?;
            if let Some(mut message) = crate::mime::message(&raw, &email.id, &receiver) {
                if message.timestamp_ms == 0 {
                    message.timestamp_ms = email.received_ms;
                }
                message.own_copy = copies.iter().any(|copy| mailboxes.own_copy(copy));
                // Unread: it arrived (a copy not the user's own, as mail to oneself has) and
                // no such copy is seen.
                let mut arrived = copies.iter().filter(|copy| !mailboxes.own_copy(copy));
                message.unread = arrived.clone().next().is_some()
                    && arrived.all(|copy| !copy.has(super::mapping::SEEN));
                message.bin = super::bin_of(&copies, &mailboxes);
                messages.push(message);
            }
        }
        messages.sort_by_key(|m| m.timestamp_ms);
        Ok(messages)
    }

    /// Whether a message is a draft here: in Drafts (or marked one, `$draft`).
    pub(super) fn is_draft(&self, email: &Email) -> Result<bool> {
        let mailboxes = self.mailboxes()?;
        Ok(email.has(mapping::DRAFT)
            || mailboxes
                .role_id("drafts")
                .is_some_and(|drafts| email.is_in(drafts)))
    }

    /// A draft by its id (`Provider::draft`): `DraftGone` when it is not there, or no
    /// longer a draft. Blocking (network).
    pub(super) fn read_draft(&self, id: &str) -> Result<Draft> {
        checked(id, "draft")?;
        let email = self
            .emails(&[id.to_string()], META)?
            .pop()
            .ok_or(DraftGone)?;
        if !self.is_draft(&email)? {
            return Err(DraftGone.into());
        }
        let raw = self.raw_of(&email)?;
        crate::mime::draft(&raw, id, id, &email.thread_id)
            .ok_or_else(|| anyhow!("That draft could not be read."))
    }

    /// The newest draft in a thread (`Provider::draft_for_thread`). Blocking (network).
    pub(super) fn thread_draft(&self, thread_id: &str) -> Result<Draft> {
        let emails = match self.thread_emails(thread_id) {
            Ok(emails) => emails,
            Err(error) if crate::mail::is_gone(&error) => return Err(DraftGone.into()),
            Err(error) => return Err(error),
        };
        let mut drafts = Vec::new();
        for email in emails {
            if self.is_draft(&email)? {
                drafts.push(email);
            }
        }
        let email = drafts
            .into_iter()
            .max_by_key(|e| e.received_ms)
            .ok_or(DraftGone)?;
        let raw = self.raw_of(&email)?;
        crate::mime::draft(&raw, &email.id, &email.id, thread_id)
            .ok_or_else(|| anyhow!("That draft could not be read."))
    }
}
