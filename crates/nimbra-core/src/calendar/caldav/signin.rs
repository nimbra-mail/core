//! Signing in to a CalDAV server: finding it from an address (RFC 6764), and keeping the
//! password.
//!
//! - A server the user typed is the one asked, and no other.
//! - An address of a provider whose server is known is asked there.
//! - Any other domain is asked for the servers its SRV record names (`_caldavs._tcp`), then
//!   for its own `/.well-known/caldav`.
//!
//! A DNS answer can be forged by anyone on the way, and a redirect can lead anywhere: the
//! password is sent to a server of the address's own organisation, or to the one the user
//! typed. Another one is only named (`Refused::Elsewhere`): the user has to say that it is
//! theirs.
//!
//! The password is in the system keychain under the account's id, and nowhere else.

use anyhow::{Context as _, Result, anyhow, bail};
use url::Url;

use super::super::Provider;
use super::super::signin::{Account, Service};
use super::CalDav;
use super::dav::{CALDAV, DAV, Dav};
use crate::mail::{SignedOut, is_account_id, is_address, new_account_id};

const KEYCHAIN_SERVICE: &str = "nimbra";
const KEYCHAIN_USER: &str = "calendar-password";
const MAX_REDIRECTS: usize = 4;

/// Where the calendars of these addresses are, for providers that do not say it themselves,
/// or say it slowly.
const KNOWN: [(&[&str], &str); 8] = [
    (
        &["icloud.com", "me.com", "mac.com"],
        "https://caldav.icloud.com/",
    ),
    (
        &[
            "fastmail.com",
            "fastmail.fm",
            "sent.com",
            "messagingengine.com",
        ],
        "https://caldav.fastmail.com/",
    ),
    (
        &["yahoo.com", "ymail.com", "rocketmail.com"],
        "https://caldav.calendar.yahoo.com/",
    ),
    (
        &["gmx.net", "gmx.de", "gmx.at", "gmx.ch"],
        "https://caldav.gmx.net/",
    ),
    (&["web.de"], "https://caldav.web.de/"),
    (&["mailbox.org"], "https://dav.mailbox.org/"),
    (
        &["posteo.de", "posteo.net", "posteo.org"],
        "https://posteo.de:8443/",
    ),
    (
        &["infomaniak.com", "ik.me", "etik.com"],
        "https://sync.infomaniak.com/",
    ),
];

/// What the user typed.
#[derive(Clone, Default)]
pub struct Asked {
    /// Their address, or the name they sign in with where a server is typed too.
    pub user: String,
    pub password: String,
    /// A name (`dav.example.com`) or a whole address. Found from `user` when it is empty.
    pub server: String,
}

/// Why nobody is signed in, when it is for the user to do something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The user's name is no address, and no server is typed.
    NoAddress,
    /// The server typed is not one, or not over HTTPS.
    NoServer,
    /// No calendar server was found there.
    NotFound,
    /// The calendars are at this server, of another organisation: it has to be typed.
    Elsewhere(String),
    Password,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::NoAddress => "This is not an address.",
            Refused::NoServer => "This is not a server Nimbra can use.",
            Refused::NotFound => "No calendars were found there.",
            Refused::Elsewhere(_) => "These calendars are at another server.",
            Refused::Password => "The server did not accept this password.",
        })
    }
}

impl std::error::Error for Refused {}

/// Who signed in, and where their calendars are. Nothing is saved yet.
pub struct Connected {
    user: String,
    password: String,
    /// The user's own page on the server (their principal), which says all the rest.
    pub(super) principal: Url,
}

