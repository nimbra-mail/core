//! A message written as PGP/MIME (owned by agent W): its MIME entity (the body with its
//! own `Content-*` headers) is wrapped, and the message's headers stay outside.
//!
//! - Signed: `multipart/signed; protocol="application/pgp-signature"; micalg=pgp-<hash>`,
//!   the entity as it was and a detached signature (`signature.asc`).
//! - Encrypted: `multipart/encrypted; protocol="application/pgp-encrypted"`, a `Version: 1`
//!   part and `encrypted.asc`, to every recipient and the sender, so the Sent copy stays
//!   readable. Signed inside the encryption, never signed in the clear as well.
//! - A draft is only ever read by its writer: an encrypted one is encrypted to the sender
//!   alone, and none is signed (`protection::PROTECTION_HEADER` notes what it asks for).

use anyhow::{Result, bail};

use crate::protection::{Keys, Protection};

/// The entity as it goes out: as it is when nothing is asked (or a draft asks only to be
/// signed); else signed and/or encrypted with `keys`' OpenPGP key when `sender` is one of
/// its addresses. Fails with `NoKey` without a key for `sender`, and with `MissingKeys`
/// when a recipient has none in the book.
pub(crate) fn seal(
    entity: Vec<u8>,
    protection: Protection,
    keys: &Keys,
    sender: &str,
    recipients: &[String],
    draft: bool,
) -> Result<Vec<u8>> {
    if !protection.any() || (draft && !protection.encrypt) {
        return Ok(entity);
    }
    let _ = (keys, sender, recipients);
    bail!("Signing and encrypting with OpenPGP is not available yet.")
}
