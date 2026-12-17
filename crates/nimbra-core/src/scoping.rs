//! Ids made one account's among several read through one connection: a JMAP account's
//! shared accounts (`jmap::shared`), a Microsoft account's shared mailboxes
//! (`delegated`). Each other mailbox is read by a client of its own, whose ids may be the
//! same as the account's own (an `INBOX` folder's label, a thread of a message in both), so
//! its ids leave with its key before them and `;` between (`b;T12`; a message row's both
//! parts, `m:b;T12:b;M4`).
//!
//! `;` is in no JMAP id (RFC 8620 1.2), no Message-ID (RFC 5322 3.6.4, a thread id on
//! Mailflare), no blob id and no IMAP id (folder names, keys and threads are written in
//! hex); it is not the colon a message row splits at, and a store record's name drops it.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::mail::{Draft, Label, Message, SavedDraft, Summary};

/// What goes between a mailbox's key and an id of its.
pub(crate) const SEPARATOR: char = ';';

/// Whether `key` can be a mailbox's key: 1 to 255 ASCII letters, digits, `-` and `_` (a
/// JMAP id, an account id).
fn is_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 255
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// An id of another mailbox's, as it leaves: its key before it.
pub(crate) fn scoped(key: &str, id: &str) -> String {
    format!("{key}{SEPARATOR}{id}")
}

/// A row's id as it leaves: a thread's scoped, or a message row's thread and message each.
pub(crate) fn scoped_row(key: &str, id: &str) -> String {
    match crate::mail::message_row(id) {
        Some((thread, message)) => {
            crate::mail::message_row_id(&scoped(key, thread), &scoped(key, message))
        }
        None => scoped(key, id),
    }
}

/// The key and the rest of a scoped id; `None` for one that is not.
pub(crate) fn split(id: &str) -> Option<(&str, &str)> {
    id.split_once(SEPARATOR)
        .filter(|(key, rest)| is_key(key) && !rest.is_empty())
}

/// The key of a scoped row id and the row's own id: a message row's when both its parts
/// are the same mailbox's.
pub(crate) fn split_row(id: &str) -> Option<(&str, String)> {
    match crate::mail::message_row(id) {
        Some((thread, message)) => {
            let (key, thread) = split(thread)?;
            let (same, message) = split(message)?;
            (same == key).then(|| (key, crate::mail::message_row_id(thread, message)))
        }
        None => split(id).map(|(key, rest)| (key, rest.to_string())),
    }
}

/// Whether a row's label is one every mailbox has the same (`INBOX`, `UNREAD`, `STARRED`,
/// `SHARED`, Gmail's `CATEGORY_...`): capital letters and `_`. Every other (a JMAP
/// mailbox's `jmap-...`, an IMAP folder's `f...`) is its own mailbox's.
pub(crate) fn is_system_label(label: &str) -> bool {
    !label.is_empty() && label.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
}

/// What another mailbox's client gives, its ids made the account's (`scoped`) as it leaves.
pub(crate) trait Scoped {
    fn scoped(self, key: &str) -> Self;
}

impl Scoped for () {
    fn scoped(self, _: &str) -> Self {}
}

/// A page token: the mailbox's own, asked again of it.
impl Scoped for String {
    fn scoped(self, _: &str) -> Self {
        self
    }
}

impl<T: Scoped> Scoped for Option<T> {
    fn scoped(self, key: &str) -> Self {
        self.map(|t| t.scoped(key))
    }
}

/// What has no ids in it (a message's raw content, a count).
pub(crate) struct Unscoped<T>(pub(crate) T);

impl<T> Scoped for Unscoped<T> {
    fn scoped(self, _: &str) -> Self {
        self
    }
}

impl<T: Scoped> Scoped for Vec<T> {
    fn scoped(self, key: &str) -> Self {
        self.into_iter().map(|t| t.scoped(key)).collect()
    }
}

/// A label's count.
impl Scoped for (u32, u32) {
    fn scoped(self, _: &str) -> Self {
        self
    }
}

impl Scoped for bool {
    fn scoped(self, _: &str) -> Self {
        self
    }
}

impl<T: Scoped> Scoped for Result<T> {
    fn scoped(self, key: &str) -> Self {
        self.map(|t| t.scoped(key))
    }
}

impl<A: Scoped, B: Scoped> Scoped for (A, B) {
    fn scoped(self, key: &str) -> Self {
        (self.0.scoped(key), self.1.scoped(key))
    }
}

/// Its folders' labels made the account's, and `SHARED` beside them (once).
fn scoped_labels(key: &str, labels: &mut Vec<String>) {
    for label in labels.iter_mut() {
        if !is_system_label(label) {
            *label = scoped(key, label);
        }
    }
    if !labels.iter().any(|l| l == crate::mail::SHARED) {
        labels.push(crate::mail::SHARED.to_string());
    }
}

