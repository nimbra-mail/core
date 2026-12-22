//! Reading, on rPGP (owned by agent R): signatures checked, messages decrypted. One of
//! the three files that use `pgp`.
//!
//! - A signature is `Good` only when a key given names itself as its issuer (fingerprint,
//!   else key id) and the signature holds for it; `Bad` when such a key is given and it
//!   does not hold; `UnknownKey` when none of the keys given is its issuer. One over SHA-1,
//!   MD5 or RIPEMD-160 is `Weak` before any key is tried (RFC 9580 forbids them for new
//!   data signatures; SHA-1 collisions are practical), as is one that is no data signature
//!   (binary or text) at all.
//! - A message is decrypted only in an integrity-protected container: SEIPD v1 (with its
//!   MDC, which rPGP checks over the whole message before releasing any plaintext), SEIPD
//!   v2 (AEAD) and GnuPG's OCB packet (tag 20, LibrePGP: rPGP decrypts it, authenticated
//!   chunk by chunk). The old Symmetrically Encrypted Data packet (tag 9, no integrity
//!   check) is refused before its session key is even looked for (`Integrity`).
//! - The plaintext is read in full, to `MAX_PLAINTEXT_BYTES`, and handed back only once
//!   every integrity check (the MDC, every AEAD chunk tag and the final one) has passed: a
//!   failure anywhere returns no plaintext at all.
//! - Nothing from a message (or a key) panics here: every size is capped, every parse error
//!   is an outcome.
//!
//! Revocation and expiry of the keys given are not judged here: the keys come from the
//! book (agent K) or from the message itself (attached keys), and their binding signatures
//! are checked when they are read.

use std::io::Read;

use anyhow::Result;
use pgp::composed::{
    CleartextSignedMessage, DecryptionOptions, Deserializable, DetachedSignature, Edata, Message,
    SignedPublicKey, SignedPublicSubKey, TheRing,
};
use pgp::crypto::hash::HashAlgorithm;
use pgp::packet::{self, SignatureType};
use pgp::types::{KeyDetails, Password};

use super::{Fingerprint, KeyInfo, MAX_KEY_BYTES, PublicKey, SecretKey};

/// The most bytes a decrypted message may have: larger than any mail a provider takes.
pub(crate) const MAX_PLAINTEXT_BYTES: usize = 64 * 1024 * 1024;

/// The most bytes of ciphertext read: the plaintext's cap and room for its packets.
pub(crate) const MAX_CIPHERTEXT_BYTES: usize = MAX_PLAINTEXT_BYTES + 1024 * 1024;

/// The most signatures looked at in one detached signature or cleartext message.
const MAX_SIGNATURES: usize = 16;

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
/// packet in it; none when it is not a signature at all.
pub(crate) fn verify_detached(
    content: &[u8],
    signature: &[u8],
    keys: &[PublicKey],
) -> Vec<Checked> {
    if signature.len() > MAX_KEY_BYTES {
        return Vec::new();
    }
    let Ok((signatures, _)) = DetachedSignature::from_reader_many(signature) else {
        return Vec::new();
    };
    let signatures: Vec<DetachedSignature> = match signatures
        .take(MAX_SIGNATURES + 1)
        .collect::<pgp::errors::Result<Vec<_>>>()
    {
        Ok(signatures) if signatures.len() <= MAX_SIGNATURES => signatures,
        _ => return Vec::new(),
    };
    signatures
        .iter()
        .map(|detached| {
            check(&detached.signature, keys, |component| {
                component.holds_over(&detached.signature, content)
            })
        })
        .collect()
}

