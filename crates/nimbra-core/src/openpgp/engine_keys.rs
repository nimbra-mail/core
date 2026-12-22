//! Keys, on rPGP (owned by agent K): reading a secret key (unlocking it once with its
//! passphrase) or public keys, making one, writing them out, and what the user is shown
//! of them. One of the three files that use `pgp`.

use anyhow::Result;
use pgp::composed::{SignedPublicKey, SignedSecretKey};
use pgp::types::KeyDetails;

use super::{Fingerprint, ImportError, KeyInfo};

/// A secret key (TSK), unlocked: its secret parts carry no passphrase any more, so it can
/// sign and decrypt in the background. Only ever in memory and in the keychain.
#[derive(Clone)]
pub(crate) struct SecretKey(pub(super) SignedSecretKey);

/// A public key (certificate), someone's or the account's own.
#[derive(Clone)]
pub(crate) struct PublicKey(pub(super) SignedPublicKey);

impl SecretKey {
    pub(crate) fn fingerprint(&self) -> Fingerprint {
        Fingerprint::from_bytes(self.0.fingerprint().as_bytes())
    }

    /// Its public half, to encrypt to oneself and to hand out.
    pub(crate) fn public(&self) -> PublicKey {
        PublicKey(self.0.to_public_key())
    }
}

impl PublicKey {
    pub(crate) fn fingerprint(&self) -> Fingerprint {
        Fingerprint::from_bytes(self.0.fingerprint().as_bytes())
    }
}

/// The fingerprint alone: the key is never written anywhere but the keychain.
impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SecretKey")
            .field(&self.fingerprint().hex())
            .finish()
    }
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PublicKey")
            .field(&self.fingerprint().hex())
            .finish()
    }
}

/// Reads one secret key, armored or binary, at most `MAX_KEY_BYTES`, and unlocks it with
/// `passphrase` (`NeedsPassphrase` when it has one and none was given, `WrongPassphrase`
/// when it does not unlock it). Its bindings are checked. The key comes back with the
/// passphrase taken off (`remove_password`).
pub(crate) fn parse_secret(
    bytes: &[u8],
    passphrase: Option<&str>,
) -> Result<SecretKey, ImportError> {
    let _ = (bytes, passphrase);
    todo!("agent K: SignedSecretKey::from_reader_single, verify_bindings, remove_password")
}

/// Reads every public key in `bytes` (one or many, armored or binary, at most
/// `MAX_KEY_BYTES`; a secret key's public half counts), each with its bindings checked.
/// Keys that do not read are left out; none at all is `Unreadable`.
pub(crate) fn parse_public(bytes: &[u8]) -> Result<Vec<PublicKey>, ImportError> {
    let _ = bytes;
    todo!("agent K: SignedPublicKey::from_reader_many / from_armor_many, verify_bindings")
}

/// Makes a new v4 key for `name <address>`: Ed25519 to sign (primary, certify and sign),
/// a Cv25519 subkey to encrypt, advertising SEIPDv1, no passphrase, never expiring.
pub(crate) fn generate(name: &str, address: &str) -> Result<SecretKey> {
    let _ = (name, address);
    todo!("agent K: SecretKeyParamsBuilder, SubkeyParamsBuilder, generate")
}

/// The public key, armored (`-----BEGIN PGP PUBLIC KEY BLOCK-----`), to hand out.
pub(crate) fn export_public(key: &PublicKey) -> Result<String> {
    let _ = key;
    todo!("agent K: SignedPublicKey::to_armored_string")
}

/// The secret key, armored, for a backup: locked with `passphrase` when one is given.
pub(crate) fn export_secret(key: &SecretKey, passphrase: Option<&str>) -> Result<String> {
    let _ = (key, passphrase);
    todo!("agent K: set_password on a clone, SignedSecretKey::to_armored_string")
}

/// The secret key as the keychain keeps it (armored, unlocked), and back.
pub(crate) fn to_keychain(key: &SecretKey) -> Result<String> {
    let _ = key;
    todo!("agent K: SignedSecretKey::to_armored_string")
}

pub(crate) fn from_keychain(stored: &str) -> Result<SecretKey> {
    let _ = stored;
    todo!("agent K: SignedSecretKey::from_armor_single")
}

/// What the user is shown of a secret key (`has_secret` set).
pub(crate) fn secret_info(key: &SecretKey) -> KeyInfo {
    let _ = key;
    todo!("agent K: details.users, created_at, expiration, algorithm, subkey flags")
}

/// What the user is shown of a public key.
pub(crate) fn public_info(key: &PublicKey) -> KeyInfo {
    let _ = key;
    todo!("agent K: details.users, created_at, expiration, algorithm, subkey flags")
}
