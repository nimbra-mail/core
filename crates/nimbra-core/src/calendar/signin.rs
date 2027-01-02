//! Signing in to a calendar in the browser: OAuth's authorization code with PKCE (S256) and a
//! random `state`, back to a listener on this computer alone (127.0.0.1 and ::1).
//!
//! It is apart from the mail's sign-in: it asks for the calendar and nothing else, an account
//! may have one without the other, and forgetting one here leaves the other. (Microsoft knows
//! both as one app, unless the calendar has a client of its own: consent withdrawn there ends
//! both.) The refresh token is in the system keychain under the account's id; access tokens stay in memory; neither is
//! ever logged or put in an error.
//!
//! Google and Zoho give a desktop app a "secret" anyone can read from it: it protects
//! nothing, and PKCE does.
//!
//! What came back is saved only once the app says so (`SignedIn::save`): a sign-in given up
//! at the last moment leaves nothing. An account's sign-in is one `Tokens` in the whole
//! process, so it is renewed by one at a time, and never saved again once it was forgotten.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::gmail::{oauth_setting, pkce_challenge, random_token, respond, respond_page};
use crate::mail::{Offline, SignedOut, is_account_id, is_address, new_account_id};
use crate::signin_page::Outcome;

const KEYCHAIN_SERVICE: &str = "nimbra";
const KEYCHAIN_USER: &str = "calendar-refresh-token";
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Zoho takes the sign-in back only at the exact address its client was registered with.
const ZOHO_PORT: u16 = 47180;

const GOOGLE_SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly",
];
/// Making and deleting calendars, and when guests are busy without what they do: asked for
/// too, and the rest works without them.
const GOOGLE_MORE_SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/calendar.calendars",
    "https://www.googleapis.com/auth/calendar.events.freebusy",
];
const MICROSOFT_SCOPE: &str =
    "https://graph.microsoft.com/Calendars.ReadWrite offline_access openid email profile";
const ZOHO_SCOPE: &str = "ZohoCalendar.calendar.READ,ZohoCalendar.calendar.CREATE,\
                          ZohoCalendar.calendar.DELETE,ZohoCalendar.event.ALL,\
                          ZohoCalendar.freebusy.READ,AaaServer.profile.READ";
/// How long the browser may take to say what it came back with.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Where Zoho keeps an account: each region has servers of its own, and an account's sign-in
/// goes to its region's alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ZohoRegion {
    #[default]
    Us,
    Eu,
    In,
    Au,
    Jp,
    Ca,
    Sa,
    Uk,
    Ae,
    Sg,
    /// Its second region in India (`zohohq.in`).
    Inec,
}

impl ZohoRegion {
    const ALL: [ZohoRegion; 11] = [
        ZohoRegion::Us,
        ZohoRegion::Eu,
        ZohoRegion::In,
        ZohoRegion::Au,
        ZohoRegion::Jp,
        ZohoRegion::Ca,
        ZohoRegion::Sa,
        ZohoRegion::Uk,
        ZohoRegion::Ae,
        ZohoRegion::Sg,
        ZohoRegion::Inec,
    ];

    /// As the redirect names it (`location`).
    fn code(self) -> &'static str {
        match self {
            ZohoRegion::Us => "us",
            ZohoRegion::Eu => "eu",
            ZohoRegion::In => "in",
            ZohoRegion::Au => "au",
            ZohoRegion::Jp => "jp",
            ZohoRegion::Ca => "ca",
            ZohoRegion::Sa => "sa",
            ZohoRegion::Uk => "uk",
            ZohoRegion::Ae => "ae",
            ZohoRegion::Sg => "sg",
            ZohoRegion::Inec => "inec",
        }
    }

    fn accounts(self) -> &'static str {
        match self {
            ZohoRegion::Us => "accounts.zoho.com",
            ZohoRegion::Eu => "accounts.zoho.eu",
            ZohoRegion::In => "accounts.zoho.in",
            ZohoRegion::Au => "accounts.zoho.com.au",
            ZohoRegion::Jp => "accounts.zoho.jp",
            ZohoRegion::Ca => "accounts.zohocloud.ca",
            ZohoRegion::Sa => "accounts.zoho.sa",
            ZohoRegion::Uk => "accounts.zoho.uk",
            ZohoRegion::Ae => "accounts.zoho.ae",
            ZohoRegion::Sg => "accounts.zoho.sg",
            ZohoRegion::Inec => "accounts.zohohq.in",
        }
    }

    pub(super) fn calendar(self) -> &'static str {
        match self {
            ZohoRegion::Us => "calendar.zoho.com",
            ZohoRegion::Eu => "calendar.zoho.eu",
            ZohoRegion::In => "calendar.zoho.in",
            ZohoRegion::Au => "calendar.zoho.com.au",
            ZohoRegion::Jp => "calendar.zoho.jp",
            ZohoRegion::Ca => "calendar.zohocloud.ca",
            ZohoRegion::Sa => "calendar.zoho.sa",
            ZohoRegion::Uk => "calendar.zoho.uk",
            ZohoRegion::Ae => "calendar.zoho.ae",
            ZohoRegion::Sg => "calendar.zoho.sg",
            ZohoRegion::Inec => "calendar.zohohq.in",
        }
    }

    /// The region the browser came back from: its accounts server and its `location`, which
    /// Zoho says both or the second alone. The code goes there, so it has to be one of these,
    /// and the two have to agree.
    fn of(callback: &str) -> Result<Self> {
        let url = url::Url::parse(callback)?;
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let known = |is: &dyn Fn(ZohoRegion) -> bool| {
            Self::ALL
                .into_iter()
                .find(|region| is(*region))
                .ok_or_else(|| {
                    anyhow!("Zoho keeps this account in a region Nimbra does not know yet.")
                })
        };
        let server = param("accounts-server")
            .map(|named| {
                let named = url::Url::parse(&named).ok();
                let host = named.as_ref().and_then(|url| url.host_str());
                known(&|region| host == Some(region.accounts()))
            })
            .transpose()?;
        let location = param("location")
            .map(|named| known(&|region| named.eq_ignore_ascii_case(region.code())))
            .transpose();
        match (server, location) {
            (Some(server), Ok(Some(location))) if server != location => {
                bail!("Zoho named two regions for this account.")
            }
            (Some(server), _) => Ok(server),
            (None, location) => Ok(location?.unwrap_or_default()),
        }
    }
}

