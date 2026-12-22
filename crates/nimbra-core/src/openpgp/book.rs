//! Other people's public keys (owned by agent K), by address, kept in an app-wide
//! encrypted store (`Store::open_shared("openpgp")`), so every account's mail adds to it
//! and can use it. Each key keeps where it came from (`KeyOrigin`), how far it is trusted
//! (`Trust`), and when it was first and last seen. Nothing is learned from a signature
//! alone: keys come from the user, Autocrypt (accounts with a key only), WKD, a key server
//! on request, or a key attached to a message that the user adds.
//!
//! Trust, per key:
//! - A key the user imports (or their own) is `Verified`; any other is trusted on first use
//!   (`Unverified`).
//! - A different key for an address whose key the user verified or already encrypted to
//!   comes in `Changed`: kept beside the old one, never used to encrypt, until the user
//!   verifies it (`mark_verified`) or removes one of them. An expired or revoked old key
//!   does not hold a new one back.
//! - Among unpinned Autocrypt keys the newest header wins; an older one is ignored.
//!
//! Which key mail to an address is encrypted to: of its usable keys that are not
//! `Changed`, a verified one first, then one already encrypted to, then the newest.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use anyhow::{Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use super::engine_keys;
use super::{Fingerprint, ImportError, KeyInfo, KeyOrigin, MissingKeys, PublicKey, Trust};
use crate::store::Store;

const RECORD: &str = "keys";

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

/// Every key, by fingerprint (uppercase hex).
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    keys: BTreeMap<String, Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    /// The key in binary, cleaned (`engine_keys::parse_public`), base64.
    key: String,
    /// Its addresses when it was kept, lowercase: to find it by.
    addresses: Vec<String>,
    origin: KeyOrigin,
    trust: Trust,
    first_seen_ms: i64,
    last_seen_ms: i64,
    /// The date of the newest Autocrypt header that brought it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    autocrypt_ms: Option<i64>,
    /// When the user verified (or imported) it: the latest word wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified_ms: Option<i64>,
    /// Mail was encrypted to it: from then on a different key for its addresses is a
    /// change, not a first use.
    #[serde(default)]
    encrypted_to: bool,
}

impl Entry {
    fn key(&self) -> Option<PublicKey> {
        engine_keys::from_binary(&STANDARD.decode(&self.key).ok()?)
    }

    fn known(&self) -> Option<KnownKey> {
        Some(KnownKey {
            info: engine_keys::public_info(&self.key()?),
            origin: self.origin,
            trust: self.trust,
            first_seen_ms: self.first_seen_ms,
            last_seen_ms: self.last_seen_ms,
        })
    }

    /// The user stands by it: a different key for its addresses is a change.
    fn pinned(&self) -> bool {
        self.trust == Trust::Verified || self.encrypted_to
    }

    /// Which of two candidates wins for an address (`known` is this entry's): a verified
    /// one, the one verified last; else one encrypted to, then the newest seen; then the
    /// newest made.
    fn rank(&self, known: &KnownKey) -> (bool, bool, i64, i64) {
        let verified = self.trust == Trust::Verified;
        let when = if verified {
            self.verified_ms.unwrap_or(self.first_seen_ms)
        } else {
            self.autocrypt_ms.unwrap_or(self.first_seen_ms)
        };
        (
            verified,
            !verified && self.encrypted_to,
            when,
            known.info.created_ms,
        )
    }
}

/// The app-wide store the book is kept in, opened once a run (`store`, `read_store`).
static STORE: OnceLock<Option<Store>> = OnceLock::new();

/// The store, made if it was not: for writing.
fn store() -> Option<&'static Store> {
    STORE
        .get_or_init(|| {
            #[cfg(test)]
            return Some(Store::temp());
            #[cfg(not(test))]
            Store::open_shared("openpgp").ok()
        })
        .as_ref()
}

