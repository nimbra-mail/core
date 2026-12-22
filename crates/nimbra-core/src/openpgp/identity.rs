//! The account's own secret key (owned by agent K), one an account: imported (armored or
//! binary, its passphrase asked once and taken off) or generated, and kept in the system
//! keychain, armored and unlocked (service `nimbra`, user `openpgp-{account}`). The file
//! and the passphrase are never kept. Read once a run, then held in memory.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::Result;

use super::{ImportError, KeyInfo, SecretKey};

const KEYCHAIN_SERVICE: &str = "nimbra";

/// Imports `bytes` (armored or binary, at most `MAX_KEY_BYTES`) as `account`'s secret key,
/// in place of any it had, once it is checked: it is a secret key, unlocks with
/// `passphrase` when it has one (`NeedsPassphrase` when none was given), has a User ID for
/// one of `addresses`, and can sign or be encrypted to. Its public half goes in the book
/// as `Verified`. Blocking (keychain).
pub fn import(
    account: &str,
    addresses: &[&str],
    bytes: &[u8],
    passphrase: Option<&str>,
) -> Result<KeyInfo, ImportError> {
    let _ = (account, addresses, bytes, passphrase);
    todo!("agent K: engine_keys::parse_secret, checks, keychain, book")
}

/// Makes a new key for `name <address>` as `account`'s (`engine_keys::generate`), in place
/// of any it had. Blocking (keychain).
pub fn generate(account: &str, name: &str, address: &str) -> Result<KeyInfo> {
    let _ = (account, name, address);
    todo!("agent K: engine_keys::generate, keychain, book")
}

/// `account`'s key, as the user is shown it, if it has one on this device. Blocking: may
/// wait on the keychain the first time.
pub fn info(account: &str) -> Result<Option<KeyInfo>> {
    let _ = account;
    todo!("agent K: loaded, engine_keys::secret_info")
}

/// `account`'s public key, armored, to hand out; `None` without one. Blocking (keychain).
pub fn export_public(account: &str) -> Result<Option<String>> {
    let _ = account;
    todo!("agent K: loaded, engine_keys::export_public")
}

/// `account`'s secret key, armored, for a backup, locked with `passphrase` when given;
/// `None` without one. Blocking (keychain).
pub fn export_backup(account: &str, passphrase: Option<&str>) -> Result<Option<String>> {
    let _ = (account, passphrase);
    todo!("agent K: loaded, engine_keys::export_secret")
}

/// Forgets `account`'s key. Blocking (keychain).
pub fn remove(account: &str) {
    crate::secret_store::forget(KEYCHAIN_SERVICE, &user(account));
    loaded_keys().insert(account.to_string(), None);
}

/// `account`'s key, read from the keychain once a run.
pub(super) fn loaded(account: &str) -> Result<Option<Arc<SecretKey>>> {
    if let Some(held) = loaded_keys().get(account) {
        return Ok(held.clone());
    }
    todo!("agent K: secret_store::load, engine_keys::from_keychain, cache")
}

/// Each account's key as read this run (`None`: it has none).
type Loaded = HashMap<String, Option<Arc<SecretKey>>>;

fn loaded_keys() -> std::sync::MutexGuard<'static, Loaded> {
    static LOADED: LazyLock<Mutex<Loaded>> = LazyLock::new(Mutex::default);
    LOADED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn user(account: &str) -> String {
    format!("openpgp-{account}")
}