/// Who keeps the calendars.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Service {
    Google,
    Microsoft,
    Zoho,
    /// Any server that speaks CalDAV: iCloud, Fastmail, Nextcloud, one's own. Signed in to
    /// with a password (`caldav::connect`) and not in the browser.
    CalDav,
}

impl Service {
    pub const ALL: [Service; 4] = [
        Service::Google,
        Service::Microsoft,
        Service::Zoho,
        Service::CalDav,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Service::Google => "Google",
            Service::Microsoft => "Microsoft",
            Service::Zoho => "Zoho",
            Service::CalDav => "CalDAV",
        }
    }
}

/// A connected account, as the app saves it: nothing in it is secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Ours, in hex. Its refresh token is kept under it.
    pub id: String,
    pub service: Service,
    pub email: String,
    /// The provider's own name for who signed in, where an address does not say it: two
    /// Microsoft accounts can have one address, and an address can change hands.
    #[serde(default)]
    pub identity: Option<String>,
    /// Only Zoho has them.
    #[serde(default)]
    pub region: Option<ZohoRegion>,
    /// Only CalDAV has one: the address of the user's own page there (their principal).
    #[serde(default)]
    pub server: Option<String>,
}

impl Account {
    /// The same person's account at the same provider: by the provider's own name for them,
    /// or by address where it gives none. At Microsoft an address is no one's alone. At a CalDAV
    /// server it is by the page it gives and the name signed in with: some give everyone the
    /// same page.
    pub fn is_same_as(&self, other: &Account) -> bool {
        if self.service == Service::CalDav {
            let is_named = match self.email.contains('@') {
                true => self.email.eq_ignore_ascii_case(&other.email),
                false => self.email == other.email,
            };
            return other.service == Service::CalDav && self.server == other.server && is_named;
        }
        self.service == other.service
            && match (&self.identity, &other.identity) {
                (None, None) => {
                    self.service != Service::Microsoft
                        && self.email.eq_ignore_ascii_case(&other.email)
                }
                (one, other) => one == other,
            }
    }
}

/// Nimbra as the provider knows it.
#[derive(Clone)]
pub struct Config {
    service: Service,
    client_id: String,
    client_secret: Option<String>,
}

impl Config {
    /// The client from the environment, then `~/.config/nimbra/oauth.env`, then the one a
    /// release was built with. `None` when there is none.
    ///
    /// Google's is a client of its own (`NIMBRA_GOOGLE_CALENDAR_CLIENT_ID`), as Google
    /// reviews and limits a client by all it may ask for. Microsoft's is the mail's unless
    /// the calendar has its own.
    pub fn load(service: Service) -> Option<Self> {
        let (id, secret) = match service {
            Service::Google => (
                oauth_setting("NIMBRA_GOOGLE_CALENDAR_CLIENT_ID")?,
                Some(oauth_setting("NIMBRA_GOOGLE_CALENDAR_CLIENT_SECRET")?),
            ),
            Service::Microsoft => (
                oauth_setting("NIMBRA_MICROSOFT_CALENDAR_CLIENT_ID")
                    .or_else(|| oauth_setting("NIMBRA_MICROSOFT_CLIENT_ID"))?,
                None,
            ),
            Service::Zoho => (
                oauth_setting("NIMBRA_ZOHO_CLIENT_ID")?,
                Some(oauth_setting("NIMBRA_ZOHO_CLIENT_SECRET")?),
            ),
            Service::CalDav => return None,
        };
        Self::new(service, &id, secret.as_deref())
    }

    pub fn new(service: Service, client_id: &str, client_secret: Option<&str>) -> Option<Self> {
        let client_id = client_id.trim();
        // It has no sign-in in the browser.
        if client_id.is_empty() || service == Service::CalDav {
            return None;
        }
        Some(Self {
            service,
            client_id: client_id.to_string(),
            client_secret: client_secret
                .map(str::trim)
                .filter(|secret| !secret.is_empty())
                .map(String::from),
        })
    }

    fn token_url(&self, region: Option<ZohoRegion>) -> String {
        match self.service {
            Service::Google => "https://oauth2.googleapis.com/token".into(),
            Service::Microsoft => {
                "https://login.microsoftonline.com/common/oauth2/v2.0/token".into()
            }
            Service::Zoho => format!(
                "https://{}/oauth/v2/token",
                region.unwrap_or_default().accounts()
            ),
            Service::CalDav => String::new(),
        }
    }

    fn page_url(
        &self,
        redirect_uri: &str,
        verifier: &str,
        state: &str,
        hint: Option<&str>,
    ) -> Result<String> {
        let challenge = pkce_challenge(verifier);
        let google_scope = [GOOGLE_SCOPES, GOOGLE_MORE_SCOPES].concat().join(" ");
        let (page, scope, more): (&str, &str, &[(&str, &str)]) = match self.service {
            Service::Google => (
                "https://accounts.google.com/o/oauth2/v2/auth",
                &google_scope,
                &[("access_type", "offline"), ("prompt", "consent")],
            ),
            Service::Microsoft => (
                "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
                MICROSOFT_SCOPE,
                &[("response_mode", "query"), ("prompt", "select_account")],
            ),
            Service::Zoho => (
                "https://accounts.zoho.com/oauth/v2/auth",
                ZOHO_SCOPE,
                &[("access_type", "offline"), ("prompt", "consent")],
            ),
            Service::CalDav => bail!("CalDAV has no sign-in in the browser"),
        };
        let mut url = url::Url::parse(page)?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", scope)
            .append_pair("state", state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .extend_pairs(more);
        if self.service != Service::Zoho
            && let Some(hint) = hint.filter(|hint| is_address(hint))
        {
            url.query_pairs_mut().append_pair("login_hint", hint);
        }
        Ok(url.into())
    }

    fn ask(&self, region: Option<ZohoRegion>, form: &[(&str, &str)]) -> Result<Reply> {
        let mut form = form.to_vec();
        form.push(("client_id", &self.client_id));
        if let Some(secret) = &self.client_secret {
            form.push(("client_secret", secret));
        }
        let name = self.service.name();
        let (status, body) = match crate::http::direct()
            .post(&self.token_url(region))
            .timeout(HTTP_TIMEOUT)
            .set("Accept", "application/json")
            .send_form(&form)
        {
            Ok(response) => (response.status(), response.into_string()),
            Err(crate::http::Error::Status(status, response)) => (status, response.into_string()),
            Err(_) => return Err(Offline.into()),
        };
        if status >= 500 {
            return Err(anyhow!(Offline).context(format!("{name} failed ({status})")));
        }
        let body = body.map_err(|_| anyhow!(Offline))?;
        let reply: Reply = serde_json::from_str(&body)
            .map_err(|_| anyhow!("{name}'s answer to the sign-in was not readable ({status})"))?;
        // Zoho answers a refusal with 200 and `invalid_code`, a revoked sign-in included.
        match reply.error.as_deref() {
            Some("invalid_grant" | "invalid_code" | "invalid_token") => Err(SignedOut {
                account: String::new(),
            }
            .into()),
            Some(error) => bail!("{name} refused the sign-in ({})", super::api::code(error)),
            None if reply.access_token.is_empty() => bail!("{name} did not return a sign-in"),
            None => Ok(reply),
        }
    }
}

#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    access_token: String,
    #[serde(default = "an_hour")]
    expires_in: u64,
    refresh_token: Option<String>,
    id_token: Option<String>,
    scope: Option<String>,
    error: Option<String>,
}

