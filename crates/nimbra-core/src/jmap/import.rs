//! A message of another account put into a mailbox (`Provider::import_message`): its blob
//! uploaded, then `Email/import` (RFC 8621 4.8) with the mailbox, `$seen` and `$flagged` as
//! it was read and starred, and `receivedAt`.
//!
//! The mailbox is looked in first, so asking again after a lost answer makes no second
//! copy: for the Message-ID (the `header` filter), and for mail of that sender with that
//! subject, as some servers do not search that header (Stalwart). Of what is found, those
//! with the very Message-ID are read and compared (`imap_mail::same_mail`), as over IMAP.
//!
//! A server that keeps one copy of a message in the whole account answers `alreadyExists`
//! with the one it has (Fastmail). That one is then put in the mailbox too, out of Trash
//! and Spam, and where a message is in one mailbox only, moved there.

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Map, Value, json};

use super::write::refusal;
use super::{Batch, Client, Email, back, emails_in, gone, is_id};
use crate::imap_mail::{SAME_MOST, same_mail};
use crate::mail::{Carried, MayHaveArrived, NoMessageId, NotKept, OtherMailbox};

/// How many messages of the mailbox are asked for when it is looked in for one: those
/// with its Message-ID, or of its sender with its subject.
const LOOKED_AT: usize = 50;

/// What telling a message in a mailbox needs.
const FOUND: &[&str] = &["id", "threadId", "blobId", "mailboxIds", "messageId"];

impl Client {
    /// `Provider::import_message`. Blocking (network: the look, the upload, the import and
    /// a look at what came).
    pub(super) fn import(&self, raw: &[u8], label: &str, state: &Carried) -> Result<String> {
        // Without a Message-ID it could not be found again, here or after a lost answer.
        let head = crate::mime::headers(raw).context("This message could not be read.")?;
        let Some(id) = crate::mail::normal_message_id(&head.message_id) else {
            bail!(NoMessageId);
        };
        if crate::scoping::split(label).is_some() {
            bail!(OtherMailbox);
        }
        let mailboxes = self.labels_known(&[label], &[])?;
        let Some(mailbox) = mailboxes.mailbox_of(label).map(str::to_string) else {
            bail!("That folder is no longer there.");
        };
        // Not told as new mail while it is put there (`changes_since`).
        self.putting.lock().unwrap().insert(id.clone());
        let put = self.import_as(raw, &head, &id, &mailbox, state);
        let mut putting = self.putting.lock().unwrap();
        putting.remove(&id);
        // The feed may name it only after this: its id stays until then.
        if let Ok(email) = &put {
            putting.insert(email.id.clone());
        }
        drop(putting);
        let email = put?;
        self.learn(std::slice::from_ref(&email));
        self.save_index();
        Ok(crate::mail::message_row_id(&email.thread_id, &email.id))
    }

