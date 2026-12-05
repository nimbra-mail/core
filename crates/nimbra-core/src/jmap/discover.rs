//! Signing in to a JMAP account: where an address's session is, and whether a token opens
//! it.
//!
//! - Fastmail's own domains, and a domain whose mail goes to Fastmail's servers (MX under
//!   messagingengine.com), use Fastmail's session, `https://api.fastmail.com/jmap/session`.
//! - Any other domain is asked at `https://{domain}/.well-known/jmap` (RFC 8620 2.2), with no
//!   token: a server that answers there (with a session, or asking to sign in) has JMAP.
//! - The token goes to the session URL only, and to the URLs that session gives. Finding
//!   the session at `.well-known/jmap` is the one place a redirect is followed with it: at
//!   most three, each HTTPS. The session URL kept is where the redirects ended, so it is
//!   asked directly from then on.
//!
//! Security notes: the domain is checked to be a plain DNS name before it goes into a URL,
//! and nothing of what a server says is shown but plain characters.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};

use super::{Client, MAX_SESSION_BYTES, Refused, Server, TIMEOUT, clean_token, https_only};
use crate::mail::{Provider as _, SignedOut};

/// Fastmail's session.
pub(crate) const FASTMAIL_SESSION: &str = "https://api.fastmail.com/jmap/session";
/// Fastmail's own domains (the ones people sign up with).
const FASTMAIL_DOMAINS: &[&str] = &[
    "fastmail.com",
    "fastmail.fm",
    "fastmail.cn",
    "fastmail.co.uk",
    "fastmail.com.au",
    "fastmail.de",
    "fastmail.es",
    "fastmail.in",
    "fastmail.jp",
    "fastmail.net",
    "fastmail.nl",
    "fastmail.org",
    "fastmail.se",
    "fastmail.to",
    "fastmail.tw",
    "fastmail.uk",
    "fastmail.us",
    "messagingengine.com",
];
/// Where Fastmail's mail servers are (`in1-smtp.messagingengine.com`).
const FASTMAIL_MX: &str = "messagingengine.com";
/// The most redirects followed from `.well-known/jmap`.
const MAX_REDIRECTS: usize = 3;

/// Where an address's JMAP session is (`discover`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovered {
    /// The session URL to sign in to, HTTPS.
    pub session_url: String,
    /// It is Fastmail (its API tokens are made in Fastmail's settings).
    pub fastmail: bool,
}

/// The address's domain, lowercase, when it is safe to put into a URL: a plain DNS name,
/// not an IP address.
fn url_domain(email: &str) -> Option<String> {
    let (_, domain) = email.trim().rsplit_once('@')?;
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let plain = crate::servers::is_host(&domain) && domain.parse::<std::net::IpAddr>().is_err();
    plain.then_some(domain)
}

fn under(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Whether the address is at one of Fastmail's own domains. No network.
pub fn is_fastmail_address(email: &str) -> bool {
    url_domain(email).is_some_and(|domain| FASTMAIL_DOMAINS.contains(&domain.as_str()))
}

/// Finds the JMAP session for an address: Fastmail's for its domains and for a domain
/// whose mail goes to Fastmail (its MX records), else the domain's own `.well-known/jmap`
/// when a server answers there. `None` when the domain has no JMAP that can be found (then
/// IMAP is the way in). Blocking (network: the MX lookup, then one HTTPS request, with no
/// token, and at most three redirects; none for Fastmail's own domains).
pub fn discover(email: &str) -> Result<Option<Discovered>> {
    discover_with(email, &|domain| crate::dns::mx(domain).unwrap_or_default())
}

/// `discover`, with the MX lookup given (tests answer it themselves).
pub(crate) fn discover_with(
    email: &str,
    mx_of: &dyn Fn(&str) -> Vec<String>,
) -> Result<Option<Discovered>> {
    let email = email.trim();
    if !crate::mail::is_address(email) {
        bail!(
            "“{}” is not an email address.",
            crate::mail::sanitize(email)
        );
    }
    let Some(domain) = url_domain(email) else {
        bail!(
            "“{}” is not an email address.",
            crate::mail::sanitize(email)
        );
    };
    let fastmail = || {
        Some(Discovered {
            session_url: FASTMAIL_SESSION.to_string(),
            fastmail: true,
        })
    };
    if FASTMAIL_DOMAINS.contains(&domain.as_str()) {
        return Ok(fastmail());
    }
    let mx = mx_of(&domain);
    if mx
        .first()
        .is_some_and(|host| under(host.trim_end_matches('.'), FASTMAIL_MX))
    {
        return Ok(fastmail());
    }
    let well_known = format!("https://{domain}/.well-known/jmap");
    Ok(answers_jmap(&well_known).then_some(Discovered {
        session_url: well_known,
        fastmail: false,
    }))
}

/// Whether a JMAP server answers at `url` without a token: a session, or a request to
/// sign in (401). Redirects are followed, at most `MAX_REDIRECTS`, each HTTPS only.
fn answers_jmap(url: &str) -> bool {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let answer = crate::http::direct()
            .get(&url)
            .timeout(TIMEOUT)
            .set("Accept", "application/json")
            .call();
        match answer {
            Ok(response) if response.status() == 200 => {
                return super::read_capped(response, MAX_SESSION_BYTES)
                    .ok()
                    .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
                    .is_some_and(|session| super::parse_session(&session).is_ok());
            }
            Ok(response) if (300..400).contains(&response.status()) => {
                match redirected(&url, response.header("Location")) {
                    Some(next) => url = next,
                    None => return false,
                }
            }
            Err(ureq::Error::Status(401, _)) => return true,
            _ => return false,
        }
    }
    false
}

