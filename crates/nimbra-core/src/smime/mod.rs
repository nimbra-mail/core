//! S/MIME: messages signed and encrypted with the user's own certificate, and other
//! people's checked and opened.
//!
//! - `identity`: the user's certificate and private key for an account, imported from a
//!   PKCS#12 file and kept in the system keychain, never in a file.
//! - `book`: the certificates people sent in trusted signatures, to encrypt to them.
//! - `trust`: the system's certificate authorities, which decide whether a signature is
//!   trusted.
//! - `open`: a message read: its signature checked, its encryption undone, and the message
//!   inside handed on to `mime` with the outer headers.
//! - `seal`: a message written: its body signed and/or encrypted.
//! - `cms`: the only part that touches OpenSSL.
//!
//! Nothing here runs for a message that is not S/MIME, nor for an account without a
//! certificate: their bytes go through untouched.
//!
//! Security notes:
//! - A signature is only shown for the whole message (the outermost layers): a signed part
//!   nested inside an unsigned message says nothing about the rest.
//! - A signature whose certificate is for another address than the sender's is a
//!   `Mismatch`, never trusted.
//! - Only certificates from trusted signatures are collected to encrypt to: an untrusted
//!   one could be anyone's key under the sender's name.

mod book;
mod cms;
mod identity;
mod open;
mod seal;
mod trust;

#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub use book::missing_certificates;
pub use identity::{ImportError, certificate, import, remove};
pub(crate) use open::open;
pub(crate) use seal::{PROTECTION_HEADER, protection_of, seal};

use identity::Identity;

/// What the user asked for a message they write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Protection {
    /// Signed with the sender's certificate.
    pub sign: bool,
    /// Encrypted to every recipient's certificate and the sender's own.
    pub encrypt: bool,
}

impl Protection {
    pub fn any(self) -> bool {
        self.sign || self.encrypt
    }
}

/// What a message read was protected with.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Security {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<Signature>,
    #[serde(skip_serializing_if = "Encryption::is_none")]
    pub encryption: Encryption,
    /// Which standard the signature and encryption are in. Not written for S/MIME, so rows
    /// kept before OpenPGP read as S/MIME, as they are.
    #[serde(skip_serializing_if = "Scheme::is_smime")]
    pub scheme: Scheme,
}

impl Security {
    pub fn is_none(&self) -> bool {
        self.signature.is_none() && self.encryption.is_none()
    }
}

/// The standard a message is signed or encrypted with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    /// S/MIME (RFC 8551): certificates from an authority.
    #[default]
    Smime,
    /// OpenPGP (RFC 9580), as PGP/MIME (RFC 3156).
    #[serde(rename = "openpgp")]
    OpenPgp,
}

impl Scheme {
    pub fn is_smime(&self) -> bool {
        *self == Scheme::Smime
    }
}

/// A message's signature, as checked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub verdict: Verdict,
    /// The certificate it was signed with, when the signature names one it carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<Certificate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Intact, by a certificate for the sender's address that a certificate authority the
    /// system trusts vouches for.
    Trusted,
    /// Intact, but no trusted authority vouches for the certificate (self-signed, an
    /// unknown authority, expired).
    Untrusted,
    /// Intact, but the certificate is for another address than the sender's.
    Mismatch,
    /// Changed since it was signed, or not a signature that can be checked.
    Invalid,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    #[default]
    None,
    /// It was encrypted, and was opened with the account's certificate.
    Decrypted,
    /// It is encrypted to a certificate this device does not have.
    Locked,
}

impl Encryption {
    pub fn is_none(&self) -> bool {
        *self == Encryption::None
    }
}

/// A certificate, as the user is shown it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Certificate {
    /// Its subject's common name.
    pub name: String,
    /// The addresses it is for, lowercase.
    pub addresses: Vec<String>,
    /// Who issued it: the issuer's organisation, else its common name.
    pub issuer: String,
    /// When it expires, in milliseconds since the epoch.
    pub expires_ms: i64,
    /// Its SHA-256 fingerprint, as uppercase hex pairs joined by colons.
    pub fingerprint: String,
}

impl Certificate {
    /// Whether it is for `address` (any case).
    pub fn is_for(&self, address: &str) -> bool {
        let address = address.trim().to_lowercase();
        self.addresses.contains(&address)
    }
}

/// An account's certificates, for reading and writing its mail: the account id says which
/// identity in the keychain, the address is the sender's when a message names none.
#[derive(Clone, Debug, Default)]
pub struct Keys {
    account: Option<String>,
    address: String,
    #[cfg(test)]
    held: Option<Arc<Identity>>,
}

impl Keys {
    pub fn of(account: &str, address: &str) -> Self {
        Self {
            account: Some(account.to_string()),
            address: address.trim().to_lowercase(),
            #[cfg(test)]
            held: None,
        }
    }

    /// No account's: signatures are still checked, nothing is decrypted or signed (a
    /// message opened from a file).
    pub fn none() -> Self {
        Self::default()
    }

    /// The account's own address, lowercase.
    pub(crate) fn address(&self) -> &str {
        &self.address
    }

    /// The account's identity, if it has one. Blocking: may wait on the keychain the first
    /// time.
    fn identity(&self) -> Result<Option<Arc<Identity>>> {
        #[cfg(test)]
        if let Some(held) = &self.held {
            return Ok(Some(held.clone()));
        }
        match &self.account {
            Some(account) => identity::loaded(account),
            None => Ok(None),
        }
    }

    #[cfg(test)]
    fn holding(identity: Identity, address: &str) -> Self {
        Self {
            account: None,
            address: address.to_string(),
            held: Some(Arc::new(identity)),
        }
    }
}

/// Encrypting needs a certificate for these recipients, which no trusted signature from
/// them brought yet. Nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingCertificates(pub Vec<String>);

impl std::fmt::Display for MissingCertificates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "No certificate to encrypt to {}.", self.0.join(", "))
    }
}

impl std::error::Error for MissingCertificates {}

/// Signing or encrypting needs the account's certificate, and it has none (or its key is
/// no longer in the keychain), or the one it has is not for the sender's address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoCertificate {
    /// The account has no certificate on this device.
    Missing,
    /// The certificate is not for this address (an alias, say).
    NotFor(String),
    /// The certificate has expired.
    Expired,
}

impl std::fmt::Display for NoCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoCertificate::Missing => f.write_str("This account has no S/MIME certificate."),
            NoCertificate::NotFor(address) => {
                write!(f, "The S/MIME certificate is not for {address}.")
            }
            NoCertificate::Expired => f.write_str("The S/MIME certificate has expired."),
        }
    }
}

impl std::error::Error for NoCertificate {}
