//! Reading, on rPGP (owned by agent R): signatures checked, messages decrypted. One of
//! the three files that use `pgp`.

use anyhow::Result;

use super::{Fingerprint, KeyInfo, PublicKey, SecretKey};

/// One signature, as checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Checked {
    /// The key it names as its issuer (issuer fingerprint subpacket, else the key id as
    /// far as it goes), to look its key up by.
    pub issuer: Option<Fingerprint>,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// It holds, made by this key (of those given).
    Good(KeyInfo),
    /// It does not hold for what it signs: changed since, or forged.
    Bad,
    /// None of the keys given made it.
    UnknownKey,
    /// Made with a hash no longer trusted for data (SHA-1, MD5) or an unusable key.
    Weak,
}

/// A message decrypted: what was inside, and the signatures it carried (signed, then
/// encrypted), checked against the keys given.
pub(crate) struct Decrypted {
    pub plaintext: Vec<u8>,
    pub signatures: Vec<Checked>,
}

/// Why a message was not decrypted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NotDecrypted {
    /// It is not encrypted to this key.
    NotForKey,
    /// Its integrity check (MDC, AEAD tag) is missing or fails: no plaintext is shown.
    Integrity,
    /// It is not an OpenPGP message, or is damaged, or too large.
    Malformed,
}

/// Checks a detached signature (`signature.asc`, armored or binary) over `content`, the
/// signed part's bytes exactly as signed (CRLF), against `keys`. One entry per signature
/// packet in it.
pub(crate) fn verify_detached(
    content: &[u8],
    signature: &[u8],
    keys: &[PublicKey],
) -> Vec<Checked> {
    let _ = (content, signature, keys);
    todo!("agent R: DetachedSignature::from_armor_single / from_bytes, DetachedSignature::verify")
}

/// Decrypts an OpenPGP message (armored or binary) with `secret`, checking any signatures
/// inside against `keys`. Plaintext only with a valid MDC or AEAD tag.
pub(crate) fn decrypt(
    ciphertext: &[u8],
    secret: &SecretKey,
    keys: &[PublicKey],
) -> Result<Decrypted, NotDecrypted> {
    let _ = (ciphertext, secret, keys);
    todo!("agent R: Message::from_armor / from_bytes, Message::decrypt, decompress, verify")
}

/// Checks a cleartext-signed text (`-----BEGIN PGP SIGNED MESSAGE-----`) against `keys`:
/// the text it signs, and its signatures.
pub(crate) fn verify_cleartext(
    armored: &[u8],
    keys: &[PublicKey],
) -> Result<(String, Vec<Checked>)> {
    let _ = (armored, keys);
    todo!("agent R: CleartextSignedMessage::from_armor, signed_text, verify")
}
