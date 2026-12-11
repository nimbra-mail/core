//! `Engine`: what a message being written starts with, and the HTML sent, as the macOS
//! app builds them (`nimbra_core::composing`).

use nimbra_core::composing::{self, Answer};
use nimbra_core::listing;

use crate::engine::Engine;
use crate::error::{NimbraError, Result};
use crate::types::*;

#[uniffi::export]
impl Engine {
    /// What a reply, reply-all or forward of a thread's latest message starts with: its
    /// subject, who it goes to (never the account itself nor one of its aliases, each once;
    /// reply-all keeps Cc and, on the account's own message, Bcc where they were), the
    /// earlier message quoted (a reply only when Quote replies is on), the files a forward
    /// carries (a forward as an attachment: the message itself, as an `.eml`, and nothing
    /// quoted), the account's default signature, and the address it is from (the alias the
    /// message was sent to, else the account's own). `date_text` is that message's date as the app writes
    /// it (it goes into "On …, … wrote:"). From the device when the thread is kept with its
    /// messages, else fetched (network) and kept.
    pub fn start_answer(
        &self,
        account_id: String,
        thread_id: String,
        kind: AnswerKind,
        date_text: String,
    ) -> Result<DraftStart> {
        let open = self.connect(&account_id)?;
        let row = match listing::kept_thread(&open.store, &thread_id) {
            Some(row) => row,
            None => {
                let mut row = match listing::find_kept(&open.store, &thread_id) {
                    Some(row) => row,
                    None => listing::Row::from_summary(open.client.summary(&thread_id, false)?),
                };
                let messages = open.client.thread(&thread_id)?;
                row.fill(messages);
                row
            }
        };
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
