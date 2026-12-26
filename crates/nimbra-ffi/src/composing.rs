//! `Engine`: what a message being written starts with, and the HTML sent, as the macOS
//! app builds them (`nimbra_core::composing`).

use nimbra_core::composing::{self, Answer};
use nimbra_core::{listing, mail};

use crate::engine::{Engine, Open};
use crate::error::{NimbraError, Result};
use crate::types::*;

/// The row whose latest message a reply or forward of `id` answers, with its messages: a
/// thread's, from the device when it is kept with them, else fetched; or, for a message row
/// (`mail::message_row_id`), that message alone, always fetched, its reply still in its
/// thread.
fn row_to_answer(open: &Open, id: &str) -> Result<listing::Row> {
    if let Some((thread, _)) = mail::message_row(id) {
        let message = open.client.message(id)?;
        let mut row = listing::Row::from_summary(mail::row_of(&*open.client, id, false)?);
        // Before the message is filled in, which says what thread its reply goes in.
        row.id = Some(thread.to_string());
        row.message = None;
        row.fill(vec![message]);
        return Ok(row);
    }
    if let Some(row) = listing::kept_thread(&open.store, id) {
        return Ok(row);
    }
    let mut row = match listing::find_kept(&open.store, id) {
        Some(row) => row,
        None => listing::Row::from_summary(open.client.summary(id, false)?),
    };
    row.fill(open.client.thread(id)?);
    Ok(row)
}

/// The row of `id` as if its message with this `key` (or row id, `mail::message_row_id`) were
/// all it held (`Row::only`), from the device when it is kept there, else fetched.
fn message_to_answer(open: &Open, id: &str, key: &str) -> Result<listing::Row> {
    if key.is_empty() {
        return Err(NimbraError::NotFound);
    }
    if let Some((thread, _)) = mail::message_row(key) {
        if id != thread && id != key {
            return Err(NimbraError::NotFound);
        }
        // On IMAP made of its Message-ID, so it finds the message in whichever folder.
        let kept = listing::kept_thread(&open.store, thread).and_then(|row| {
            let message = row.messages().into_iter().find(|message| {
                let header = &message.header;
                let row = open
                    .client
                    .message_row_of(thread, &header.key, &header.message_id);
                row.as_deref() == Some(key)
            })?;
            row.only(&message.header.key)
        });
        return kept.map_or_else(|| row_to_answer(open, key), Ok);
    }
    if mail::message_row(id).is_some() {
        // A message listed on its own is the only one there.
        return row_to_answer(open, id)?
            .only(key)
            .ok_or(NimbraError::NotFound);
    }
    if let Some(row) = listing::kept_thread(&open.store, id).and_then(|row| row.only(key)) {
        return Ok(row);
    }
    let mut row = match listing::find_kept(&open.store, id) {
        Some(row) => row,
        None => listing::Row::from_summary(open.client.summary(id, false)?),
    };
    row.fill(open.client.thread(id)?);
    row.only(key).ok_or(NimbraError::NotFound)
}

#[uniffi::export]
impl Engine {
    /// What a reply, reply-all or forward of a thread's latest message starts with: its
    /// subject, who it goes to (never the account itself nor one of its aliases, each once;
    /// reply-all keeps Cc and, on the account's own message, Bcc where they were), the
    /// earlier message quoted (a reply only when Quote replies is on), the files a forward
    /// carries (a forward as an attachment: the message itself, as an `.eml`, and nothing
    /// quoted), the account's default signature, and the address it is from (the alias the
    /// message was sent to, else the account's own). `date_text` is that message's date as the app writes
    /// it (it goes into "On …, … wrote:").
    ///
    /// `thread_id` may also be a message's row id (`messages_page`, `search_messages`): then
    /// it answers exactly that message, whatever came after it in its conversation, and
    /// `DraftStart::reply` names the conversation, so the answer joins it.
    ///
    /// From the device when the thread is kept with its messages; else, and always for a
    /// message's row, network.
    pub fn start_answer(
        &self,
        account_id: String,
        thread_id: String,
        kind: AnswerKind,
        date_text: String,
    ) -> Result<DraftStart> {
        let open = self.connect(&account_id)?;
        let row = row_to_answer(&open, &thread_id)?;
        self.answer_row(account_id, row, kind, date_text)
    }

    /// `start_answer` for any message of a conversation, not only its latest: Reply, Reply
    /// all and Forward on the message with this `message_key` in `thread_id`, on every kind of
    /// account: its `MailMessage::row_id`, or its `key` for one without. With an account's own
    /// servers and with Microsoft, a message's key changes when it moves to another folder and
    /// its row id does not: only by its row id is one found that moved since the thread was
    /// read. The answer still joins the conversation. A
    /// message its thread no longer has is `not_found`, never another one answered in its
    /// place. From the device when the thread is kept with its messages; else network.
    pub fn start_answer_to(
        &self,
        account_id: String,
        thread_id: String,
        message_key: String,
        kind: AnswerKind,
        date_text: String,
    ) -> Result<DraftStart> {
        let open = self.connect(&account_id)?;
        let row = message_to_answer(&open, &thread_id, &message_key)?;
        self.answer_row(account_id, row, kind, date_text)
    }
}