fn an_hour() -> u64 {
    3600
}

fn keychain_user(account: &str) -> Result<String> {
    if account.is_empty() || !is_account_id(account) {
        bail!("unexpected account id");
    }
    Ok(format!("{KEYCHAIN_USER}-{account}"))
}

fn stored_refresh_token(account: &str) -> Result<Option<String>> {
    match crate::secret_store::load(KEYCHAIN_SERVICE, &keychain_user(account)?) {
        Ok(token) => Ok(Some(token)),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(error) => Err(error).context("reading the calendar's sign-in from the keychain"),
    }
}

fn store_refresh_token(account: &str, token: &str) -> Result<()> {
    crate::secret_store::save(KEYCHAIN_SERVICE, &keychain_user(account)?, token)
        .context("saving the calendar's sign-in to the keychain")
}

/// Every account signed in, by its id. Held while the keychain is read or written, so that
/// a sign-in being forgotten is not saved again by one that was renewing it.
static SIGNED_IN: Mutex<BTreeMap<String, Arc<Tokens>>> = Mutex::new(BTreeMap::new());

fn signed_in() -> MutexGuard<'static, BTreeMap<String, Arc<Tokens>>> {
    SIGNED_IN.lock().unwrap_or_else(|gone| gone.into_inner())
}

fn delete_refresh_token(account: &str) -> Result<()> {
    crate::secret_store::forget(KEYCHAIN_SERVICE, &keychain_user(account)?);
    match stored_refresh_token(account)? {
        Some(_) => bail!("the calendar's sign-in is still in the keychain"),
        None => Ok(()),
    }
}

/// Deletes the account's sign-in from this computer, for good: one being renewed is not
/// saved again. Blocking (keychain).
pub fn forget(account: &str) -> Result<()> {
    let mut signed_in = signed_in();
    if let Some(tokens) = signed_in.remove(account) {
        tokens.held.lock().unwrap().ended = true;
    }
    // It has one of them.
    let password = super::caldav::signin::forget(account);
    delete_refresh_token(account).and(password)
}

/// A calendar's sign-in: hands out access tokens, renewed a minute before they run out.
pub struct Tokens {
    config: Config,
    account: String,
    region: Option<ZohoRegion>,
    /// Held while renewing, so that two threads never renew at once.
    renewing: Mutex<()>,
    held: Mutex<Held>,
}

struct Held {
    refresh: String,
    access: Option<(String, SystemTime)>,
    /// Which sign-in this is: signing in again makes the next one, and what the one before
    /// was renewed to is dropped.
    sign_in: u64,
    /// The account was forgotten.
    ended: bool,
}

impl Held {
    fn take_access(&mut self, reply: &Reply) {
        let good_for = Duration::from_secs(reply.expires_in.min(86_400).saturating_sub(60));
        self.access = Some((reply.access_token.clone(), SystemTime::now() + good_for));
    }
}

impl Tokens {
    /// The sign-in saved for `account`. `SignedOut` when there is none. Blocking (keychain).
    pub fn saved(config: Config, account: &Account) -> Result<Arc<Self>> {
        let mut signed_in = signed_in();
        if let Some(tokens) = signed_in.get(&account.id) {
            return Ok(tokens.clone());
        }
        let refresh = stored_refresh_token(&account.id)?.ok_or_else(|| SignedOut {
            account: account.id.clone(),
        })?;
        let tokens = Arc::new(Self::new(config, account, refresh));
        signed_in.insert(account.id.clone(), tokens.clone());
        Ok(tokens)
    }

    fn new(config: Config, account: &Account, refresh: String) -> Self {
        Tokens {
            config,
            account: account.id.clone(),
            region: account.region,
            renewing: Mutex::new(()),
            held: Mutex::new(Held {
                refresh,
                access: None,
                sign_in: 0,
                ended: false,
            }),
        }
    }

    /// Undoes a sign-in: `refresh` is the one before it. Blocking (keychain).
    fn go_back_to(&self, refresh: String) -> Result<()> {
        let _signed_in = signed_in();
        let mut held = self.held.lock().unwrap();
        if held.ended {
            return Ok(());
        }
        store_refresh_token(&self.account, &refresh)?;
        held.refresh = refresh;
        held.access = None;
        held.sign_in += 1;
        Ok(())
    }

    fn signed_out(&self) -> anyhow::Error {
        SignedOut {
            account: self.account.clone(),
        }
        .into()
    }

    fn cached(&self) -> Option<String> {
        let held = self.held.lock().unwrap();
        let (token, expiry) = held.access.as_ref()?;
        (SystemTime::now() < *expiry && !held.ended).then(|| token.clone())
    }

