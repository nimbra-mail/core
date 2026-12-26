//! The JMAP server a user types in manual setup: a host name, `host:port`, an origin or a
//! whole session URL, made into an HTTPS URL (`/.well-known/jmap` when no path is given).
//! Finding the server from the address is `discover`'s.

/// Why a manually typed JMAP server address was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JmapUrlError {
    Empty,
    NotHttps,
    Invalid,
}

/// Normalizes a JMAP server URL or host name typed by the user into an HTTPS session
/// (or `/.well-known/jmap`) URL.
pub fn normalize_jmap_url(raw: &str) -> std::result::Result<String, JmapUrlError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(JmapUrlError::Empty);
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(JmapUrlError::Invalid);
    }
    let parsed = if let Some((scheme, _)) = trimmed.split_once("://") {
        if !scheme.eq_ignore_ascii_case("https") {
            return Err(JmapUrlError::NotHttps);
        }
        url::Url::parse(trimmed).map_err(|_| JmapUrlError::Invalid)?
    } else if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http:"))
    {
        return Err(JmapUrlError::NotHttps);
    } else {
        url::Url::parse(&format!("https://{trimmed}")).map_err(|_| JmapUrlError::Invalid)?
    };
    if !valid_https_url(&parsed) {
        return Err(JmapUrlError::Invalid);
    }
    let mut normalized = parsed;
    if (normalized.path().is_empty() || normalized.path() == "/")
        && normalized.query().is_none()
        && normalized.fragment().is_none()
    {
        normalized.set_path("/.well-known/jmap");
    }
    Ok(normalized.to_string())
}

fn valid_https_url(url: &url::Url) -> bool {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(domain)) => {
            !domain.is_empty()
                && (domain.eq_ignore_ascii_case("localhost") || crate::servers::is_host(domain))
        }
        Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => true,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_jmap_url_accepts_hosts_origins_and_full_urls() {
        assert_eq!(
            normalize_jmap_url("mail.example.org").unwrap(),
            "https://mail.example.org/.well-known/jmap"
        );
        assert_eq!(
            normalize_jmap_url("  mail.example.org:8443  ").unwrap(),
            "https://mail.example.org:8443/.well-known/jmap"
        );
        assert_eq!(
            normalize_jmap_url("mail.example.org/jmap/session").unwrap(),
            "https://mail.example.org/jmap/session"
        );
        assert_eq!(
            normalize_jmap_url("https://mail.example.org").unwrap(),
            "https://mail.example.org/.well-known/jmap"
        );
        assert_eq!(
            normalize_jmap_url("https://mail.example.org/").unwrap(),
            "https://mail.example.org/.well-known/jmap"
        );
        assert_eq!(
            normalize_jmap_url("https://mail.example.org/jmap/session").unwrap(),
            "https://mail.example.org/jmap/session"
        );
        assert_eq!(
            normalize_jmap_url("https://api.fastmail.com/jmap/session").unwrap(),
            "https://api.fastmail.com/jmap/session"
        );
    }

    #[test]
    fn normalize_jmap_url_rejects_empty_http_and_invalid_inputs() {
        assert_eq!(normalize_jmap_url(""), Err(JmapUrlError::Empty));
        assert_eq!(normalize_jmap_url("   "), Err(JmapUrlError::Empty));
        assert_eq!(
            normalize_jmap_url("http://mail.example.org/jmap/session"),
            Err(JmapUrlError::NotHttps)
        );
        assert_eq!(
            normalize_jmap_url("HTTP://mail.example.org"),
            Err(JmapUrlError::NotHttps)
        );
        assert_eq!(
            normalize_jmap_url("ftp://mail.example.org"),
            Err(JmapUrlError::NotHttps)
        );
        assert_eq!(
            normalize_jmap_url("https://user:pass@mail.example.org/jmap/session"),
            Err(JmapUrlError::Invalid)
        );
        assert_eq!(
            normalize_jmap_url("mail example.org"),
            Err(JmapUrlError::Invalid)
        );
    }
}