impl Connected {
    /// Saves the password. `known` is every account there is: signing in to one of them again
    /// keeps its id. Blocking (keychain).
    pub fn save(self, known: &[Account]) -> Result<Saved> {
        let mut account = Account {
            id: String::new(),
            service: Service::CalDav,
            email: self.user.clone(),
            identity: None,
            region: None,
            server: Some(self.principal.to_string()),
        };
        account.id = match known.iter().find(|known| known.is_same_as(&account)) {
            Some(known) => known.id.clone(),
            None => new_account_id()?,
        };
        let user = keychain_user(&account.id)?;
        let before = match crate::secret_store::load(KEYCHAIN_SERVICE, &user) {
            Ok(password) => Some(password),
            Err(keyring_core::Error::NoEntry) => None,
            Err(error) => {
                return Err(error).context("reading the calendar's password from the keychain");
            }
        };
        let saved = Saved {
            dav: Dav::new(&account.id, self.principal, &account.email, &self.password),
            account,
            password: self.password,
            before,
        };
        if let Err(error) = crate::secret_store::save(KEYCHAIN_SERVICE, &user, &saved.password) {
            saved.undo().ok();
            return Err(error).context("saving the calendar's password to the keychain");
        }
        Ok(saved)
    }
}

/// A sign-in whose password was just saved, until it is known that it is still wanted.
pub struct Saved {
    pub account: Account,
    dav: Dav,
    password: String,
    /// The account's password before this one.
    before: Option<String>,
}

impl Saved {
    /// The account's calendars.
    pub fn open(&self) -> Box<dyn Provider> {
        Box::new(CalDav::new(
            &self.account,
            self.dav.at(self.dav.home.clone()),
        ))
    }

    /// Leaves the keychain as it was. Nothing is touched when another sign-in was saved there
    /// since. Blocking (keychain).
    pub fn undo(self) -> Result<()> {
        let user = keychain_user(&self.account.id)?;
        match crate::secret_store::load(KEYCHAIN_SERVICE, &user) {
            Ok(password) if password != self.password => return Ok(()),
            _ => {}
        }
        match &self.before {
            Some(before) => crate::secret_store::save(KEYCHAIN_SERVICE, &user, before)
                .context("saving the calendar's password to the keychain"),
            None => forget(&self.account.id),
        }
    }
}

fn keychain_user(account: &str) -> Result<String> {
    if account.is_empty() || !is_account_id(account) {
        bail!("unexpected account id");
    }
    Ok(format!("{KEYCHAIN_USER}-{account}"))
}

/// The account's sign-in, as it was saved. `SignedOut` when there is none. Blocking (keychain).
pub(super) fn saved(account: &Account) -> Result<Dav> {
    let signed_out = || SignedOut {
        account: account.id.clone(),
    };
    let password = match crate::secret_store::load(KEYCHAIN_SERVICE, &keychain_user(&account.id)?) {
        Ok(password) => password,
        Err(keyring_core::Error::NoEntry) => return Err(signed_out().into()),
        Err(error) => {
            return Err(error).context("reading the calendar's password from the keychain");
        }
    };
    let principal = account
        .server
        .as_deref()
        .and_then(|url| Url::parse(url).ok());
    let principal = principal
        .filter(|url| url.scheme() == "https")
        .ok_or_else(signed_out)?;
    Ok(Dav::new(&account.id, principal, &account.email, &password))
}

/// Deletes the account's password from this computer. Blocking (keychain).
pub(in crate::calendar) fn forget(account: &str) -> Result<()> {
    let user = keychain_user(account)?;
    crate::secret_store::forget(KEYCHAIN_SERVICE, &user);
    match crate::secret_store::load(KEYCHAIN_SERVICE, &user) {
        Err(keyring_core::Error::NoEntry) => Ok(()),
        Ok(_) => bail!("the calendar's password is still in the keychain"),
        Err(error) => Err(error).context("reading the calendar's password from the keychain"),
    }
}

/// Signs in with what the user typed. `Refused` when it is theirs to change, `Offline` when
/// nobody answered. Blocking (network).
pub fn connect(asked: &Asked) -> Result<Connected> {
    connect_with(asked, &|name| crate::dns::srv(name).unwrap_or_default())
}

