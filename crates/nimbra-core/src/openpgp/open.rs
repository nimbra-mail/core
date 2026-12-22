//! A PGP/MIME message read (owned by agent R): its layers taken off, outermost first,
//! until what is left is the message itself, which `mime` reads as it reads any.
//!
//! - `multipart/signed` (`application/pgp-signature`): the first part is what was signed,
//!   byte for byte between the boundaries; the second its detached signature.
//! - `multipart/encrypted` (`application/pgp-encrypted`): a `Version: 1` part, then the
//!   encrypted message, decrypted with the account's key.
//!
//! What is left keeps the outer message's headers and takes the inner entity's
//! `Content-*` ones (`protection::layers::spliced`). Anything that cannot be opened is left
//! as it is, so a message is always shown.
//!
//! Until signatures are checked and messages decrypted here, a signed message reads as
//! ordinary mail (its first part, no verdict, no `signature.asc` file) and an encrypted
//! one is `Locked`, its `encrypted.asc` a file to open elsewhere.

use std::borrow::Cow;

use mail_parser::MessageParser;

use crate::protection::layers::{body_offset, parts, spliced};
use crate::protection::{Encryption, Keys, Opened, Scheme, scheme_of};

/// Takes `raw`'s PGP/MIME layers off.
pub(crate) fn open<'a>(raw: &'a [u8], keys: &Keys) -> Opened<'a> {
    let _ = keys;
    let mut opened = Opened::plain(raw);
    let Some(head) = MessageParser::default().parse_headers(raw) else {
        return opened;
    };
    let Some(kind) = head.content_type() else {
        return opened;
    };
    let type_and_subtype =
        format!("{}/{}", kind.ctype(), kind.subtype().unwrap_or_default()).to_ascii_lowercase();
    if scheme_of(&type_and_subtype, kind.attribute("protocol")) != Some(Scheme::OpenPgp) {
        return opened;
    }
    match type_and_subtype.as_str() {
        "multipart/signed" => {
            let content = kind.attribute("boundary").and_then(|boundary| {
                let body = body_offset(raw)?;
                let content = *parts(&raw[body..], boundary).first()?;
                Some(spliced(raw, body, content))
            });
            if let Some(content) = content {
                opened.raw = Cow::Owned(content);
            }
        }
        _ => {
            opened.security.encryption = Encryption::Locked;
            opened.security.scheme = Scheme::OpenPgp;
        }
    }
    opened
}