    /// `import`, once it is known where it goes.
    fn import_as(
        &self,
        raw: &[u8],
        head: &crate::mime::Headers,
        id: &str,
        mailbox: &str,
        state: &Carried,
    ) -> Result<Email> {
        if let Some(there) = self.same_in(mailbox, id, raw, head)? {
            return Ok(there);
        }
        let blob = self.upload_blob(raw, "message/rfc822")?;
        let mut keywords = Map::new();
        if !state.unread {
            keywords.insert("$seen".into(), Value::Bool(true));
        }
        if state.starred {
            keywords.insert("$flagged".into(), Value::Bool(true));
        }
        let mut email = json!({ "blobId": blob, "mailboxIds": { mailbox: true },
            "keywords": keywords });
        // A date a server would not read is left out: the server then dates it now.
        let received = state
            .received_ms
            .and_then(chrono::DateTime::from_timestamp_millis)
            .filter(|date| (1970..=9999).contains(&chrono::Datelike::year(date)));
        if let Some(received) = received {
            email["receivedAt"] =
                json!(received.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        }
        self.wrote();
        // Not asked again by itself: an import sent twice could be there twice.
        let answer = match self.call_one(
            "Email/import",
            json!({ "accountId": self.account_id()?, "emails": { "m": email } }),
        ) {
            Ok(answer) => answer,
            // The answer never came: the server may have it all the same.
            Err(lost) if lost.is::<MayHaveArrived>() => {
                return match self.same_in(mailbox, id, raw, head) {
                    Ok(Some(there)) => Ok(there),
                    _ => Err(lost),
                };
            }
            Err(error) => return Err(error),
        };
        let created = match answer.pointer("/notCreated/m") {
            Some(refused) => match existing(refused) {
                Some(kept) => self.put_in(&kept, mailbox)?,
                None => {
                    return Err(refusal(&answer, "notCreated").map_or_else(
                        || anyhow!("The mail server did not take the message."),
                        |(_, refused)| refused.into(),
                    ));
                }
            },
            None => answer
                .pointer("/created/m/id")
                .and_then(Value::as_str)
                .filter(|id| is_id(id))
                .ok_or_else(|| anyhow!("The mail server did not say where the message is."))?
                .to_string(),
        };
        // Looked at before it is said to be there: what is asked for next is to take the
        // original away.
        let there = self.emails(&[created], FOUND)?.pop();
        Ok(there.filter(|email| email.is_in(mailbox)).ok_or(NotKept)?)
    }

    /// The message `raw` (its headers read as `head`, its Message-ID `id`) in `mailbox`, when
    /// it is there: not only one with its Message-ID, which the sender writes. Blocking
    /// (network: one request, and each one compared read whole).
    fn same_in(
        &self,
        mailbox: &str,
        id: &str,
        raw: &[u8],
        head: &crate::mime::Headers,
    ) -> Result<Option<Email>> {
        let bare = id.trim_start_matches('<').trim_end_matches('>');
        let mut either = vec![json!({ "header": ["Message-ID", bare] })];
        let mut written = Map::new();
        if !head.from.address.is_empty() {
            written.insert("from".into(), json!(head.from.address));
        }
        if !head.subject.trim().is_empty() {
            written.insert("subject".into(), json!(head.subject));
        }
        if !written.is_empty() {
            either.push(Value::Object(written));
        }
        let account = self.account_id()?;
        let mut batch = Batch::new();
        let query = batch.add(
            "Email/query",
            json!({ "accountId": account, "filter": { "operator": "AND", "conditions": [
                { "inMailbox": mailbox },
                { "operator": "OR", "conditions": either },
            ] }, "sort": [{ "property": "receivedAt", "isAscending": false }],
                "limit": LOOKED_AT }),
        );
        let got = batch.add(
            "Email/get",
            json!({ "accountId": account, "#ids": back(&query, "Email/query", "/ids"),
                "properties": FOUND }),
        );
        let answers = self.call(&batch)?;
        let found = emails_in(answers.of(&got, "Email/get")?);
        let named = found.into_iter().filter(|email| {
            is_id(&email.id) && email.is_in(mailbox) && email.message_id.as_deref() == Some(bare)
        });
        for email in named.take(SAME_MOST) {
            let there = self.download_blob(&email.blob_id, "message.eml", "message/rfc822")?;
            if same_mail(&there, raw, head) {
                return Ok(Some(email));
            }
        }
        Ok(None)
    }

    /// Puts the message the server already has (`kept`, an import's `alreadyExists`) in
    /// `mailbox`: beside the mailboxes it is in, but out of Trash and Spam; where a message
    /// is in one mailbox only, that one. Its id. Blocking (network).
    fn put_in(&self, kept: &str, mailbox: &str) -> Result<String> {
        let email =
            (self.emails(&[kept.to_string()], FOUND)?.pop()).ok_or_else(|| gone("message"))?;
        if email.is_in(mailbox) {
            return Ok(email.id);
        }
        let mailboxes = self.mailboxes()?;
        let mut patch = Map::new();
        if self.session()?.max_mailboxes == Some(1) {
            patch.insert("mailboxIds".into(), json!({ mailbox: true }));
        } else {
            patch.insert(format!("mailboxIds/{mailbox}"), Value::Bool(true));
            for bin in ["trash", "junk"] {
                if let Some(bin) = mailboxes.role_id(bin).filter(|bin| email.is_in(bin)) {
                    patch.insert(format!("mailboxIds/{bin}"), Value::Null);
                }
            }
        }
        self.update(vec![(email.id.clone(), patch)])?;
        Ok(email.id)
    }
}

/// The message a refused import says the server already has (`alreadyExists`,
/// `existingId`).
fn existing(refused: &Value) -> Option<String> {
    let kind = refused.get("type").and_then(Value::as_str)?;
    let id = refused.get("existingId").and_then(Value::as_str)?;
    (kind == "alreadyExists" && is_id(id)).then(|| id.to_string())
}

#[cfg(test)]
mod tests;