/// Decrypts an OpenPGP message (armored or binary) with `secret`, checking any signatures
/// inside against `keys`. Plaintext only with a valid MDC or AEAD tag.
pub(crate) fn decrypt(
    ciphertext: &[u8],
    secret: &SecretKey,
    keys: &[PublicKey],
) -> Result<Decrypted, NotDecrypted> {
    if ciphertext.len() > MAX_CIPHERTEXT_BYTES {
        return Err(NotDecrypted::Malformed);
    }
    let message = if is_armored(ciphertext) {
        Message::from_armor(ciphertext).map(|(message, _)| message)
    } else {
        Message::from_bytes(ciphertext)
    }
    .map_err(|_| NotDecrypted::Malformed)?;
    match &message {
        Message::Encrypted {
            edata: Edata::SymEncryptedData { .. },
            ..
        } => return Err(NotDecrypted::Integrity),
        Message::Encrypted { .. } => {}
        _ => return Err(NotDecrypted::Malformed),
    }
    let password = Password::empty();
    let ring = TheRing {
        secret_keys: vec![&secret.0],
        key_passwords: vec![&password],
        // GnuPG's OCB packet is authenticated encryption, as SEIPD v2 is; the
        // unprotected SED packet (`enable_legacy`) stays refused.
        decrypt_options: DecryptionOptions::new().enable_gnupg_aead(),
        ..TheRing::default()
    };
    let mut message = match message.decrypt_the_ring(ring, true) {
        Ok((message, _)) => message,
        Err(pgp::errors::Error::MissingKey) => return Err(NotDecrypted::NotForKey),
        Err(_) => return Err(NotDecrypted::Integrity),
    };
    // Compressed, then signed (or the other way round): at most a few such wrappers.
    for _ in 0..4 {
        if !message.is_compressed() {
            break;
        }
        message = message.decompress().map_err(|_| NotDecrypted::Malformed)?;
    }
    if message.is_compressed() || message.is_encrypted() {
        // Compressed past reason, or encrypted again inside: not opened.
        return Err(NotDecrypted::Malformed);
    }
    let mut plaintext = Vec::new();
    // An integrity failure surfaces as a read error (the MDC is checked before the first
    // byte; each AEAD chunk as it is reached and the last tag at the end).
    (&mut message)
        .take(MAX_PLAINTEXT_BYTES as u64 + 1)
        .read_to_end(&mut plaintext)
        .map_err(|_| NotDecrypted::Integrity)?;
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err(NotDecrypted::Malformed);
    }
    let signatures = match &message {
        Message::Signed { reader, .. } => {
            let count = reader.num_signatures().unwrap_or(0).min(MAX_SIGNATURES);
            (0..count)
                .filter_map(|index| {
                    let signature = reader.signature(index).ok().flatten()?;
                    Some(check(signature, keys, |component| {
                        component.holds_in(&message, index)
                    }))
                })
                .collect()
        }
        _ => Vec::new(),
    };
    Ok(Decrypted {
        plaintext,
        signatures,
    })
}

/// Checks a cleartext-signed text (`-----BEGIN PGP SIGNED MESSAGE-----`) against `keys`:
/// the text it signs (dash-escaping undone, CRLF line breaks), and its signatures.
pub(crate) fn verify_cleartext(
    armored: &[u8],
    keys: &[PublicKey],
) -> Result<(String, Vec<Checked>)> {
    anyhow::ensure!(
        armored.len() <= MAX_PLAINTEXT_BYTES,
        "too large a signed text"
    );
    let (message, _) = CleartextSignedMessage::from_armor(armored)
        .map_err(|_| anyhow::anyhow!("not a cleartext-signed message"))?;
    let text = message.signed_text();
    anyhow::ensure!(
        !message.signatures().is_empty() && message.signatures().len() <= MAX_SIGNATURES,
        "no signature, or too many"
    );
    let checked = message
        .signatures()
        .iter()
        .map(|signature| {
            check(signature, keys, |component| {
                component.holds_over(signature, text.as_bytes())
            })
        })
        .collect();
    Ok((text, checked))
}

/// Whether `bytes` start (after blank space) with ASCII armor.
fn is_armored(bytes: &[u8]) -> bool {
    bytes.trim_ascii_start().starts_with(b"-----BEGIN PGP ")
}

/// A key a signature may have been made with: a primary key or one of its subkeys.
enum Component<'a> {
    Primary(&'a packet::PublicKey),
    Subkey(&'a SignedPublicSubKey),
}

impl Component<'_> {
    fn fingerprint(&self) -> pgp::types::Fingerprint {
        match self {
            Component::Primary(key) => key.fingerprint(),
            Component::Subkey(key) => key.fingerprint(),
        }
    }

    fn key_id(&self) -> pgp::types::KeyId {
        match self {
            Component::Primary(key) => key.legacy_key_id(),
            Component::Subkey(key) => key.legacy_key_id(),
        }
    }

    /// Whether `signature` holds over `data` for this key.
    fn holds_over(&self, signature: &packet::Signature, data: &[u8]) -> bool {
        match self {
            Component::Primary(key) => signature.verify(*key, data).is_ok(),
            Component::Subkey(key) => signature.verify(*key, data).is_ok(),
        }
    }

    /// Whether the `index`th signature of `message` (read to its end) holds for this key.
    fn holds_in(&self, message: &Message<'_>, index: usize) -> bool {
        match self {
            Component::Primary(key) => message.verify_nested_explicit(index, *key).is_ok(),
            Component::Subkey(key) => message.verify_nested_explicit(index, *key).is_ok(),
        }
    }
}