fn connect_with(
    asked: &Asked,
    srv_of: &dyn Fn(&str) -> Vec<crate::dns::Service>,
) -> Result<Connected> {
    let user = asked.user.trim();
    let password = asked.password.trim();
    if user.is_empty() || user.chars().any(char::is_control) || user.len() > 320 {
        return Err(Refused::NoAddress.into());
    }
    // It has no place in a sign-in: the server would read another name.
    if user.contains(':') || password.is_empty() || password.chars().any(char::is_control) {
        return Err(Refused::Password.into());
    }
    let places = places(user, asked.server.trim(), srv_of)?;
    let is_trusted = !asked.server.trim().is_empty() || known(user).is_some();
    let mut failed: Option<anyhow::Error> = None;
    for place in places {
        let found = principal_at(&place, user, password, is_trusted);
        match found {
            Ok(principal) => {
                return Ok(Connected {
                    user: user.into(),
                    password: password.into(),
                    principal,
                });
            }
            // A server that is one and says no is the answer. One that is none is not.
            Err(error) => match error.downcast_ref::<Refused>() {
                Some(Refused::Password | Refused::Elsewhere(_)) => return Err(error),
                Some(_) => failed = Some(failed.unwrap_or(error)),
                None => failed = Some(error),
            },
        }
    }
    Err(failed.unwrap_or_else(|| Refused::NotFound.into()))
}

/// Where to ask, in order.
fn places(
    user: &str,
    server: &str,
    srv_of: &dyn Fn(&str) -> Vec<crate::dns::Service>,
) -> Result<Vec<Url>> {
    if !server.is_empty() {
        let whole = match server.contains("://") {
            true => server.to_string(),
            false => format!("https://{server}"),
        };
        let url = Url::parse(&whole).ok().filter(|url| {
            let is_named = url.host_str().is_some_and(crate::servers::is_host);
            url.scheme() == "https" && is_named && url.username().is_empty()
        });
        let mut url = url.ok_or(Refused::NoServer)?;
        url.set_fragment(None);
        url.set_query(None);
        let well_known = url.join("/.well-known/caldav")?;
        return Ok(match url.path() {
            "/" => vec![well_known, url],
            _ => vec![url, well_known],
        });
    }
    if !is_address(user) {
        return Err(Refused::NoAddress.into());
    }
    let (_, domain) = user.rsplit_once('@').ok_or(Refused::NoAddress)?;
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if let Some(url) = known(user) {
        return places(user, url, srv_of);
    }
    if !crate::servers::is_host(&domain) || domain.parse::<std::net::IpAddr>().is_ok() {
        return Err(Refused::NoAddress.into());
    }
    let own = format!("https://{domain}/.well-known/caldav");
    let named = srv_of(&format!("_caldavs._tcp.{domain}")).into_iter();
    let named: Vec<String> = named
        .map(|at| format!("https://{}:{}/.well-known/caldav", at.host, at.port))
        .collect();
    // The domain's own answer cannot be forged: a server of another organisation comes after.
    let (ours, others): (Vec<String>, Vec<String>) =
        named.into_iter().partition(|url| is_of(url, &domain, user));
    let all = ours.into_iter().chain([own]).chain(others);
    all.map(|url| Ok(Url::parse(&url)?)).collect()
}

/// The server of a provider that is known.
fn known(user: &str) -> Option<&'static str> {
    let (_, domain) = user.rsplit_once('@')?;
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let mut all = KNOWN.iter();
    all.find(|(names, _)| names.contains(&domain.as_str()))
        .map(|(_, url)| *url)
}

fn is_of(url: &str, domain: &str, user: &str) -> bool {
    let url = Url::parse(url).ok();
    let host = url.as_ref().and_then(Url::host_str).unwrap_or_default();
    is_ours(host, domain, user)
}

/// Whether `host` is of the same organisation as `other`, or as the user's address.
pub(super) fn is_ours(host: &str, other: &str, user: &str) -> bool {
    host == other || crate::tls::same_organisation(host, other, user)
}

