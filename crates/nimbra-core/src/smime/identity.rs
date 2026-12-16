//! The user's own certificate and private key, one an account: imported from a PKCS#12 file
//! (`.p12`, `.pfx`), checked, and kept in the system keychain as PEM (`smime-{account}`).
//! The file and its password are never kept. Read once a run, then held in memory.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Context, Result};
use openssl::pkcs12::Pkcs12;
use openssl::pkey::{PKey, Private};
use openssl::x509::X509;

use super::Certificate;
use super::cms::{expired, for_mail};

const KEYCHAIN_SERVICE: &str = "nimbra";

/// The most a PKCS#12 file may be: a key and a few certificates are a few kilobytes.
const MAX_P12_BYTES: usize = 64 * 1024;

pub(crate) struct Identity {
    pub key: PKey<Private>,
    pub cert: X509,
    /// The certificates between it and its authority, sent along with a signature.
    pub chain: Vec<X509>,
}

/// Only the certificate: the key is never written anywhere but the keychain.
impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("certificate", &self.certificate())
            .finish_non_exhaustive()
    }
}

impl Identity {
    fn to_pem(&self) -> Result<String> {
        let mut pem = self.key.private_key_to_pem_pkcs8()?;
        pem.extend(self.cert.to_pem()?);
        for cert in &self.chain {
            pem.extend(cert.to_pem()?);
        }
        Ok(String::from_utf8(pem)?)
    }

    fn from_pem(pem: &str) -> Result<Self> {
        let key = PKey::private_key_from_pem(pem.as_bytes())?;
        let mut certs = X509::stack_from_pem(pem.as_bytes())?.into_iter();
        let cert = certs.next().context("no certificate")?;
        Ok(Self {
            key,
            cert,
            chain: certs.collect(),
        })
    }

    pub(super) fn certificate(&self) -> Certificate {
        Certificate::of(&self.cert)
    }
}

/// Why a PKCS#12 file was not imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportError {
    /// The password does not open it (or it is not a PKCS#12 file).
    WrongPassword,
    /// It has no private key, or its key is not its certificate's.
    NoKey,
    /// Its certificate is not for signing or encrypting mail.
    NotForMail,
    /// Its certificate is not for the account's address.
    NotForAddress,
    /// Its certificate has expired.
    Expired,
    /// The keychain refused it.
    Keychain,
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ImportError::WrongPassword => "The password does not open this certificate file.",
            ImportError::NoKey => "This file has no private key for its certificate.",
            ImportError::NotForMail => "This certificate is not for email.",
            ImportError::NotForAddress => "This certificate is not for this account's address.",
            ImportError::Expired => "This certificate has expired.",
            ImportError::Keychain => "The system keychain did not take the certificate.",
        })
    }
}

impl std::error::Error for ImportError {}

/// Imports a PKCS#12 file as `account`'s certificate, in place of any it had, once it is
/// checked: it opens with `password`, holds a private key that is its certificate's, and
/// the certificate is for mail, for `address` (or one of `aliases`) and not expired.
/// Blocking (keychain).
pub fn import(
    account: &str,
    addresses: &[&str],
    p12: &[u8],
    password: &str,
) -> Result<Certificate, ImportError> {
    let identity = parse(p12, password)?;
    let certificate = identity.certificate();
    if !for_mail(&identity.cert) {
        return Err(ImportError::NotForMail);
    }
    if !addresses.iter().any(|address| certificate.is_for(address)) {
        return Err(ImportError::NotForAddress);
    }
    if expired(&identity.cert) {
        return Err(ImportError::Expired);
    }
    let pem = identity.to_pem().map_err(|_| ImportError::Keychain)?;
    crate::secret_store::save(KEYCHAIN_SERVICE, &user(account), &pem)
        .map_err(|_| ImportError::Keychain)?;
    super::book::learn_own(&identity.cert);
    loaded_identities().insert(account.to_string(), Some(Arc::new(identity)));
    Ok(certificate)
}

/// Reads a PKCS#12 file. Files from older tools encrypt with RC2 or 3DES, which OpenSSL 3
/// keeps in its legacy provider: loaded only when the file needs it.
pub(super) fn parse(p12: &[u8], password: &str) -> Result<Identity, ImportError> {
    // OpenSSL takes the password as a C string.
    if p12.len() > MAX_P12_BYTES || password.contains('\0') {
        return Err(ImportError::WrongPassword);
    }
    let file = Pkcs12::from_der(p12).map_err(|_| ImportError::WrongPassword)?;
    let parsed = match file.parse2(password) {
        Ok(parsed) => parsed,
        Err(_) => {
            legacy_provider();
            file.parse2(password)
                .map_err(|_| ImportError::WrongPassword)?
        }
    };
    let (Some(key), Some(cert)) = (parsed.pkey, parsed.cert) else {
        return Err(ImportError::NoKey);
    };
    let matches = cert.public_key().is_ok_and(|public| public.public_eq(&key));
    if !matches {
        return Err(ImportError::NoKey);
    }
    Ok(Identity {
        key,
        cert,
        chain: parsed
            .ca
            .map(|ca| ca.into_iter().collect())
            .unwrap_or_default(),
    })
}

/// Loads OpenSSL's legacy provider beside the default one, once a run.
fn legacy_provider() {
    static LEGACY: std::sync::OnceLock<Option<openssl::provider::Provider>> =
        std::sync::OnceLock::new();
    LEGACY.get_or_init(|| openssl::provider::Provider::try_load(None, "legacy", true).ok());
}

/// Forgets `account`'s certificate and key. Blocking (keychain).
pub fn remove(account: &str) {
    crate::secret_store::forget(KEYCHAIN_SERVICE, &user(account));
    loaded_identities().insert(account.to_string(), None);
}

/// `account`'s certificate, as the user is shown it, if it has one on this device.
/// Blocking: may wait on the keychain the first time.
pub fn certificate(account: &str) -> Result<Option<Certificate>> {
    Ok(loaded(account)?.map(|identity| identity.certificate()))
}

/// `account`'s identity, read from the keychain once a run.
pub(super) fn loaded(account: &str) -> Result<Option<Arc<Identity>>> {
    if let Some(held) = loaded_identities().get(account) {
        return Ok(held.clone());
    }
    let identity = match crate::secret_store::load(KEYCHAIN_SERVICE, &user(account)) {
        Ok(pem) => Some(Arc::new(
            Identity::from_pem(&pem).context("reading the S/MIME certificate")?,
        )),
        Err(keyring_core::Error::NoEntry) => None,
        Err(error) => return Err(error).context("reading the S/MIME certificate"),
    };
    loaded_identities().insert(account.to_string(), identity.clone());
    Ok(identity)
}

/// Each account's identity as read this run (`None`: it has none).
type Loaded = HashMap<String, Option<Arc<Identity>>>;

fn loaded_identities() -> std::sync::MutexGuard<'static, Loaded> {
    static LOADED: LazyLock<Mutex<Loaded>> = LazyLock::new(Mutex::default);
    LOADED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets go of what was read of `account`, as a new run would start.
#[cfg(test)]
pub(super) fn forget_loaded(account: &str) {
    loaded_identities().remove(account);
}

fn user(account: &str) -> String {
    format!("smime-{account}")
}