/// Where a redirect goes, when it is an HTTPS URL.
fn redirected(from: &str, location: Option<&str>) -> Option<String> {
    let next = url::Url::parse(from).ok()?.join(location?).ok()?;
    https_only(next.as_str()).ok()?;
    Some(next.to_string())
}

/// Fetches the session at `url` with the token: directly, or for a `.well-known/jmap` URL
/// through its redirects (at most `MAX_REDIRECTS`, each HTTPS). Where the session was, and
/// the session. Blocking (network).
fn session_at(url: &str, token: &str) -> Result<(String, super::Session)> {
    https_only(url)?;
    let well_known = url::Url::parse(url)
        .map(|u| u.path().trim_end_matches('/') == "/.well-known/jmap")
        .unwrap_or(false);
    if !well_known {
        return Ok((url.to_string(), super::fetch_session(url, token, "")?));
    }
    let mut at = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let answer = crate::http::direct()
            .get(&at)
            .timeout(TIMEOUT)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Accept", "application/json")
            .call();
        match answer {
            Ok(response) if (300..400).contains(&response.status()) => {
                at = redirected(&at, response.header("Location")).ok_or_else(|| {
                    anyhow!("That server sent Nimbra somewhere that is not HTTPS.")
                })?;
            }
            Ok(_) => return Ok((at.clone(), super::fetch_session(&at, token, "")?)),
            Err(error) => return Err(super::failed(error, "")),
        }
    }
    bail!("That server redirected Nimbra too many times.")
}

/// Checks that `token` opens the JMAP account for `email` at `session_url`, as adding an
/// account (or a new token for one) does: the session must be there, have mail, allow
/// sending, and the account must send as `email`. Where the account is, to keep (the
/// session URL where redirects ended). A refused token is `Refused`, with what to do.
/// Blocking (network: the session, through its redirects, then one `Identity/get`).
pub fn check_login(email: &str, session_url: &str, token: &str) -> Result<Server> {
    let token = clean_token(token)?;
    let email = email.trim();
    if !crate::mail::is_address(email) {
        bail!(
            "“{}” is not an email address.",
            crate::mail::sanitize(email)
        );
    }
    let (url, session) = session_at(session_url.trim(), &token).map_err(|error| {
        if error.is::<SignedOut>() {
            anyhow!(Refused(
                "That token was not accepted. Check that it was copied whole and that it can read and send mail."
                    .into()
            ))
        } else {
            error
        }
    })?;
    if !session.can_send {
        bail!(Refused(
            "That token cannot send mail. Make one that allows sending (on Fastmail: Email submission)."
                .into()
        ));
    }
    let server = Server {
        session_url: url,
        username: session.username.clone(),
    };
    let client = Arc::new(Client::new(
        String::new(),
        email.to_string(),
        server.clone(),
        token,
    ));
    *client.session.lock().unwrap() = Some(Arc::new(session));
    let sends_as =
        client.identity_for(email).is_ok() || server.username.eq_ignore_ascii_case(email);
    if !sends_as {
        let whose = if crate::mail::is_address(&server.username) {
            server.username.clone()
        } else {
            "another account".to_string()
        };
        bail!(Refused(format!(
            "That token is for {whose}, which cannot send as {email}."
        )));
    }
    // A first look at the mail: the token can read it.
    client.labels()?;
    Ok(server)
}