/// The store, only if it was made: reading never makes it (no folder, no keychain item for
/// someone who never had a key), and until it is made each read costs a look at its folder.
fn read_store() -> Option<&'static Store> {
    if let Some(opened) = STORE.get() {
        return opened.as_ref();
    }
    #[cfg(test)]
    return None;
    #[cfg(not(test))]
    {
        let made = Store::open_shared_if_made("openpgp").ok().flatten()?;
        STORE.get_or_init(|| Some(made)).as_ref()
    }
}

fn load() -> Book {
    store()
        .and_then(|store| store.load(RECORD))
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// How strongly an origin speaks for a key: a key seen again keeps the strongest.
fn weight(origin: KeyOrigin) -> u8 {
    match origin {
        KeyOrigin::Imported => 4,
        KeyOrigin::Manual | KeyOrigin::Attached => 3,
        KeyOrigin::Keyserver | KeyOrigin::Wkd => 2,
        KeyOrigin::Autocrypt => 1,
    }
}

/// Adds every public key in `bytes` (one or many, armored or binary) as from `origin`;
/// `Imported` ones are `Verified`, others trusted on first use, and a different key for an
/// address that had a verified one is `Changed`, not swapped in. Blocking (disk).
pub fn add(bytes: &[u8], origin: KeyOrigin) -> Result<Vec<KeyInfo>, ImportError> {
    let keys = engine_keys::parse_public(bytes)?;
    let store = store().ok_or(ImportError::Keychain)?;
    let mut added = Vec::new();
    store
        .update(RECORD, |book: &mut Book| {
            for key in &keys {
                if let Some(info) = keep(book, key, origin, None, now_ms()) {
                    added.push(info);
                }
            }
        })
        .map_err(|_| ImportError::Keychain)?;
    if added.is_empty() {
        return Err(ImportError::Unusable);
    }
    Ok(added)
}

/// Keeps the account's own public key, `Verified` (`identity`).
pub(super) fn learn_own(key: &PublicKey) {
    if let Some(store) = store() {
        let _ = store.update(RECORD, |book: &mut Book| {
            keep(book, key, KeyOrigin::Imported, None, now_ms());
        });
    }
}

/// Keeps a key an Autocrypt header from `address`, dated `date_ms`, brought (`autocrypt`),
/// unless that address has a newer one from Autocrypt. Blocking (disk).
pub(super) fn learn_autocrypt(key: &PublicKey, address: &str, date_ms: i64) {
    let address = address.trim().to_lowercase();
    if !engine_keys::public_info(key).is_for(&address) {
        return;
    }
    if let Some(store) = store() {
        let _ = store.update(RECORD, |book: &mut Book| {
            let fingerprint = key.fingerprint().hex();
            let newer = book.keys.iter().any(|(kept, entry)| {
                *kept != fingerprint
                    && entry.addresses.contains(&address)
                    && entry.autocrypt_ms.is_some_and(|at| at > date_ms)
                    && !entry.pinned()
            });
            if !newer {
                keep(book, key, KeyOrigin::Autocrypt, Some(date_ms), now_ms());
            }
        });
    }
}

/// Keeps `key` in `book` as from `origin`, following the trust rules (module docs); what
/// the user is shown of it, `None` when it was not kept (no address, or nothing it can do).
fn keep(
    book: &mut Book,
    key: &PublicKey,
    origin: KeyOrigin,
    autocrypt_ms: Option<i64>,
    now: i64,
) -> Option<KeyInfo> {
    let fingerprint = key.fingerprint().hex();
    if let Some(entry) = book.keys.get_mut(&fingerprint) {
        let merged = entry
            .key()
            .map(|kept| engine_keys::merge(&kept, key))
            .unwrap_or_else(|| key.clone());
        let bytes = engine_keys::to_binary(&merged).ok()?;
        let info = engine_keys::public_info(&merged);
        entry.key = STANDARD.encode(bytes);
        if !info.addresses.is_empty() {
            entry.addresses = info.addresses.clone();
        }
        entry.last_seen_ms = entry.last_seen_ms.max(now);
        if weight(origin) > weight(entry.origin) {
            entry.origin = origin;
        }
        if origin == KeyOrigin::Imported {
            entry.trust = Trust::Verified;
            entry.verified_ms = Some(now);
        }
        if let Some(date) = autocrypt_ms {
            entry.autocrypt_ms = Some(entry.autocrypt_ms.map_or(date, |kept| kept.max(date)));
        }
        return Some(info);
    }
    let info = engine_keys::public_info(key);
    if info.addresses.is_empty() || !(info.can_sign || info.can_encrypt) {
        return None;
    }
    let held_back = book.keys.values().any(|entry| {
        entry.pinned()
            && entry.addresses.iter().any(|a| info.addresses.contains(a))
            && entry
                .known()
                .is_some_and(|known| known.info.can_encrypt || known.info.can_sign)
    });
    let trust = match origin {
        KeyOrigin::Imported => Trust::Verified,
        _ if held_back => Trust::Changed,
        _ => Trust::Unverified,
    };
    book.keys.insert(
        fingerprint,
        Entry {
            key: STANDARD.encode(engine_keys::to_binary(key).ok()?),
            addresses: info.addresses.clone(),
            origin,
            trust,
            first_seen_ms: now,
            last_seen_ms: now,
            autocrypt_ms,
            verified_ms: (trust == Trust::Verified).then_some(now),
            encrypted_to: false,
        },
    );
    Some(info)
}

/// The fingerprint of the key mail to `address` is encrypted to (module docs), with
/// `changed` keys allowed when no other can.
fn chosen(book: &Book, address: &str, changed: bool) -> Option<String> {
    book.keys
        .iter()
        .filter(|(_, entry)| entry.addresses.iter().any(|a| a == address))
        .filter(|(_, entry)| changed || entry.trust != Trust::Changed)
        .filter_map(|(fingerprint, entry)| Some((fingerprint, entry, entry.known()?)))
        .filter(|(_, _, known)| known.info.can_encrypt)
        .max_by_key(|(_, entry, known)| entry.rank(known))
        .map(|(fingerprint, _, _)| fingerprint.clone())
}

/// The key mail to `address` is encrypted to, if the book has one; else a `Changed` one
/// waiting for the user's word, to show. Blocking (disk).
pub fn get(address: &str) -> Option<KnownKey> {
    let address = address.trim().to_lowercase();
    let book = load();
    let fingerprint = chosen(&book, &address, false).or_else(|| chosen(&book, &address, true))?;
    book.keys.get(&fingerprint)?.known()
}

/// Every key in the book. Blocking (disk).
pub fn list() -> Vec<KnownKey> {
    let mut keys: Vec<KnownKey> = load().keys.values().filter_map(Entry::known).collect();
    keys.sort_by(|a, b| {
        (a.info.addresses.first(), a.first_seen_ms)
            .cmp(&(b.info.addresses.first(), b.first_seen_ms))
    });
    keys
}

/// Takes the key with this fingerprint out of the book. Blocking (disk).
pub fn remove(fingerprint: &Fingerprint) {
    if let Some(store) = store() {
        let _ = store.update(RECORD, |book: &mut Book| {
            book.keys.remove(&fingerprint.hex());
        });
    }
}

/// The user compared this key's fingerprint: it is `Verified` for its addresses.
/// Blocking (disk).
pub fn mark_verified(fingerprint: &Fingerprint) -> Result<()> {
    let Some(store) = store() else {
        bail!("The key book is not available.");
    };
    let mut found = false;
    store.update(RECORD, |book: &mut Book| {
        if let Some(entry) = book.keys.get_mut(&fingerprint.hex()) {
            entry.trust = Trust::Verified;
            entry.verified_ms = Some(now_ms());
            found = true;
        }
    })?;
    if !found {
        bail!("This key is not in the key book.");
    }
    Ok(())
}

/// Which of `addresses` mail cannot be encrypted to yet: the book has no usable key for
/// them. Blocking (disk).
pub fn missing_keys(addresses: &[String]) -> Vec<String> {
    let book = load();
    addresses
        .iter()
        .map(|address| address.trim().to_lowercase())
        .filter(|address| chosen(&book, address, false).is_none())
        .collect()
}

/// The key to encrypt to for each of `addresses` (`seal`), or which have none. The keys
/// chosen count as encrypted to from now on.
pub(crate) fn keys_for(addresses: &[String]) -> Result<Vec<PublicKey>, MissingKeys> {
    let book = load();
    let mut chosen_keys = Vec::new();
    let mut missing = Vec::new();
    for address in addresses {
        let address = address.trim().to_lowercase();
        match chosen(&book, &address, false)
            .and_then(|fingerprint| Some((book.keys.get(&fingerprint)?.key()?, fingerprint)))
        {
            Some(found) => chosen_keys.push(found),
            None => missing.push(address),
        }
    }
    if !missing.is_empty() {
        return Err(MissingKeys(missing));
    }
    let used: Vec<&String> = chosen_keys
        .iter()
        .map(|(_, fingerprint)| fingerprint)
        .filter(|fingerprint| book.keys.get(*fingerprint).is_some_and(|e| !e.encrypted_to))
        .collect();
    if !used.is_empty()
        && let Some(store) = store()
    {
        let _ = store.update(RECORD, |book: &mut Book| {
            for fingerprint in &used {
                if let Some(entry) = book.keys.get_mut(*fingerprint) {
                    entry.encrypted_to = true;
                }
            }
        });
    }
    Ok(chosen_keys.into_iter().map(|(key, _)| key).collect())
}

/// The book as reading a message sees it: read once (`snapshot`), asked many times, its keys
/// parsed only when asked for.
pub(crate) struct Snapshot(Book);

/// The book as it is now, without making it (`read_store`): no book is an empty one.
/// Blocking (disk, and the keychain the first time).
pub(crate) fn snapshot() -> Snapshot {
    Snapshot(
        read_store()
            .and_then(|store| store.load(RECORD))
            .unwrap_or_default(),
    )
}

impl Snapshot {
    /// Every key it has for `address`, to check its signatures with (`open`).
    pub(crate) fn keys_of(&self, address: &str) -> Vec<PublicKey> {
        let address = address.trim().to_lowercase();
        if address.is_empty() {
            return Vec::new();
        }
        self.0
            .keys
            .values()
            .filter(|entry| entry.addresses.contains(&address))
            .filter_map(Entry::key)
            .collect()
    }

    /// How far the key with this fingerprint is trusted, if it has it.
    pub(crate) fn trust(&self, fingerprint: &Fingerprint) -> Option<Trust> {
        self.0.keys.get(&fingerprint.hex()).map(|entry| entry.trust)
    }

    /// Its keys whose fingerprint is `issuer`, or ends with it when it is a key id (eight
    /// bytes): a signer it has under another address than the sender's.
    pub(crate) fn issuer_keys(&self, issuer: &Fingerprint) -> Vec<PublicKey> {
        let issuer = issuer.hex();
        if issuer.is_empty() {
            return Vec::new();
        }
        self.0
            .keys
            .iter()
            .filter(|(fingerprint, _)| {
                **fingerprint == issuer || (issuer.len() == 16 && fingerprint.ends_with(&issuer))
            })
            .filter_map(|(_, entry)| entry.key())
            .collect()
    }

    /// A book holding these keys, as trusted (tests).
    #[cfg(test)]
    pub(crate) fn holding(keys: &[(PublicKey, Trust)]) -> Self {
        let mut book = Book::default();
        for (key, trust) in keys {
            let Ok(bytes) = engine_keys::to_binary(key) else {
                continue;
            };
            book.keys.insert(
                key.fingerprint().hex(),
                Entry {
                    key: STANDARD.encode(bytes),
                    addresses: engine_keys::public_info(key).addresses,
                    origin: KeyOrigin::Imported,
                    trust: *trust,
                    first_seen_ms: 0,
                    last_seen_ms: 0,
                    autocrypt_ms: None,
                    verified_ms: None,
                    encrypted_to: false,
                },
            );
        }
        Snapshot(book)
    }
}
