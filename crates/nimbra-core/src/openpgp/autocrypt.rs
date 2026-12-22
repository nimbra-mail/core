//! Autocrypt (owned by agent K): an account with a key sends its public key in the
//! `Autocrypt` header of signed or encrypted mail only (an account without a key never
//! sends one), and the keys in other people's headers are learned only for accounts that
//! have a key (`book`, `KeyOrigin::Autocrypt`, trusted on first use).

/// The `Autocrypt` header's value for mail from `account` (`addr=…; keydata=…`), `None`
/// when the account has no key. Blocking (keychain).
pub fn header_for(account: &str) -> Option<String> {
    let _ = account;
    todo!(
        "agent K: identity, engine_keys (minimal key: primary, its User ID, the encryption subkey)"
    )
}

/// Learns the key in an `Autocrypt` header of mail from `from`, sent at `date_ms`, unless
/// the book has a newer one from Autocrypt for that address. Blocking (disk).
pub fn learn(from: &str, header_value: &str, date_ms: i64) {
    let _ = (from, header_value, date_ms);
    todo!("agent K: parse addr= and keydata=, book::add")
}