fn components(key: &SignedPublicKey) -> impl Iterator<Item = Component<'_>> {
    std::iter::once(Component::Primary(&key.primary_key))
        .chain(key.public_subkeys.iter().map(Component::Subkey))
}

/// One signature checked against `keys` by `holds`, which tries one key on it.
fn check(
    signature: &packet::Signature,
    keys: &[PublicKey],
    holds: impl Fn(&Component<'_>) -> bool,
) -> Checked {
    let fingerprints = signature.issuer_fingerprint();
    let key_ids = signature.issuer_key_id();
    let issuer = fingerprints
        .first()
        .map(|fingerprint| Fingerprint::from_bytes(fingerprint.as_bytes()))
        .or_else(|| {
            key_ids
                .first()
                .map(|id| Fingerprint::from_bytes(id.as_ref()))
        });
    let weak = match signature.hash_alg() {
        Some(HashAlgorithm::Md5 | HashAlgorithm::Sha1 | HashAlgorithm::Ripemd160) | None => true,
        Some(_) => !matches!(
            signature.typ(),
            Some(SignatureType::Binary | SignatureType::Text)
        ),
    };
    if weak {
        return Checked {
            issuer,
            outcome: Outcome::Weak,
        };
    }
    let names_none = fingerprints.is_empty() && key_ids.is_empty();
    let mut named = false;
    for key in keys {
        for component in components(&key.0) {
            let is_issuer = names_none
                || fingerprints
                    .iter()
                    .any(|fingerprint| **fingerprint == component.fingerprint())
                || key_ids.iter().any(|id| **id == component.key_id());
            if !is_issuer {
                continue;
            }
            named = true;
            if holds(&component) {
                return Checked {
                    issuer,
                    outcome: Outcome::Good(info_of(&key.0)),
                };
            }
        }
    }
    Checked {
        issuer,
        outcome: if named && !names_none {
            Outcome::Bad
        } else {
            Outcome::UnknownKey
        },
    }
}

/// Every public key in `bytes` (armored or binary, one or many, at most `MAX_KEY_BYTES`)
/// whose binding signatures hold: the keys a message carries (`application/pgp-keys`),
/// to check its own signature with. Never added to the book here.
pub(crate) fn attached_keys(bytes: &[u8]) -> Vec<PublicKey> {
    if bytes.len() > MAX_KEY_BYTES {
        return Vec::new();
    }
    let Ok((keys, _)) = SignedPublicKey::from_reader_many(bytes) else {
        return Vec::new();
    };
    keys.take(MAX_SIGNATURES)
        .filter_map(|key| key.ok())
        .filter(|key| key.verify_bindings().is_ok())
        .map(PublicKey)
        .collect()
}

/// What reading shows of `key` (`info_of`).
pub(crate) fn key_info(key: &PublicKey) -> KeyInfo {
    info_of(&key.0)
}

/// What the user is shown of a key that made a signature. Agent K's
/// `engine_keys::public_info` says more (expiry, capabilities); this is what reading needs,
/// and the two are merged when both are in.
pub(crate) fn info_of(key: &SignedPublicKey) -> KeyInfo {
    let user_ids: Vec<String> = key
        .details
        .users
        .iter()
        .map(|user| String::from_utf8_lossy(user.id.id()).trim().to_string())
        .collect();
    let mut addresses: Vec<String> = Vec::new();
    for address in user_ids.iter().filter_map(|id| address_of(id)) {
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    let created_ms = std::time::SystemTime::from(key.primary_key.created_at())
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    KeyInfo {
        fingerprint: Fingerprint::from_bytes(key.fingerprint().as_bytes()),
        user_ids,
        addresses,
        created_ms,
        expires_ms: None,
        algorithm: format!("{:?}", key.primary_key.algorithm()),
        can_sign: true,
        can_encrypt: !key.public_subkeys.is_empty(),
        has_secret: false,
    }
}

/// The address in a User ID ("Ana <ana@example.com>", or a bare address), lowercase.
fn address_of(user_id: &str) -> Option<String> {
    let address = match (user_id.rfind('<'), user_id.rfind('>')) {
        (Some(open), Some(close)) if open < close => &user_id[open + 1..close],
        _ => user_id,
    }
    .trim();
    let (local, domain) = address.split_once('@')?;
    (!local.is_empty()
        && !domain.is_empty()
        && !address.contains(char::is_whitespace)
        && !domain.contains('@'))
    .then(|| address.to_lowercase())
}

/// Keys read straight from the fixtures (tests), without agent K's import.
#[cfg(test)]
pub(super) mod testing {
    use pgp::composed::{
        ArmorOptions, Deserializable, EncryptionCaps, KeyType, MessageBuilder,
        SecretKeyParamsBuilder, SignedPublicKey, SignedSecretKey, SubkeyParamsBuilder,
    };
    use pgp::crypto::ecc_curve::ECCCurve;
    use pgp::crypto::hash::HashAlgorithm;
    use pgp::crypto::sym::SymmetricKeyAlgorithm;
    use pgp::types::Password;

    use super::super::{PublicKey, SecretKey};

    pub(in super::super) fn public(bytes: &[u8]) -> PublicKey {
        let (key, _) = SignedPublicKey::from_reader_single(bytes).expect("a public key");
        key.verify_bindings().expect("its bindings");
        PublicKey(key)
    }

    pub(in super::super) fn secret(bytes: &[u8], passphrase: Option<&str>) -> SecretKey {
        let (mut key, _) = SignedSecretKey::from_reader_single(bytes).expect("a secret key");
        if let Some(passphrase) = passphrase {
            let password = Password::from(passphrase);
            key.primary_key
                .remove_password(&password)
                .expect("the passphrase");
            for subkey in &mut key.secret_subkeys {
                subkey
                    .key
                    .remove_password(&password)
                    .expect("the passphrase");
            }
        }
        SecretKey(key)
    }

    /// A new v4 Ed25519 key with a Cv25519 subkey for `user_id`.
    pub(in super::super) fn generate(user_id: &str) -> SecretKey {
        let mut rng = rand::rng();
        let subkey = SubkeyParamsBuilder::default()
            .key_type(KeyType::ECDH(ECCCurve::Curve25519Legacy))
            .can_encrypt(EncryptionCaps::All)
            .build()
            .expect("subkey params");
        let key = SecretKeyParamsBuilder::default()
            .key_type(KeyType::Ed25519Legacy)
            .can_certify(true)
            .can_sign(true)
            .can_encrypt(EncryptionCaps::None)
            .primary_user_id(user_id.into())
            .subkeys(vec![subkey])
            .build()
            .expect("key params")
            .generate(&mut rng)
            .expect("a key");
        SecretKey(key)
    }

    /// A public key, armored.
    pub(in super::super) fn armored(key: &PublicKey) -> String {
        key.0
            .to_armored_string(ArmorOptions::default())
            .expect("armor")
    }

    /// A detached signature by `secret` over `data` with `hash` ("sha256", "sha1"), armored.
    pub(in super::super) fn sign(secret: &SecretKey, data: &[u8], hash: &str) -> String {
        let hash = match hash {
            "sha1" => HashAlgorithm::Sha1,
            _ => HashAlgorithm::Sha256,
        };
        pgp::composed::DetachedSignature::sign_binary_data(
            &mut rand::rng(),
            &secret.0.primary_key,
            &Password::empty(),
            hash,
            data,
        )
        .expect("a signature")
        .to_armored_string(ArmorOptions::default())
        .expect("armor")
    }

    /// `data` encrypted to `to` (SEIPD v2 when `v2`, else v1), signed by `signer` if given.
    pub(in super::super) fn encrypt(
        data: &[u8],
        to: &PublicKey,
        signer: Option<&SecretKey>,
        v2: bool,
    ) -> String {
        let mut rng = rand::rng();
        let subkey = to.0.public_subkeys.first().expect("an encryption subkey");
        if v2 {
            let mut builder = MessageBuilder::from_bytes("", data.to_vec()).seipd_v2(
                &mut rng,
                SymmetricKeyAlgorithm::AES256,
                pgp::crypto::aead::AeadAlgorithm::Ocb,
                pgp::crypto::aead::ChunkSize::default(),
            );
            builder
                .encrypt_to_key(&mut rng, subkey)
                .expect("encrypted to");
            if let Some(signer) = signer {
                builder.sign(
                    &signer.0.primary_key,
                    Password::empty(),
                    HashAlgorithm::Sha256,
                );
            }
            builder
                .to_armored_string(&mut rng, ArmorOptions::default())
                .expect("armor")
        } else {
            let mut builder = MessageBuilder::from_bytes("", data.to_vec())
                .seipd_v1(&mut rng, SymmetricKeyAlgorithm::AES256);
            builder
                .encrypt_to_key(&mut rng, subkey)
                .expect("encrypted to");
            if let Some(signer) = signer {
                builder.sign(
                    &signer.0.primary_key,
                    Password::empty(),
                    HashAlgorithm::Sha256,
                );
            }
            builder
                .to_armored_string(&mut rng, ArmorOptions::default())
                .expect("armor")
        }
    }
}
