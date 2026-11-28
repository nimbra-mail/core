//! Brand logos (BIMI): a sender's logo instead of their initials, for mail that passed
//! DMARC (`Summary::brand_domain`) from a domain whose DMARC policy is enforced.
//!
//! The logo is the SVG named by the domain's BIMI record (`default._bimi.<domain>`). There
//! is no check of a Verified Mark Certificate: any domain with an enforced policy shows its
//! own logo, so the sender's address stays beside it. What is looked up and fetched is per
//! domain, never per message, and kept in the store: the brand's server learns that it was
//! asked, not when or how often its mail was read.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// The most a logo may be: BIMI's own limit for its SVGs.
pub const MAX_LOGO: usize = crate::svg::MAX_BYTES;
/// How long a found logo, or that there is none, is kept before it is looked up again.
const KEEP_LOGO: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const KEEP_NONE: Duration = Duration::from_secs(24 * 60 * 60);

/// What the store keeps for a domain.
#[derive(Clone, Serialize, Deserialize)]
struct Kept {
    /// When it was looked up, in ms since the epoch.
    at_ms: u64,
    /// The SVG, or none (no record, no enforced policy, or a logo that wasn't one).
    svg: Option<Vec<u8>>,
}

/// The domain's logo (an SVG), from the store or else looked up and kept: `None` when it
/// has none to show (kept for a day). Errors (offline, a resolver that doesn't answer, a
/// server error or rate limit) are not kept, so the next look tries again. Blocking (DNS and
/// network on a miss).
pub fn logo(store: &crate::store::Store, domain: &str) -> Result<Option<Vec<u8>>> {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let name = record_name(&domain)?;
    let now = now_ms();
    if let Some(kept) = store.load::<Kept>(&name) {
        let keep = if kept.svg.is_some() {
            KEEP_LOGO
        } else {
            KEEP_NONE
        };
        if now.saturating_sub(kept.at_ms) < keep.as_millis() as u64 {
            return Ok(kept.svg);
        }
    }
    let svg = match logo_url(&domain)? {
        Some(url) => fetch(&url)?,
        None => None,
    };
    store.save(
        &name,
        &Kept {
            at_ms: now,
            svg: svg.clone(),
        },
    )?;
    Ok(svg)
}

/// The store record a domain's logo is kept under: named by a hash of the domain, as
/// record names are short and plain (and the store's file names then don't spell out who
/// writes to you).
fn record_name(domain: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    if domain.is_empty()
        || domain.len() > 253
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        || !domain.contains('.')
    {
        bail!("not a domain name");
    }
    let digest = Sha256::digest(domain.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("bimi-{hex}"))
}

/// The logo's address when `domain` has an enforced DMARC policy and a BIMI record with
/// one. Blocking (DNS).
fn logo_url(domain: &str) -> Result<Option<String>> {
    if !first_found(domain, "_dmarc", enforced)?.unwrap_or(false) {
        return Ok(None);
    }
    Ok(first_found(domain, "default._bimi", bimi_url)?.flatten())
}