    /// An access token good for at least a minute. Blocking (network when it is renewed).
    pub(super) fn access(&self) -> Result<String> {
        if let Some(token) = self.cached() {
            return Ok(token);
        }
        let _one_at_a_time = self
            .renewing
            .lock()
            .unwrap_or_else(|gone| gone.into_inner());
        if let Some(token) = self.cached() {
            return Ok(token);
        }
        let (refresh, sign_in) = {
            let held = self.held.lock().unwrap();
            if held.ended {
                return Err(self.signed_out());
            }
            (held.refresh.clone(), held.sign_in)
        };
        let renewed = crate::oauth::renew(
            &refresh,
            || stored_refresh_token(&self.account),
            || self.forget_refused(sign_in),
            |token| {
                self.config.ask(
                    self.region,
                    &[("grant_type", "refresh_token"), ("refresh_token", token)],
                )
            },
        );
        let mut signed_in = signed_in();
        let mut held = self.held.lock().unwrap();
        if held.ended {
            return Err(self.signed_out());
        }
        if held.sign_in != sign_in {
            // Signed in again meanwhile: that is the sign-in to use.
            let token = held.access.as_ref().map(|(token, _)| token.clone());
            return token.ok_or_else(|| anyhow!(Offline).context("signed in again meanwhile"));
        }
        let (reply, changed) = match renewed {
            Ok(renewed) => renewed,
            Err(error) if error.is::<SignedOut>() => {
                held.ended = true;
                signed_in.remove(&self.account);
                return Err(self.signed_out());
            }
            Err(error) => return Err(error),
        };
        if let Some(changed) = changed {
            held.refresh = changed;
        }
        if let Some(new) = reply
            .refresh_token
            .as_ref()
            .filter(|new| !new.is_empty() && **new != held.refresh)
        {
            held.refresh.clone_from(new);
            if store_refresh_token(&self.account, new).is_err() {
                eprintln!("nimbra: could not save the renewed calendar sign-in");
            }
        }
        held.take_access(&reply);
        Ok(reply.access_token)
    }

    /// The provider took the sign-in back: it is deleted, unless there is a newer one.
    fn forget_refused(&self, sign_in: u64) {
        let _saving = signed_in();
        if self.held.lock().unwrap().sign_in == sign_in
            && let Err(error) = delete_refresh_token(&self.account)
        {
            eprintln!("nimbra: {error:#}");
        }
    }

    /// Drops an access token the provider refused, so the next one is new.
    pub(super) fn refused(&self, token: &str) {
        let mut held = self.held.lock().unwrap();
        if held.access.as_ref().is_some_and(|(kept, _)| kept == token) {
            held.access = None;
        }
    }

    /// A sign-in that holds `access` and saves nothing, for tests.
    #[cfg(test)]
    pub(super) fn holding(service: Service, access: &str) -> Arc<Self> {
        let account = Account {
            id: "abc123".into(),
            service,
            email: "ana@example.com".into(),
            identity: None,
            region: None,
            server: None,
        };
        let config = Config::new(service, "client", Some("known")).unwrap();
        let tokens = Tokens::new(config, &account, "refresh".into());
        tokens.held.lock().unwrap().access =
            Some((access.into(), SystemTime::now() + Duration::from_secs(3600)));
        Arc::new(tokens)
    }
}

/// Who signed in, and with what: nothing of it is saved yet. Dropped, it is as if they had
/// not.
pub struct SignedIn {
    config: Config,
    email: String,
    identity: Option<String>,
    region: Option<ZohoRegion>,
    refresh: String,
    reply: Reply,
}

impl SignedIn {
    /// Saves the sign-in. `known` is every account there is: signing in to one of them again
    /// keeps its id. Blocking (keychain).
    pub fn save(self, known: &[Account]) -> Result<(Account, Arc<Tokens>)> {
        let account = self.account(known)?;
        let tokens = self.store(&account)?;
        Ok((account, tokens))
    }

    /// Saves the sign-in, then the account with `keep`. When that fails the keychain is left as
    /// it was: with the sign-in there was before, or none. Blocking (keychain).
    pub fn save_and<T, E: From<anyhow::Error>>(
        self,
        known: &[Account],
        keep: impl FnOnce(&Account) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let account = self.account(known)?;
        let before = stored_refresh_token(&account.id)?;
        let tokens = self.store(&account)?;
        let kept = keep(&account);
        if kept.is_err() {
            match before {
                Some(before) => tokens.go_back_to(before),
                None => forget(&account.id),
            }
            .ok();
        }
        kept
    }

    /// The account signed in to: one of `known`, or a new one.
    fn account(&self, known: &[Account]) -> Result<Account> {
        let mut account = Account {
            id: String::new(),
            service: self.config.service,
            email: self.email.clone(),
            identity: self.identity.clone(),
            region: self.region,
            server: None,
        };
        account.id = match known.iter().find(|known| known.is_same_as(&account)) {
            Some(known) => known.id.clone(),
            None => new_account_id()?,
        };
        Ok(account)
    }

    fn store(self, account: &Account) -> Result<Arc<Tokens>> {
        let mut signed_in = signed_in();
        store_refresh_token(&account.id, &self.refresh)?;
        let tokens = signed_in
            .entry(account.id.clone())
            .or_insert_with(|| Arc::new(Tokens::new(self.config, account, self.refresh.clone())))
            .clone();
        let mut held = tokens.held.lock().unwrap();
        held.refresh = self.refresh;
        held.sign_in += 1;
        held.take_access(&self.reply);
        drop(held);
        Ok(tokens)
    }
}

/// A sign-in in progress in a browser the app runs itself (iOS: `ASWebAuthenticationSession`),
/// which hands back the address it was sent to.
pub struct Authorization {
    config: Config,
    redirect_uri: String,
    verifier: String,
    state: String,
}

/// A sign-in in progress: the browser is at the provider and this waits for it.
pub struct SignIn {
    listeners: Vec<TcpListener>,
    authorization: Authorization,
}

/// 127.0.0.1 and, where this computer has it, ::1 on the same port: "localhost" is either,
/// and another program listening on one of them would be handed the browser.
fn listen(port: u16) -> Result<Vec<TcpListener>> {
    let tries = if port == 0 { 5 } else { 1 };
    let mut taken = None;
    for _ in 0..tries {
        let v4 =
            TcpListener::bind(("127.0.0.1", port)).context("opening a local port for sign-in")?;
        let given = v4.local_addr()?.port();
        let mut listeners = vec![v4];
        match TcpListener::bind(("::1", given)) {
            Ok(v6) => listeners.push(v6),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                taken = Some(error);
                continue;
            }
            Err(_) => {}
        }
        for listener in &listeners {
            listener.set_nonblocking(true)?;
        }
        return Ok(listeners);
    }
    Err(taken.map_or_else(|| anyhow!("no local port"), anyhow::Error::from))
        .context("another program uses the port the sign-in comes back to")
}

/// A program that opened the local port, and what it said so far. A browser opens a few and
/// speaks on one: none is waited for.
struct Visitor {
    stream: TcpStream,
    read: Vec<u8>,
    until: Instant,
}