/// The user's principal on the server at `place`.
fn principal_at(place: &Url, user: &str, password: &str, is_trusted: bool) -> Result<Url> {
    // Where it is, first, asked without a password.
    let trusted = match is_trusted {
        true => place.host_str().unwrap_or_default().to_string(),
        false => String::new(),
    };
    let place = settled(place)?;
    let host = place.host_str().unwrap_or_default().to_string();
    if !is_ours(&host, &trusted, user) {
        return Err(Refused::Elsewhere(named(&place)).into());
    }
    let ask = |url: &Url| {
        let dav = Dav::new("", url.clone(), user, password);
        let names = "<d:current-user-principal/><d:principal-URL/><d:resourcetype/>\
                     <c:calendar-home-set/>";
        dav.properties(url.path(), 0, names)
    };
    let refused = |error: anyhow::Error| match () {
        _ if error.is::<SignedOut>() => anyhow!(Refused::Password),
        _ if error.is::<crate::mail::Offline>() || error.is::<crate::mail::RateLimited>() => error,
        _ => anyhow!(Refused::NotFound),
    };
    let mut answer = ask(&place).map_err(refused);
    // Some servers only answer at their root, or say nothing of who asks elsewhere.
    let says = |answer: &Result<Vec<super::dav::Found>>| {
        let found = answer.as_ref().ok().and_then(|all| all.first());
        found.is_some_and(|found| {
            found.href_in(DAV, "current-user-principal").is_some()
                || found.href_in(CALDAV, "calendar-home-set").is_some()
        })
    };
    if !says(&answer)
        && place.path() != "/"
        && !answer
            .as_ref()
            .is_err_and(|e| e.is::<Refused>() && is_password(e))
    {
        let root = ask(&place.join("/")?);
        if says(&root) {
            answer = root;
        }
    }
    let answer = answer?;
    let found = answer.first().ok_or(Refused::NotFound)?;
    let principal = match found.href_in(DAV, "current-user-principal") {
        Some(principal) => place.join(principal)?,
        None if found.href_in(CALDAV, "calendar-home-set").is_some() => place.join(&found.href)?,
        None => return Err(Refused::NotFound.into()),
    };
    let host_there = principal.host_str().unwrap_or_default();
    if principal.scheme() != "https" || !is_ours(host_there, &host, user) {
        return Err(Refused::Elsewhere(named(&principal)).into());
    }
    Ok(principal)
}

fn is_password(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Refused>() == Some(&Refused::Password)
}

fn named(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// Where the redirects from `place` end, each over HTTPS. Asked without a password.
fn settled(place: &Url) -> Result<Url> {
    let mut at = place.clone();
    for _ in 0..=MAX_REDIRECTS {
        let answer = crate::http::direct()
            .request("PROPFIND", at.as_str())
            .timeout(std::time::Duration::from_secs(15))
            .set("User-Agent", "Nimbra")
            .set("Depth", "0")
            .call();
        let to = match &answer {
            Ok(response) if matches!(response.status(), 301 | 302 | 303 | 307 | 308) => {
                response.header("Location")
            }
            Ok(_) | Err(crate::http::Error::Status(..)) => return Ok(at),
            Err(_) => return Err(crate::mail::Offline.into()),
        };
        let mut to = to
            .and_then(|to| at.join(to).ok())
            .ok_or(Refused::NotFound)?;
        // Behind another server, some name themselves without HTTPS: the same place has it.
        if to.scheme() == "http" && to.host_str() == at.host_str() {
            let is_set = to.set_scheme("https").is_ok() && to.set_port(at.port()).is_ok();
            if !is_set {
                return Err(Refused::NotFound.into());
            }
        }
        if to.scheme() != "https" {
            return Err(Refused::NotFound.into());
        }
        at = to;
    }
    Err(Refused::NotFound.into())
}

#[cfg(test)]
#[path = "signin_tests.rs"]
mod tests;
