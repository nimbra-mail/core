//! Other people's public keys (owned by agent K), by address, kept in an app-wide
//! encrypted store (`Store::open_shared("openpgp")`), so every account's mail adds to it
//! and can use it. Each key keeps where it came from (`KeyOrigin`), how far it is trusted
//! (`Trust`), and when it was first and last seen. Nothing is learned from a signature
//! alone: keys come from the user, Autocrypt (accounts with a key only), WKD, a key server
//! on request, or a key attached to a message that the user adds.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{Fingerprint, ImportError, KeyInfo, KeyOrigin, MissingKeys, PublicKey, Trust};

/// A public key in the book, as the user is shown it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownKey {
    pub info: KeyInfo,
    pub origin: KeyOrigin,
    pub trust: Trust,
    /// When it was first and last seen, in milliseconds since the epoch.
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
}

/// Adds every public key in `bytes` (one or many, armored or binary) as from `origin`;
/// `Imported` ones are `Verified`, others trusted on first use, and a different key for an
/// address that had a verified one is `Changed`, not swapped in. Blocking (disk).
pub fn add(bytes: &[u8], origin: KeyOrigin) -> Result<Vec<KeyInfo>, ImportError> {
    let _ = (bytes, origin);
    todo!("agent K: engine_keys::parse_public, store")
}

/// The key mail to `address` is encrypted to, if the book has one. Blocking (disk).
pub fn get(address: &str) -> Option<KnownKey> {
    let _ = address;
    todo!("agent K: store")
}

/// Every key in the book. Blocking (disk).
pub fn list() -> Vec<KnownKey> {
    todo!("agent K: store")
}

/// Takes the key with this fingerprint out of the book. Blocking (disk).
pub fn remove(fingerprint: &Fingerprint) {
    let _ = fingerprint;
    todo!("agent K: store")
}

/// The user compared this key's fingerprint: it is `Verified` for its addresses.
/// Blocking (disk).
pub fn mark_verified(fingerprint: &Fingerprint) -> Result<()> {
    let _ = fingerprint;
    todo!("agent K: store")
}

/// Which of `addresses` mail cannot be encrypted to yet: the book has no usable key for
/// them. Blocking (disk).
pub fn missing_keys(addresses: &[String]) -> Vec<String> {
    let _ = addresses;
    todo!("agent K: keys_for")
}

/// The key to encrypt to for each of `addresses` (`seal`), or which have none.
pub(crate) fn keys_for(addresses: &[String]) -> Result<Vec<PublicKey>, MissingKeys> {
    let _ = addresses;
    todo!("agent K: store, engine_keys::parse_public")
}

/// Every key the book has for `address`, to check its signatures with (`open`).
pub(crate) fn keys_of(address: &str) -> Vec<PublicKey> {
    let _ = address;
    todo!("agent K: store, engine_keys::parse_public")
}
