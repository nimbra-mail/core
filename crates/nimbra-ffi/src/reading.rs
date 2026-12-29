//! What the apps read from a message's own text, on the device: the sign-in code it gives
//! and where its quoted history starts; and whether what was written speaks of a file.

use nimbra_core::{attachment_words, codes, quoted, rich};

use crate::types::*;

/// An email's HTML in two pages (`split_quoted_html`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct QuotedHtml {
    /// The email without its trailing history.
    pub written: String,
    /// The history alone.
    pub quoted: String,
}

/// The sign-in or verification code a message gives, for a card with Copy code under the
/// subject, as the Mac shows it for a conversation's latest message (`subject` is the
/// conversation's): 4 to 8 digits, or 6 to 8 capital letters
/// and digits ("4F7A92C1"), it names as a code, in any language Nimbra speaks. `None`
/// when it gives none or two different ones, and always for a message in Spam, one that
/// failed its sender check (`Authenticity::Fail`) and the account's own. Copy it only when
/// the user taps. Leave the card out while Spam or Drafts is shown. Read here: nothing is
/// sent anywhere. Memory only.
#[uniffi::export]
pub fn sign_in_code(subject: String, message: &MailMessage) -> Option<String> {
    let blocks: Vec<rich::Block> = message.blocks.iter().map(block).collect();
    codes::offered(
        message.protected_subject.as_deref().unwrap_or(&subject),
        &blocks,
        message.authenticity.into(),
        message.bin.map(|bin| match bin {
            MessageBin::Trash => nimbra_core::mail::Bin::Trash,
            MessageBin::Spam => nimbra_core::mail::Bin::Spam,
        }),
        message.own_copy,
    )
}

/// The email's HTML without its trailing history (what `MailMessage::quoted_from` folds in
/// the reader), and that history alone, for the original view's "•••". `None` when it has
/// none: show all of it. Both are still the sender's HTML, for the same locked-down web
/// view. Memory only; parses the whole email, so call it off the main thread.
#[uniffi::export]
pub fn split_quoted_html(html: String) -> Option<QuotedHtml> {
    quoted::split(&html).map(|(written, quoted)| QuotedHtml { written, quoted })
}

/// The word that says a file comes with a message, when what was written has one ("attached",
/// "Anhang"), for the question before it goes with none (`Preferences::attachment_reminder`).
/// `language` is the app's, as a language tag ("de", "pt-BR", "zh-Hant-TW"); the English words
/// are looked for too. Give it only what was typed, without the signature and the quote.
/// Memory only.
#[uniffi::export]
pub fn mentions_attachment(written: String, language: String) -> Option<String> {
    attachment_words::mentions_attachment(&written, &language)
}

/// The engine's block again, as `codes` reads it.
fn block(block: &TextBlock) -> rich::Block {
    rich::Block {
        kind: match &block.kind {
            BlockKind::Paragraph => rich::Kind::Paragraph,
            BlockKind::Heading { level } => rich::Kind::Heading(*level),
            BlockKind::ListItem { marker, depth } => rich::Kind::Item {
                marker: marker.clone(),
                depth: *depth,
            },
            BlockKind::Code => rich::Kind::Code,
            BlockKind::Rule => rich::Kind::Rule,
            BlockKind::Image { src, alt } => rich::Kind::Image {
                src: src.clone(),
                alt: alt.clone(),
                width: None,
                height: None,
            },
        },
        quote: block.quote_depth,
        text: block.text.clone(),
        spans: block
            .spans
            .iter()
            .map(|span| rich::Span {
                range: span.start as usize..span.end as usize,
                bold: span.bold,
                italic: span.italic,
                code: span.code,
                link: span.link.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(body: &str) -> MailMessage {
        let raw = format!(
            "From: Bank <no-reply@bank.example>\r\nTo: ana@example.org\r\nSubject: Sign in\r\n\
             Message-ID: <code@bank.example>\r\nMIME-Version: 1.0\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
        );
        crate::parse_message(raw.into_bytes()).unwrap()
    }

    #[test]
    fn a_code_is_offered_only_on_mail_that_can_be_trusted_with_it() {
        let mail = message("Your code is 314159.");
        let offer = |m: &MailMessage| sign_in_code("Sign in".into(), m);
        assert_eq!(offer(&mail).as_deref(), Some("314159"));
        let forged = MailMessage {
            authenticity: Authenticity::Fail,
            ..mail.clone()
        };
        assert_eq!(offer(&forged), None);
        let spam = MailMessage {
            bin: Some(MessageBin::Spam),
            ..mail.clone()
        };
        assert_eq!(offer(&spam), None);
        // Offsets no text has, as only a caller's mistake gives, are no panic.
        let mut odd = mail;
        odd.blocks[0].text = "Your code is é 314159".into();
        odd.blocks[0].spans = vec![TextSpan {
            start: 14,
            end: u32::MAX,
            bold: false,
            italic: false,
            code: false,
            link: Some("https://x.example".into()),
        }];
        assert_eq!(offer(&odd), None);
    }

    #[test]
    fn a_replys_history_is_told_from_what_was_written() {
        // As Outlook writes one in plain text.
        let mail = message(
            "Friday works.\r\n\r\n-----Original Message-----\r\nFrom: Ana\r\n\
             Sent: Tuesday\r\nTo: Ben\r\n\r\nLunch?",
        );
        let from = mail.quoted_from.unwrap() as usize;
        assert_eq!(from, 1);
        assert!(mail.blocks[from].text.starts_with("-----Original"));
        assert_eq!(mail.blocks.last().unwrap().text, "Lunch?");
        // "On … wrote:" and "> " lines never reach the blocks of plain text: nothing to fold.
        let mail = message(
            "Friday works.\r\n\r\nOn Tue, 3 Nov 2026, Ana <ana@example.org> wrote:\r\n\r\n> Lunch?",
        );
        assert_eq!(mail.quoted_from, None);
        assert_eq!(mail.blocks.len(), 1);
        assert_eq!(mail.blocks[0].text, "Friday works.");
        // In HTML they do, as Thunderbird writes them.
        let quoted = crate::parse_message(
            b"From: Ben <ben@example.org>\r\nTo: ana@example.org\r\nSubject: Re: Lunch\r\n\
              Message-ID: <reply@example.org>\r\nMIME-Version: 1.0\r\n\
              Content-Type: text/html; charset=utf-8\r\n\r\n\
              <p>Friday works.</p><div class=\"moz-cite-prefix\">On Tue, 3 Nov 2026, Ana \
              wrote:</div><blockquote type=\"cite\"><p>Lunch?</p></blockquote>\r\n"
                .to_vec(),
        )
        .unwrap();
        let from = quoted.quoted_from.unwrap() as usize;
        assert!(quoted.blocks[from].text.starts_with("On Tue"));
        assert_eq!(message("Lunch on Friday?").quoted_from, None);
        let html = "<div>Yes.</div><div class=\"gmail_quote\">On Tue, 3 Nov 2026, Ana \
                    &lt;ana@example.org&gt; wrote:<blockquote type=\"cite\">Lunch?</blockquote></div>";
        let split = split_quoted_html(html.into()).unwrap();
        assert!(split.written.contains("Yes.") && !split.written.contains("Lunch?"));
        assert!(split.quoted.contains("Lunch?") && !split.quoted.contains("Yes."));
        assert_eq!(split_quoted_html("<p>Yes.</p>".into()), None);
    }
}
