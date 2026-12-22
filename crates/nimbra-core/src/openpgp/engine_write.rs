//! Writing, on rPGP (owned by agent W): detached signatures and encrypted messages. One of
//! the three files that use `pgp`.

use anyhow::Result;

use super::{PublicKey, SecretKey};

/// A detached signature, armored, and the hash it used as PGP/MIME's `micalg` names it
/// (`pgp-sha256`, `pgp-sha512`).
pub(crate) struct Detached {
    pub armored: String,
    pub micalg: String,
}

/// Signs `data` (the entity exactly as it goes out, CRLF) with `secret`'s signing key, a
/// binary signature with its preferred hash, never SHA-1.
pub(crate) fn sign_detached(data: &[u8], secret: &SecretKey) -> Result<Detached> {
    let _ = (data, secret);
    todo!("agent W: DetachedSignature::sign_binary_data, to_armored_string")
}

/// Encrypts `data` to every one of `recipients`' encryption keys (the sender's own
/// included by the caller), signed inside by `signer` when given: SEIPDv1 (AES-256) unless
/// every recipient key advertises SEIPDv2. Armored.
pub(crate) fn encrypt(
    data: &[u8],
    recipients: &[PublicKey],
    signer: Option<&SecretKey>,
) -> Result<String> {
    let _ = (data, recipients, signer);
    todo!(
        "agent W: MessageBuilder::from_bytes, seipd_v1 / seipd_v2, encrypt_to_key, sign, to_armored_string"
    )
}
