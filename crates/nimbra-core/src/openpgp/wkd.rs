//! Web Key Directory (owned by agent K): an address's key from its own domain
//! (draft-koch-openpgp-webkey-service), the advanced method first
//! (`openpgpkey.<domain>`), then the direct one, through the hardened HTTPS fetch.

use anyhow::Result;

/// The key `address`'s domain publishes for it (binary, at most `MAX_KEY_BYTES`), `None`
/// when it publishes none. Blocking (network).
pub fn lookup(address: &str) -> Result<Option<Vec<u8>>> {
    let _ = address;
    todo!("agent K: z-base-32 of SHA-1 of the local part, fetching")
}