impl Engine {
    /// What an answer to the message `row` reads starts with. Memory only.
    fn answer_row(
        &self,
        account_id: String,
        row: listing::Row,
        kind: AnswerKind,
        date_text: String,
    ) -> Result<DraftStart> {
        let account = self
            .account(&account_id)?
            .ok_or_else(|| NimbraError::invalid("There is no such account."))?;
        let own = account.addresses();
        // The address it was sent to, else the one Gmail starts new mail from.
        let from = composing::sent_to(&row.header, &own)
            .or_else(|| account.default_from().map(|p| p.address))
            .unwrap_or_else(|| account.email.clone());
        let sender = row.header.from.label().to_string();
        let answered = composing::answer(
            match kind {
                AnswerKind::Reply => Answer::Reply,
                AnswerKind::ReplyAll => Answer::ReplyAll,
                AnswerKind::Forward => Answer::Forward,
                AnswerKind::ForwardAsAttachment => Answer::ForwardAsAttachment,
            },
            &composing::Source {
                subject: &row.subject,
                sender: &sender,
                header: &row.header,
                body: &row.body,
                html: None,
                reply_to: row.reply.as_ref().map(|(_, reply)| reply.clone()),
                fallback_to: None,
                fallback_all: &[],
            },
            &own,
            date_text.trim(),
            self.preferences().quote_replies,
        );
        let signature = self.signature_for(account_id, Some(from.clone()));
        Ok(DraftStart {
            subject: answered.subject,
            to: answered.to,
            cc: answered.cc,
            bcc: answered.bcc,
            quoted: answered.quoted,
            kept: answered.kept.iter().map(AttachmentInfo::from).collect(),
            reply: answered.reply.map(|reply| ReplyRef {
                thread_id: reply.thread_id,
                message_id: reply.message_id,
                references: reply.references,
            }),
            signature,
            from,
        })
    }
}

/// The HTML part of an outgoing message, as the Mac sends it: what was written, the
/// signature (already cleaned: a `SignatureInfo`'s HTML) in its own block, then the quoted
/// earlier message (as text) in the usual quote block. Memory only.
#[uniffi::export]
pub fn message_html(written: String, signature: Option<String>, quoted: Option<String>) -> String {
    composing::message_html(&written, signature.as_deref(), quoted.as_deref())
}

/// A saved draft's HTML taken apart again: what was written (without the quote) and the
/// signature it was saved with. `None` for what was written when the HTML has no quote
/// block: then all of it was written. Memory only.
#[uniffi::export]
pub fn split_draft_html(html: String) -> DraftParts {
    let own = composing::own_html(&html);
    let (written, signature) = composing::split_signature(own.as_deref().unwrap_or(&html));
    DraftParts { written, signature }
}

/// A saved draft's HTML split at its quote block, for editing it again: what was written
/// (without the wrapper and line breaks `message_html` puts around it; its signature still
/// in it, for `split_draft_html`) and the quote block exactly as the draft has it. Keep the
/// quote and save with `message_html_quoting`, so it goes out as it was, once. `None` when
/// the HTML has no quote block. Memory only.
#[uniffi::export]
pub fn draft_parts(html: String) -> Option<DraftQuote> {
    composing::draft_parts(&html).map(|(written, quote)| DraftQuote { written, quote })
}

/// The HTML part of a draft edited again: what was written and the signature as
/// `message_html` puts them, then the draft's own quote block (`draft_parts`) unchanged.
/// Memory only.
#[uniffi::export]
pub fn message_html_quoting(written: String, signature: Option<String>, quote: String) -> String {
    composing::message_html_quoting(&written, signature.as_deref(), &quote)
}