impl Scoped for Summary {
    fn scoped(mut self, key: &str) -> Self {
        self.id = scoped_row(key, &self.id);
        scoped_labels(key, &mut self.labels);
        for labels in &mut self.message_labels {
            scoped_labels(key, labels);
        }
        self
    }
}

impl Scoped for Message {
    fn scoped(mut self, key: &str) -> Self {
        self.key = scoped(key, &self.key);
        for attachment in &mut self.attachments {
            attachment.message_id = scoped(key, &attachment.message_id);
        }
        self
    }
}

/// A thread id that may be empty (not known): scoped when it is not.
fn scoped_thread(key: &str, thread: &mut String) {
    if !thread.is_empty() {
        *thread = scoped(key, thread);
    }
}

impl Scoped for Draft {
    fn scoped(mut self, key: &str) -> Self {
        self.id = scoped(key, &self.id);
        scoped_thread(key, &mut self.thread_id);
        for attachment in &mut self.attachments {
            attachment.message_id = scoped(key, &attachment.message_id);
        }
        if let Some(reply) = &mut self.reply {
            scoped_thread(key, &mut reply.thread_id);
        }
        self
    }
}

impl Scoped for SavedDraft {
    fn scoped(mut self, key: &str) -> Self {
        self.id = scoped(key, &self.id);
        scoped_thread(key, &mut self.thread_id);
        self
    }
}

impl Scoped for Label {
    fn scoped(mut self, key: &str) -> Self {
        self.id = scoped(key, &self.id);
        self
    }
}

/// Which client an id is for.
pub(crate) enum Route<C> {
    /// The account's own.
    Own,
    /// Another mailbox's client, and the id as it knows it.
    Shared(C, String),
    /// A mailbox the account no longer reads: its ids are gone.
    Gone,
}

/// Where the change feed is for the account and the other mailboxes it reads
/// (`Provider::history`): the account's own point alone while it reads none (as before
/// there were any), else this as JSON, each other mailbox's point by its key.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Points {
    pub(crate) own: String,
    pub(crate) shared: BTreeMap<String, String>,
}

impl Points {
    /// The points in `text`: a plain point is the account's own alone.
    pub(crate) fn read(text: &str) -> Points {
        serde_json::from_str(text).unwrap_or_else(|_| Points {
            own: text.to_string(),
            shared: BTreeMap::new(),
        })
    }

    pub(crate) fn text(&self) -> String {
        if self.shared.is_empty() {
            self.own.clone()
        } else {
            serde_json::to_string(self).unwrap_or_default()
        }
    }
}

/// One result for each id: `found`'s, or its error for each (`mail::Errors`).
pub(crate) fn each(ids: &[String], found: Result<Vec<Result<()>>>) -> Vec<Result<()>> {
    match found {
        Ok(found) => found,
        Err(error) => {
            let mut errors = crate::mail::Errors::new(error);
            ids.iter().map(|_| Err(errors.next())).collect()
        }
    }
}

/// Borrowed, as the clients' own methods take them.
pub(crate) fn refs(labels: &[String]) -> Vec<&str> {
    labels.iter().map(String::as_str).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_labels_stay_and_a_mailboxs_own_are_scoped() {
        let mut row = crate::testing::Fake::thread("T1", &["INBOX", "UNREAD", "f4142"], 1);
        row.labels.push("jmap-P1".into());
        let row = row.scoped("b");
        assert_eq!(row.id, "b;T1");
        assert_eq!(
            row.labels,
            [
                "INBOX",
                "UNREAD",
                "b;f4142",
                "b;jmap-P1",
                crate::mail::SHARED
            ]
        );
        // `SHARED` already there is not added twice.
        let mut shared = crate::testing::Fake::thread("T2", &["f41", crate::mail::SHARED], 1);
        shared = shared.scoped("c");
        assert_eq!(shared.labels, ["c;f41", crate::mail::SHARED]);
        assert_eq!(shared.message_labels, [vec!["c;f41", crate::mail::SHARED]]);
        for system in ["INBOX", "CATEGORY_SOCIAL", "SHARED"] {
            assert!(is_system_label(system), "{system}");
        }
        for own in ["", "f494e424f58", "jmap-P1", "Label_1", "Inbox"] {
            assert!(!is_system_label(own), "{own}");
        }
    }

    #[test]
    fn points_read_a_plain_point_as_the_accounts_own() {
        let plain = Points::read("42");
        assert_eq!(plain.own, "42");
        assert!(plain.shared.is_empty());
        assert_eq!(plain.text(), "42");
        let mut both = Points {
            own: "42".into(),
            shared: BTreeMap::new(),
        };
        both.shared.insert("a1b2".into(), "7".into());
        assert_eq!(Points::read(&both.text()), both);
    }
}