impl Visitor {
    fn new(stream: TcpStream) -> Option<Self> {
        stream.set_nonblocking(true).ok()?;
        Some(Visitor {
            stream,
            read: Vec::new(),
            until: Instant::now() + REQUEST_TIMEOUT,
        })
    }

    /// The first line of what it asks, once it is all there. `Err` when it left, said too
    /// much, or took too long.
    fn first_line(&mut self) -> Result<Option<String>, ()> {
        let mut some = [0; 1024];
        loop {
            match (&self.stream).read(&mut some) {
                Ok(0) => return Err(()),
                Ok(count) => self.read.extend_from_slice(&some[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return Err(()),
            }
            if self.read.len() > 8 * 1024 {
                return Err(());
            }
        }
        if let Some(end) = self.read.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8(self.read[..end].to_vec());
            return line.map(Some).map_err(drop);
        }
        match Instant::now() < self.until {
            true => Ok(None),
            false => Err(()),
        }
    }
}

impl Authorization {
    /// Returns the page to open, with `hint` (an address) filled in where the provider takes
    /// one. The browser comes back to `redirect_uri`, the app's own address.
    pub fn start(config: Config, redirect_uri: &str, hint: Option<&str>) -> Result<(Self, String)> {
        let (verifier, state) = (random_token()?, random_token()?);
        let url = config.page_url(redirect_uri, &verifier, &state, hint)?;
        let redirect_uri = redirect_uri.to_string();
        Ok((
            Authorization {
                config,
                redirect_uri,
                verifier,
                state,
            },
            url,
        ))
    }

    /// Asks the provider for the sign-in with `callback`, the address the browser came back
    /// to, which `SignedIn::save` keeps. Blocking (network).
    pub fn finish(self, callback: &str) -> Result<SignedIn> {
        let service = self.config.service.name();
        let code = crate::oauth::code(&self.redirect_uri, callback, &self.state, service)?;
        self.exchange(callback, &code)
    }

    fn exchange(self, callback: &str, code: &str) -> Result<SignedIn> {
        let name = self.config.service.name();
        let region = match self.config.service {
            Service::Zoho => Some(ZohoRegion::of(callback)?),
            _ => None,
        };
        let reply = self
            .config
            .ask(
                region,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", &self.redirect_uri),
                    ("code_verifier", &self.verifier),
                ],
            )
            // Nothing was signed in yet that could be signed out.
            .map_err(|error| match error.is::<SignedOut>() {
                true => anyhow!("{name} did not accept the sign-in. Please try again."),
                false => error,
            })?;
        if self.config.service == Service::Google && !allows(reply.scope.as_deref()) {
            return Err(super::Unticked.into());
        }
        let refresh = reply
            .refresh_token
            .clone()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| anyhow!("{name} did not return a long-lived sign-in"))?;
        let (email, identity) = self.who(&reply, region)?;
        Ok(SignedIn {
            config: self.config,
            email,
            identity,
            region,
            refresh,
            reply,
        })
    }

    /// The address that signed in, and the provider's own name for it.
    fn who(&self, reply: &Reply, region: Option<ZohoRegion>) -> Result<(String, Option<String>)> {
        let token = &reply.access_token;
        let service = self.config.service.name();
        let get = |url: &str, authorization: String| -> Result<serde_json::Value> {
            crate::http::direct()
                .get(url)
                .timeout(HTTP_TIMEOUT)
                .set("Accept", "application/json")
                .set("Authorization", &authorization)
                .call()
                .map_err(|error| match error {
                    crate::http::Error::Status(status @ 400..500, _) => {
                        anyhow!("{service} did not let Nimbra see the calendar ({status}).")
                    }
                    _ => anyhow!(Offline),
                })?
                .into_json()
                .map_err(|_| anyhow!(Offline))
        };
        let (email, identity) = match self.config.service {
            // The calendar every Google account has is named by its address.
            Service::Google => {
                let primary = get(
                    "https://www.googleapis.com/calendar/v3/users/me/calendarList/primary",
                    format!("Bearer {token}"),
                )?;
                (primary["id"].as_str().map(String::from), None)
            }
            Service::Microsoft => {
                let id_token = reply.id_token.as_deref().unwrap_or_default();
                let signed_in = crate::microsoft::identity_from_id_token(id_token)?;
                if signed_in.subject.is_none() {
                    return Err(anyhow!("Microsoft did not say who signed in."));
                }
                (Some(signed_in.email), signed_in.subject)
            }
            Service::Zoho => {
                let user = get(
                    &format!(
                        "https://{}/oauth/user/info",
                        region.unwrap_or_default().accounts()
                    ),
                    format!("Zoho-oauthtoken {token}"),
                )?;
                let id = match &user["ZUID"] {
                    serde_json::Value::String(id) => Some(id.clone()),
                    serde_json::Value::Number(id) => Some(id.to_string()),
                    _ => None,
                };
                (user["Email"].as_str().map(String::from), id)
            }
            Service::CalDav => bail!("CalDAV has no sign-in in the browser"),
        };
        let email = email.filter(|email| is_address(email)).ok_or_else(|| {
            anyhow!(
                "{} did not say which address signed in.",
                self.config.service.name()
            )
        })?;
        Ok((email, identity))
    }
}

impl SignIn {
    /// Starts listening. Returns the page to open in the browser, with `hint` (an address)
    /// filled in where the provider takes one.
    pub fn start(config: Config, hint: Option<&str>) -> Result<(Self, String)> {
        let port = match config.service {
            Service::Zoho => ZOHO_PORT,
            _ => 0,
        };
        let listeners = listen(port)?;
        let port = listeners[0].local_addr()?.port();
        let redirect_uri = match config.service {
            Service::Google => format!("http://127.0.0.1:{port}"),
            _ => format!("http://localhost:{port}"),
        };
        let (authorization, url) = Authorization::start(config, &redirect_uri, hint)?;
        Ok((
            SignIn {
                listeners,
                authorization,
            },
            url,
        ))
    }

    /// Waits for the browser to come back, for five minutes or until `cancelled`, and asks
    /// the provider for the sign-in, which `SignedIn::save` keeps. The page in the browser
    /// says how it went once that is known. Blocking.
    pub fn finish(self, cancelled: &dyn Fn() -> bool) -> Result<SignedIn> {
        let (callback, browser) = self.wait(cancelled)?;
        let refused = url::Url::parse(&callback)
            .is_ok_and(|url| url.query_pairs().any(|(key, _)| key == "error"));
        let signed_in = self.authorization.finish(&callback);
        respond_page(
            &browser,
            match &signed_in {
                Ok(_) if cancelled() => Outcome::Cancelled,
                Ok(_) => Outcome::Connected,
                Err(_) if refused => Outcome::Cancelled,
                Err(_) => Outcome::Failed,
            },
        );
        signed_in
    }