/// The first of `domain` and its parent domains (down to its organisational domain) with a
/// record under `prefix` that `read` makes sense of: as DMARC and BIMI fall back to the
/// organisation's domain when a subdomain has none of its own.
fn first_found<T>(
    domain: &str,
    prefix: &str,
    read: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>> {
    for name in lookups(domain) {
        let records = crate::dns::txt(&format!("{prefix}.{name}"))?;
        if let Some(found) = records.iter().find_map(|record| read(record)) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// `domain`, then each parent down to its organisational domain (the Public Suffix List's
/// registrable domain): never a public suffix such as `co.uk` or `github.io`, whose records
/// belong to someone else than the sender. Nothing for a domain under no known suffix.
fn lookups(domain: &str) -> Vec<String> {
    let Some(organisation) = crate::mail::organisation(domain) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut name = domain;
    while name.len() > organisation.len() {
        names.push(name.to_string());
        let Some((_, parent)) = name.split_once('.') else {
            return names;
        };
        name = parent;
    }
    if name == organisation {
        names.push(organisation);
    }
    names
}

/// The tags of a `v=…; a=…` record, by name in lowercase.
fn tags(record: &str) -> Vec<(String, String)> {
    record
        .split(';')
        .filter_map(|tag| tag.split_once('='))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect()
}

/// For a DMARC record: whether its policy is enforced (quarantine or reject, on all of the
/// mail). `None` for anything that isn't a DMARC record.
fn enforced(record: &str) -> Option<bool> {
    let tags = tags(record);
    let value = |name: &str| {
        tags.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    if !value("v")?.eq_ignore_ascii_case("DMARC1") {
        return None;
    }
    let policy = value("p").unwrap_or("").to_ascii_lowercase();
    let all = value("pct").is_none_or(|pct| pct == "100");
    Some(matches!(policy.as_str(), "quarantine" | "reject") && all)
}

/// For a BIMI record: its logo's https address, or `Some(None)` when it has none (an empty
/// `l=`, the way a domain says it shows no logo). `None` for anything that isn't one.
fn bimi_url(record: &str) -> Option<Option<String>> {
    let tags = tags(record);
    let value = |name: &str| {
        tags.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    if !value("v")?.eq_ignore_ascii_case("BIMI1") {
        return None;
    }
    let url = value("l").unwrap_or("").trim();
    Some(
        (url.starts_with("https://") && url.len() <= 2048 && !url.contains(char::is_whitespace))
            .then(|| url.to_string()),
    )
}

/// The logo at `url`, through the hardened fetch (`fetching::get`): `None` when the server
/// has none, or what it has is not a plain SVG (`svg::is_plain`). Blocking (network).
fn fetch(url: &str) -> Result<Option<Vec<u8>>> {
    use crate::fetching::{Fetched, Oversize, get};
    Ok(
        match get(url, "image/svg+xml", MAX_LOGO, Oversize::Refuse)? {
            Fetched::Body { bytes, .. } => crate::svg::is_plain(&bytes).then_some(bytes),
            Fetched::Missing => None,
        },
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bimi_records_give_an_https_logo_or_none() {
        assert_eq!(
            bimi_url("v=BIMI1; l=https://github.com/logo.svg; a=https://x/vmc.pem"),
            Some(Some("https://github.com/logo.svg".into()))
        );
        // Declined: the record says there is no logo.
        assert_eq!(bimi_url("v=BIMI1; l=;"), Some(None));
        // Only over https.
        assert_eq!(bimi_url("v=BIMI1; l=http://x.com/l.svg"), Some(None));
        // Not BIMI at all.
        assert_eq!(bimi_url("v=spf1 include:_spf.google.com ~all"), None);
        assert_eq!(bimi_url("google-site-verification=abc"), None);
    }

    #[test]
    fn only_an_enforced_dmarc_policy_counts() {
        assert_eq!(
            enforced("v=DMARC1; p=reject; rua=mailto:x@y.com"),
            Some(true)
        );
        assert_eq!(enforced("v=DMARC1; p=quarantine; pct=100"), Some(true));
        assert_eq!(enforced("v=DMARC1; p=quarantine; pct=50"), Some(false));
        assert_eq!(enforced("v=DMARC1; p=none"), Some(false));
        assert_eq!(enforced("v=DMARC1"), Some(false));
        assert_eq!(enforced("v=spf1 -all"), None);
    }

    #[test]
    fn subdomains_fall_back_to_their_organisational_domain_never_a_public_suffix() {
        assert_eq!(
            lookups("mail.notifications.github.com"),
            [
                "mail.notifications.github.com",
                "notifications.github.com",
                "github.com"
            ]
        );
        assert_eq!(lookups("github.com"), ["github.com"]);
        assert_eq!(
            lookups("news.shop.co.uk"),
            ["news.shop.co.uk", "shop.co.uk"]
        );
        assert_eq!(lookups("someone.github.io"), ["someone.github.io"]);
        assert!(lookups("co.uk").is_empty());
        assert!(lookups("com").is_empty());
        assert!(lookups("printer.local").is_empty());
    }

    #[test]
    fn a_kept_logo_is_used_without_looking_it_up_again() {
        let store = crate::store::Store::temp();
        let svg = b"<svg/>".to_vec();
        store
            .save(
                &record_name("github.com").unwrap(),
                &Kept {
                    at_ms: now_ms(),
                    svg: Some(svg.clone()),
                },
            )
            .unwrap();
        // No DNS or network here: it comes from the store.
        assert_eq!(logo(&store, "GitHub.com.").unwrap(), Some(svg));
        assert!(logo(&store, "not a domain").is_err());
    }

    const LOGO: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Generator: a drawing app -->
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" version="1.2" baseProfile="tiny-ps" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#;

    fn brand() {
        crate::dns::answers::set_txt("_dmarc.brand.com", Some(&["v=DMARC1; p=quarantine"]));
        crate::dns::answers::set_txt(
            "default._bimi.brand.com",
            Some(&["v=BIMI1; l=https://brand.com/logo.svg"]),
        );
    }

    #[test]
    fn a_logo_with_a_prolog_and_doctype_is_found_and_kept() {
        use crate::fetching::serve::{Reply, Server};
        let store = crate::store::Store::temp();
        let server = Server::start(&["brand.com"]);
        brand();
        server.reply("/logo.svg", Reply::ok(LOGO));
        assert_eq!(
            logo(&store, "mail.brand.com").unwrap().as_deref(),
            Some(LOGO)
        );
        assert_eq!(
            logo(&store, "mail.brand.com").unwrap().as_deref(),
            Some(LOGO)
        );
        assert_eq!(server.requests(), 1);
    }

    #[test]
    fn a_server_that_cannot_answer_now_is_asked_again_and_one_without_a_logo_is_not() {
        use crate::fetching::serve::{Reply, Server};
        let store = crate::store::Store::temp();
        let server = Server::start(&["brand.com"]);
        brand();
        for status in [503, 429] {
            server.reply("/logo.svg", Reply::status(status));
            assert!(logo(&store, "brand.com").is_err(), "{status}");
        }
        assert_eq!(server.requests(), 2);
        server.reply("/logo.svg", Reply::status(404));
        assert_eq!(logo(&store, "brand.com").unwrap(), None);
        assert_eq!(logo(&store, "brand.com").unwrap(), None);
        assert_eq!(server.requests(), 3);
    }

    #[test]
    fn a_resolver_that_does_not_answer_is_not_kept_as_no_logo() {
        let store = crate::store::Store::temp();
        crate::dns::answers::set_txt("_dmarc.brand.com", None);
        assert!(logo(&store, "brand.com").is_err());
        crate::dns::answers::set_txt("_dmarc.brand.com", Some(&[]));
        assert_eq!(logo(&store, "brand.com").unwrap(), None);
        crate::dns::answers::set_txt("_dmarc.brand.com", Some(&["v=DMARC1; p=reject"]));
        // No record kept for a day, also once the domain has one.
        assert_eq!(logo(&store, "brand.com").unwrap(), None);
    }
}