/// Text as the editor's HTML: escaped, a `<div>` per line. Memory only.
#[uniffi::export]
pub fn text_to_html(text: String) -> String {
    nimbra_core::rich::text_to_html(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{engine, fake_account};

    /// A conversation of two messages, the older from Old, the newer from New.
    fn two(engine: &Engine, email: &str) -> (String, std::sync::Arc<nimbra_core::testing::Fake>) {
        let (id, fake) = fake_account(engine, email);
        fake.add_message("t", "old", &["INBOX"], 1);
        fake.add_message("t", "new", &["INBOX"], 2);
        (id, fake)
    }

    #[test]
    fn a_message_row_is_answered_itself_not_its_conversations_latest() {
        let engine = engine();
        let (id, _fake) = two(&engine, "answer-row@example.com");
        let answer = |row: &str, kind| {
            engine
                .start_answer(id.clone(), row.into(), kind, "Tue".into())
                .unwrap()
        };
        let row = mail::message_row_id("t", "old");
        for kind in [AnswerKind::Reply, AnswerKind::ReplyAll] {
            let start = answer(&row, kind);
            assert_eq!(start.to, ["old@example.com"]);
            assert_eq!(start.subject, "Re: Subject t");
            let reply = start.reply.unwrap();
            assert_eq!(
                reply.thread_id, "t",
                "in its conversation, never the row's id"
            );
            assert_eq!(reply.message_id, format!("<{row}@example.com>"));
        }
        let forward = answer(&row, AnswerKind::Forward);
        assert_eq!(forward.subject, "Fwd: Subject t");
        assert!(forward.to.is_empty() && forward.reply.is_none());
        let quoted = forward.quoted.unwrap();
        assert!(quoted.contains("old@example.com") && !quoted.contains("new@example.com"));
        assert!(quoted.contains(&format!("Body of {row}")), "{quoted}");
        let attached = answer(&row, AnswerKind::ForwardAsAttachment);
        assert_eq!(attached.kept.len(), 1);
        assert_eq!(attached.kept[0].message_id, "old");
        // The conversation still answers its latest, also once it is kept.
        engine.read_thread(id.clone(), "t".into()).unwrap();
        assert_eq!(answer("t", AnswerKind::Reply).to, ["new@example.com"]);
        assert_eq!(answer(&row, AnswerKind::Reply).to, ["old@example.com"]);
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_trashed_message_is_answered_and_a_deleted_one_is_not_found() {
        let engine = engine();
        let (id, fake) = two(&engine, "answer-gone@example.com");
        fake.add_message("t", "binned", &["TRASH"], 3);
        let start = |message: &str| {
            engine.start_answer(
                id.clone(),
                mail::message_row_id("t", message),
                AnswerKind::Reply,
                String::new(),
            )
        };
        assert_eq!(start("binned").unwrap().to, ["binned@example.com"]);
        assert!(matches!(start("deleted"), Err(NimbraError::NotFound)));
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_message_that_moved_since_it_was_read_is_answered_by_its_row_id() {
        let engine = engine();
        let (id, fake) = two(&engine, "answer-moved@example.com");
        let to = |message: &str| {
            let reply = AnswerKind::Reply;
            engine
                .start_answer_to(id.clone(), "t".into(), message.into(), reply, "".into())
                .map(|start| start.to)
        };
        let read = engine.read_thread(id.clone(), "t".into()).unwrap();
        let row = read.messages[0].row_id.clone().unwrap();
        let moved = |key: &str| {
            let mut keys = fake.moved_keys.lock().unwrap();
            keys.insert("old".into(), key.into());
        };
        // Archived: fetched again, it has another key.
        moved("archived");
        assert!(matches!(to("old"), Err(NimbraError::NotFound)));
        assert_eq!(to(&row).unwrap(), ["old@example.com"]);
        // And as kept, offline too.
        engine.refresh_mailbox(id.clone(), Mailbox::Inbox).unwrap();
        engine.read_thread(id.clone(), "t".into()).unwrap();
        fake.offline
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(to(&row).unwrap(), ["old@example.com"]);
        fake.offline
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // Never another message in place of one that is gone, or of another conversation's.
        for gone in [
            mail::message_row_id("t", "x"),
            mail::message_row_id("u", "old"),
        ] {
            assert!(matches!(to(&gone), Err(NimbraError::NotFound)));
        }
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn any_message_of_a_conversation_is_answered_by_its_key() {
        let engine = engine();
        let (id, fake) = two(&engine, "answer-key@example.com");
        let start = |key: &str, kind| {
            engine.start_answer_to(id.clone(), "t".into(), key.into(), kind, "Mon".into())
        };
        engine.refresh_mailbox(id.clone(), Mailbox::Inbox).unwrap();
        let read = engine.read_thread(id.clone(), "t".into()).unwrap();
        let keys: Vec<&str> = read.messages.iter().map(|m| m.key.as_str()).collect();
        assert_eq!(keys, ["old", "new"]);
        // Or by its row's id, which a message has as read, as kept and on its own.
        let row = read.messages[0].row_id.clone().unwrap();
        assert_eq!(row, mail::message_row_id("t", "old"));
        let answer = engine.start_answer(id.clone(), row.clone(), AnswerKind::Reply, "".into());
        assert_eq!(answer.unwrap().to, ["old@example.com"]);
        let kept = engine.cached_thread(id.clone(), "t".into()).unwrap();
        assert_eq!(kept.unwrap().messages[0].row_id.as_ref(), Some(&row));
        let alone = engine.read_message(id.clone(), row.clone()).unwrap();
        assert_eq!(alone.messages[0].row_id, Some(row));
        // As kept: also offline.
        fake.offline
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let old = start("old", AnswerKind::Reply).unwrap();
        assert_eq!(old.to, ["old@example.com"]);
        assert_eq!(old.reply.unwrap().thread_id, "t");
        assert_eq!(
            start("new", AnswerKind::Reply).unwrap().to,
            ["new@example.com"]
        );
        let forward = start("old", AnswerKind::Forward).unwrap();
        assert!(forward.quoted.unwrap().contains("old@example.com"));
        fake.offline
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // Never another message in place of one that is gone.
        for gone in ["deleted", ""] {
            assert!(matches!(
                start(gone, AnswerKind::Reply),
                Err(NimbraError::NotFound)
            ));
        }
        engine.remove_account(id).unwrap();
    }
}