    /// The address the browser came back to, and the browser, waiting for its page.
    fn wait(&self, cancelled: &dyn Fn() -> bool) -> Result<(String, TcpStream)> {
        let deadline = Instant::now() + SIGN_IN_TIMEOUT;
        let mut visitors: Vec<Visitor> = Vec::new();
        loop {
            if cancelled() {
                bail!("Sign-in was cancelled.");
            }
            if Instant::now() > deadline {
                bail!("Sign-in timed out. Please try again.");
            }
            for listener in &self.listeners {
                while let Ok((stream, _)) = listener.accept() {
                    visitors.extend(Visitor::new(stream));
                }
            }
            let mut waiting = Vec::new();
            for mut visitor in visitors {
                match visitor.first_line() {
                    Ok(Some(line)) => {
                        let stream = visitor.stream;
                        if stream.set_nonblocking(false).is_ok()
                            && let Some(callback) = self.callback(&stream, &line)
                        {
                            return Ok((callback, stream));
                        }
                    }
                    Ok(None) => waiting.push(visitor),
                    Err(()) => {}
                }
            }
            visitors = waiting;
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The address a request came back to. Anything but the sign-in coming back is answered
    /// 404 and ignored.
    fn callback(&self, stream: &TcpStream, line: &str) -> Option<String> {
        let target = line
            .strip_prefix("GET ")
            .and_then(|rest| rest.split_whitespace().next())?;
        let callback = format!("{}{target}", self.authorization.redirect_uri);
        let url = url::Url::parse(&callback).ok()?;
        let state = url.query_pairs().find(|(key, _)| key == "state");
        if url.path() != "/" || state.is_none_or(|(_, state)| state != self.authorization.state) {
            respond(stream, "404 Not Found", "Not found.");
            return None;
        }
        Some(callback)
    }
}

/// Google lets the user untick what an app asks for: both of `GOOGLE_SCOPES` are needed, and not
/// `GOOGLE_MORE_SCOPES`.
fn allows(granted: Option<&str>) -> bool {
    granted.is_some_and(|granted| {
        GOOGLE_SCOPES
            .iter()
            .all(|scope| granted.split_whitespace().any(|given| given == *scope))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetching::serve::{Reply, Server};
    use base64::Engine as _;
    use serde_json::json;
    use std::io::{BufRead as _, BufReader, Write as _};

    fn config(service: Service) -> Config {
        Config::new(service, "client", Some("known")).unwrap()
    }

    fn account(service: Service, id: &str) -> Account {
        Account {
            id: id.into(),
            service,
            email: "ana@example.com".into(),
            identity: None,
            region: None,
            server: None,
        }
    }

    fn started(service: Service) -> SignIn {
        SignIn {
            listeners: listen(0).unwrap(),
            authorization: authorized(service),
        }
    }

    fn authorized(service: Service) -> Authorization {
        Authorization {
            config: config(service),
            redirect_uri: "http://localhost:1".into(),
            verifier: "v".repeat(43),
            state: "s1".into(),
        }
    }

    fn param(url: &str, name: &str) -> Option<String> {
        url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    #[test]
    fn each_page_asks_for_the_calendar_alone_and_carries_no_secret() {
        for service in [Service::Google, Service::Microsoft, Service::Zoho] {
            let url = config(service)
                .page_url(
                    "http://localhost:1",
                    "verifier",
                    "s1",
                    Some("ana@example.com"),
                )
                .unwrap();
            assert!(!url.contains("known"), "{url}");
            let scope = param(&url, "scope").unwrap().to_ascii_lowercase();
            assert!(scope.contains("calendar"), "{scope}");
            assert!(!scope.contains("mail."), "{scope}");
            assert_eq!(param(&url, "code_challenge_method").unwrap(), "S256");
            assert_eq!(param(&url, "state").unwrap(), "s1");
        }
    }

    #[test]
    fn google_with_a_box_left_unticked_is_refused() {
        let all = GOOGLE_SCOPES.join(" ");
        assert!(allows(Some(&all)));
        assert!(!allows(Some(GOOGLE_SCOPES[0])));
        assert!(!allows(None));
        let server = Server::start(&["oauth2.googleapis.com"]);
        server.handle(|_| {
            Some(Reply::json(
                200,
                &serde_json::json!({"access_token": "a", "refresh_token": "r",
                    "expires_in": 3600, "scope": GOOGLE_SCOPES[0]}),
            ))
        });
        let refused = authorized(Service::Google).exchange("http://localhost:1/?code=c", "c");
        assert!(refused.err().unwrap().is::<super::super::Unticked>());
        // Making calendars and seeing when guests are busy are asked for, and can be left out.
        let url = config(Service::Google).page_url("http://localhost:1", "v", "s1", None);
        let asked = param(&url.unwrap(), "scope").unwrap();
        assert_eq!(asked, format!("{all} {}", GOOGLE_MORE_SCOPES.join(" ")));
    }

    #[test]
    fn an_app_that_runs_the_browser_gives_its_own_address_and_no_other_is_taken_back() {
        let redirect = "com.googleusercontent.apps.test:/oauth2redirect";
        let public = Config::new(Service::Google, "client", None).unwrap();
        let hint = Some("ana@example.com");
        let (waiting, page) = Authorization::start(public.clone(), redirect, hint).unwrap();
        assert_eq!(param(&page, "redirect_uri").unwrap(), redirect);
        assert_eq!(param(&page, "login_hint").as_deref(), hint);
        assert_eq!(param(&page, "state").unwrap(), waiting.state);
        assert!(param(&page, "client_secret").is_none());
        // Refused before anything is asked of the provider.
        for back in [
            format!("{redirect}?code=c&state=another"),
            format!(
                "com.evil.app:/oauth2redirect?code=c&state={}",
                waiting.state
            ),
        ] {
            let (mut waiting, _) = Authorization::start(public.clone(), redirect, None).unwrap();
            waiting.state = param(&page, "state").unwrap();
            assert!(waiting.finish(&back).is_err());
        }
    }

    #[test]
    fn zohos_code_goes_to_one_of_zohos_servers_only() {
        let region = |query: &str| {
            ZohoRegion::of(&format!("http://localhost:47180/?code=c&state=s1{query}"))
        };
        let server = "&accounts-server=https%3A%2F%2Faccounts.zoho";
        assert_eq!(region(&format!("{server}.eu")).unwrap(), ZohoRegion::Eu);
        assert_eq!(
            region(&format!("&location=in{server}.in")).unwrap(),
            ZohoRegion::In
        );
        assert_eq!(region("&location=in").unwrap(), ZohoRegion::In);
        assert_eq!(region("").unwrap(), ZohoRegion::Us);
        assert_eq!(
            region(&format!("&location=ae{server}.ae")).unwrap(),
            ZohoRegion::Ae
        );
        assert_eq!(region(&format!("{server}.sg")).unwrap(), ZohoRegion::Sg);
        assert_eq!(region("&location=inec").unwrap(), ZohoRegion::Inec);
        assert!(region(&format!("&location=in{server}.eu")).is_err());
        assert!(region(&format!("{server}.eu.evil.com")).is_err());
        assert!(region("&accounts-server=https%3A%2F%2Fevil.com").is_err());
        assert!(region("&location=evil.com").is_err());
    }

    #[test]
    fn a_saved_account_names_a_region_and_never_a_server() {
        let saved = |region: &str| {
            serde_json::from_str::<Account>(&format!(
                r#"{{"id":"aa","service":"zoho","email":"ana@example.com","region":{region}}}"#
            ))
        };
        assert_eq!(saved(r#""eu""#).unwrap().region, Some(ZohoRegion::Eu));
        assert!(saved(r#""accounts.evil.com""#).is_err());
        for region in ZohoRegion::ALL {
            let config = config(Service::Zoho);
            let host = format!("https://{}/oauth/v2/token", region.accounts());
            assert_eq!(config.token_url(Some(region)), host);
            assert!(region.accounts().starts_with("accounts.zoho"));
            assert!(region.calendar().starts_with("calendar.zoho"));
        }
    }

    #[test]
    fn signing_in_again_keeps_the_accounts_id_and_a_european_zoho_stays_in_europe() {
        crate::testing::keychain_in_memory();
        let server = Server::start(&["accounts.zoho.eu"]);
        server.reply(
            "/oauth/v2/token",
            Reply::json(200, &json!({"access_token": "a", "refresh_token": "r1"})),
        );
        server.reply(
            "/oauth/user/info",
            Reply::json(200, &json!({"Email": "Ana@example.com", "ZUID": 42})),
        );
        let mut known = [
            account(Service::Google, "aa01"),
            account(Service::Zoho, "aa02"),
        ];
        known[1].identity = Some("42".into());
        let callback =
            "http://localhost:1/?code=c&state=s1&accounts-server=https%3A%2F%2Faccounts.zoho.eu";
        let signed_in = authorized(Service::Zoho).exchange(callback, "c").unwrap();
        assert_eq!(stored_refresh_token("aa02").unwrap(), None);
        let (signed_in, tokens) = signed_in.save(&known).unwrap();
        assert_eq!(signed_in.id, "aa02");
        assert_eq!(signed_in.region, Some(ZohoRegion::Eu));
        assert_eq!(signed_in.identity.as_deref(), Some("42"));
        assert_eq!(tokens.access().unwrap(), "a");
        assert_eq!(stored_refresh_token("aa02").unwrap().as_deref(), Some("r1"));
        assert_eq!(
            server.log()[0].form("code_verifier").unwrap(),
            "v".repeat(43)
        );
        forget("aa02").unwrap();
        assert_eq!(stored_refresh_token("aa02").unwrap(), None);
        assert!(tokens.access().unwrap_err().is::<SignedOut>());
    }

    fn signed_in(service: Service, email: &str, identity: Option<&str>) -> SignedIn {
        SignedIn {
            config: config(service),
            email: email.into(),
            identity: identity.map(String::from),
            region: None,
            refresh: "new".into(),
            reply: serde_json::from_value(json!({"access_token": "fresh"})).unwrap(),
        }
    }

    #[test]
    fn two_microsoft_accounts_of_one_address_are_two_accounts() {
        let mut known = account(Service::Microsoft, "aa10");
        known.identity = Some("tenant-a/1".into());
        let one = |identity: Option<&str>| Account {
            identity: identity.map(String::from),
            ..account(Service::Microsoft, "aa11")
        };
        assert!(one(Some("tenant-a/1")).is_same_as(&known));
        for other in [Some("tenant-b/1"), None] {
            assert!(!one(other).is_same_as(&known), "{other:?}");
        }
        known.identity = None;
        assert!(!one(None).is_same_as(&known), "nobody knows");
        let google = |id| account(Service::Google, id);
        assert!(google("aa12").is_same_as(&google("aa13")));
        assert!(!one(None).is_same_as(&google("aa12")));
    }

    #[test]
    fn a_sign_in_forgotten_while_it_is_renewed_is_not_saved_again() {
        crate::testing::keychain_in_memory();
        let server = Server::start(&["oauth2.googleapis.com"]);
        server.handle(|_| {
            forget("aa04").unwrap();
            Some(Reply::json(
                200,
                &json!({"access_token": "a", "refresh_token": "rotated"}),
            ))
        });
        store_refresh_token("aa04", "old").unwrap();
        let account = account(Service::Google, "aa04");
        let tokens = Tokens::saved(config(Service::Google), &account).unwrap();
        assert!(tokens.access().unwrap_err().is::<SignedOut>());
        assert_eq!(stored_refresh_token("aa04").unwrap(), None);
    }

    #[test]
    fn signing_in_again_while_the_old_sign_in_is_renewed_keeps_the_new_one() {
        crate::testing::keychain_in_memory();
        let server = Server::start(&["oauth2.googleapis.com"]);
        store_refresh_token("aa05", "old").unwrap();
        let account = account(Service::Google, "aa05");
        let tokens = Tokens::saved(config(Service::Google), &account).unwrap();
        let again = Tokens::saved(config(Service::Google), &account).unwrap();
        assert!(Arc::ptr_eq(&tokens, &again));
        let known = [account];
        server.handle(move |_| {
            signed_in(Service::Google, "ana@example.com", None)
                .save(&known)
                .unwrap();
            Some(Reply::json(
                200,
                &json!({"access_token": "a", "refresh_token": "rotated"}),
            ))
        });
        assert_eq!(tokens.access().unwrap(), "fresh");
        assert_eq!(
            stored_refresh_token("aa05").unwrap().as_deref(),
            Some("new")
        );
        forget("aa05").unwrap();
    }

    #[test]
    fn a_sign_in_whose_account_cannot_be_kept_leaves_the_keychain_as_it_was() {
        crate::testing::keychain_in_memory();
        let google = || signed_in(Service::Google, "ana@example.com", None);
        let mut new = String::new();
        let refused: Result<()> = google().save_and(&[], |account| {
            new = account.id.clone();
            assert_eq!(stored_refresh_token(&new)?.as_deref(), Some("new"));
            bail!("no room left")
        });
        assert!(refused.is_err());
        assert_eq!(stored_refresh_token(&new).unwrap(), None);

        store_refresh_token("aa06", "old").unwrap();
        let account = account(Service::Google, "aa06");
        let tokens = Tokens::saved(config(Service::Google), &account).unwrap();
        let known = [account];
        let refused: Result<()> = google().save_and(&known, |_| bail!("no room left"));
        assert!(refused.is_err());
        assert_eq!(
            stored_refresh_token("aa06").unwrap().as_deref(),
            Some("old")
        );
        assert_eq!(tokens.held.lock().unwrap().refresh, "old");
        assert_eq!(tokens.cached(), None);

        let id: Result<String> = google().save_and(&known, |account| Ok(account.id.clone()));
        assert_eq!(id.unwrap(), "aa06");
        assert_eq!(tokens.access().unwrap(), "fresh");
        forget("aa06").unwrap();
    }

    #[test]
    fn microsoft_says_who_signed_in_in_its_id_token() {
        crate::testing::keychain_in_memory();
        let server = Server::start(&["login.microsoftonline.com"]);
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"ana@example.com","tid":"t1","oid":"o1"}"#);
        server.reply(
            "/common/oauth2/v2.0/token",
            Reply::json(
                200,
                &json!({"access_token": "a", "refresh_token": "r", "expires_in": 3600,
                    "id_token": format!("x.{claims}.y")}),
            ),
        );
        let (signed_in, _) = authorized(Service::Microsoft)
            .exchange("http://localhost:1/?code=c&state=s1", "c")
            .unwrap()
            .save(&[])
            .unwrap();
        assert_eq!(signed_in.email, "ana@example.com");
        assert_eq!(signed_in.identity.as_deref(), Some("t1/o1"));
        assert!(is_account_id(&signed_in.id) && !signed_in.id.is_empty());
        forget(&signed_in.id).unwrap();
    }

    #[test]
    fn a_microsoft_account_nobody_can_tell_apart_is_not_connected() {
        crate::testing::keychain_in_memory();
        for claims in [
            json!({"email": "ana@example.com"}),
            json!({"email": "ana@example.com", "tid": "", "oid": ""}),
            json!({"email": "ana@example.com", "tid": "t1", "oid": " "}),
        ] {
            let server = Server::start(&["login.microsoftonline.com"]);
            let claims =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
            server.reply(
                "/common/oauth2/v2.0/token",
                Reply::json(
                    200,
                    &json!({"access_token": "a", "refresh_token": "r", "expires_in": 3600,
                        "id_token": format!("x.{claims}.y")}),
                ),
            );
            let refused =
                authorized(Service::Microsoft).exchange("http://localhost:1/?code=c&state=s1", "c");
            assert!(refused.is_err());
        }
    }

    #[test]
    fn a_sign_in_taken_back_is_signed_out_by_name_and_forgotten() {
        crate::testing::keychain_in_memory();
        let server = Server::start(&["oauth2.googleapis.com"]);
        server.reply(
            "/token",
            Reply::json(400, &json!({"error": "invalid_grant"})),
        );
        let account = account(Service::Google, "aa03");
        store_refresh_token("aa03", "old").unwrap();
        let tokens = Tokens::saved(config(Service::Google), &account).unwrap();
        let error = tokens.access().unwrap_err();
        assert_eq!(error.downcast_ref::<SignedOut>().unwrap().account, "aa03");
        assert_eq!(stored_refresh_token("aa03").unwrap(), None);
        assert!(
            Tokens::saved(config(Service::Google), &account).is_err_and(|e| e.is::<SignedOut>())
        );
    }

    #[test]
    fn only_the_sign_in_with_its_state_is_taken_from_the_browser() {
        let sign_in = started(Service::Google);
        let port = sign_in.listeners[0].local_addr().unwrap().port();
        let browser = std::thread::spawn(move || {
            let mut answers = Vec::new();
            let _silent = TcpStream::connect(("127.0.0.1", port)).unwrap();
            for target in [
                "/favicon.ico",
                "/?code=evil&state=no",
                "/?code=c0de&state=s1",
            ] {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(stream, "GET {target} HTTP/1.1\r\n\r\n").unwrap();
                let mut line = String::new();
                BufReader::new(stream).read_line(&mut line).unwrap();
                answers.push(line.contains("200"));
            }
            answers
        });
        let (callback, page) = sign_in.wait(&|| false).unwrap();
        assert!(callback.ends_with("code=c0de&state=s1"), "{callback}");
        respond_page(&page, Outcome::Connected);
        assert_eq!(browser.join().unwrap(), [false, false, true]);
        assert!(sign_in.wait(&|| true).is_err());
    }

    #[test]
    fn the_browser_says_connected_only_once_it_is() {
        let server = Server::start(&["oauth2.googleapis.com"]);
        server.reply(
            "/token",
            Reply::json(400, &json!({"error": "invalid_client"})),
        );
        let sign_in = started(Service::Google);
        let port = sign_in.listeners[0].local_addr().unwrap().port();
        let browser = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(stream, "GET /?code=c&state=s1 HTTP/1.1\r\n\r\n").unwrap();
            let mut page = String::new();
            stream.read_to_string(&mut page).unwrap();
            page
        });
        assert!(sign_in.finish(&|| false).is_err());
        let page = browser.join().unwrap();
        assert!(!page.contains("is connected"));
        assert!(page.contains("did not work"));
    }

    #[test]
    fn a_port_another_program_has_a_half_of_is_refused() {
        let Ok(taken) = TcpListener::bind("[::1]:0") else {
            return;
        };
        let port = taken.local_addr().unwrap().port();
        if let Err(error) = listen(port) {
            assert!(format!("{error:#}").contains("port"));
        } else {
            panic!("the sign-in could come back to someone else");
        }
    }
}
