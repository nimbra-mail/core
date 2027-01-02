//! One request to a calendar provider: signed in, to its host alone (no redirect followed),
//! capped, and its refusals told apart. Neither the token nor an address is put in an error.

use std::collections::VecDeque;
use std::io::Read as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use super::signin::{Account, Service, Tokens};
use super::{Changed, Gone, NotAllowed, SignInAgain, Unsure};
use crate::mail::{Offline, RateLimited};

const TIMEOUT: Duration = Duration::from_secs(20);
/// The largest answer read: a month of a busy calendar.
const MAX_ANSWER: u64 = 16 * 1024 * 1024;
/// The most pages of one answer that are followed.
pub(super) const MAX_PAGES: usize = 20;
/// How often a read is asked again when the provider says to slow down, and the longest it
/// waits for that.
const RESTS: u32 = 3;
const LONGEST_REST: Duration = Duration::from_secs(10);
/// How far back the reads are counted.
pub(super) const LATELY: Duration = Duration::from_secs(5 * 60);

pub(super) struct Api {
    pub account: String,
    pub email: String,
    pub service: Service,
    root: String,
    tokens: Arc<Tokens>,
    /// Asked to slow down: nothing is read before.
    rested: Mutex<Option<Instant>>,
    reads: Mutex<VecDeque<Instant>>,
}

impl Api {
    pub fn new(account: &Account, tokens: Arc<Tokens>) -> Self {
        let root = match account.service {
            Service::Google => "https://www.googleapis.com/calendar/v3".to_string(),
            Service::Microsoft => "https://graph.microsoft.com/v1.0/me".to_string(),
            Service::Zoho => format!(
                "https://{}/api/v1",
                account.region.unwrap_or_default().calendar()
            ),
            // It has requests of its own (`caldav::dav`).
            Service::CalDav => String::new(),
        };
        Api {
            account: account.id.clone(),
            email: account.email.clone(),
            service: account.service,
            root,
            tokens,
            rested: Mutex::new(None),
            reads: Mutex::default(),
        }
    }

    /// What is said when an answer goes on past `MAX_PAGES`: what was read is not all there
    /// is, and must not take the place of what was known.
    pub fn too_long(&self) -> anyhow::Error {
        anyhow!("{} has more to say than is read", self.service.name())
    }

    /// Waits until the provider can be read again. `RateLimited` when that is not soon.
    fn rest(&self) -> Result<()> {
        let until = *self.rested.lock().unwrap();
        match until.and_then(|until| until.checked_duration_since(Instant::now())) {
            Some(left) if left > LONGEST_REST => Err(RateLimited.into()),
            Some(left) => {
                std::thread::sleep(left);
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Whether to read again after the provider said to slow down, which goes for every read:
    /// `asked` is how long it wants, `rests` how often it said so already.
    fn slow_down(&self, asked: Option<Duration>, rests: u32) -> bool {
        let pause = asked.unwrap_or(Duration::from_secs(1 << rests));
        if let Some(until) = Instant::now().checked_add(pause) {
            let mut rested = self.rested.lock().unwrap();
            *rested = Some(rested.map_or(until, |other| other.max(until)));
        }
        rests < RESTS && pause <= LONGEST_REST
    }

    /// How many reads were asked for these last minutes.
    pub fn read_lately(&self) -> usize {
        let mut reads = self.reads.lock().unwrap();
        while reads.front().is_some_and(|at| at.elapsed() >= LATELY) {
            reads.pop_front();
        }
        reads.len()
    }

    /// As once `LATELY` has gone by.
    #[cfg(test)]
    pub fn forget_reads(&self) {
        self.reads.lock().unwrap().clear();
    }

    pub fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.ask("GET", path, query, &[], None)
    }

    /// The next page of an answer, from the whole address the provider gave for it: followed
    /// only to where the first page came from.
    pub fn next(&self, url: &str, headers: &[(&str, &str)]) -> Result<Value> {
        let path = url
            .strip_prefix(&self.root)
            .filter(|path| path.starts_with('/'))
            .ok_or_else(|| anyhow!("{} sent an unexpected address", self.service.name()))?;
        self.ask("GET", path, &[], headers, None)
    }

    /// Reads what a provider only tells to a POST: nothing is changed by it, and it is asked
    /// again like any read.
    pub fn read(&self, path: &str, headers: &[(&str, &str)], body: &Value) -> Result<Value> {
        self.send("POST", path, &[], headers, Some(body), true)
    }

    /// Asks `path` (its segments already escaped, see `segment`). `Value::Null` for an empty
    /// answer. A read is asked again when the provider says to slow down. A change is only
    /// where that is sure to mean it was not made, and is `Unsure` when its answer got lost.
    pub fn ask(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value> {
        self.send(method, path, query, headers, body, method == "GET")
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Option<&Value>,
        reads: bool,
    ) -> Result<Value> {
        let name = self.service.name();
        let (mut renewed, mut rests) = (false, 0);
        loop {
            if reads || rests > 0 {
                self.rest()?;
                self.read_lately(); // Forgets the older ones.
                self.reads.lock().unwrap().push_back(Instant::now());
            }
            let token = self.tokens.access()?;
            let authorization = match self.service {
                Service::Zoho => format!("Zoho-oauthtoken {token}"),
                _ => format!("Bearer {token}"),
            };
            let mut request = crate::http::direct()
                .request(method, &format!("{}{path}", self.root))
                .timeout(TIMEOUT)
                .set("Accept", "application/json")
                .set("Authorization", &authorization);
            for (key, value) in query {
                request = request.query(key, value);
            }
            for (key, value) in headers {
                request = request.set(key, value);
            }
            let answer = match body {
                Some(body) => request.send_json(body),
                None => request.call(),
            };
            let lost = |reads: bool| match reads {
                true => anyhow!(Offline),
                false => anyhow!(Unsure),
            };
            let (status, response) = match answer {
                Ok(response) => (response.status(), response),
                Err(crate::http::Error::Status(status, response)) => (status, response),
                Err(error) => return Err(lost(reads || error.never_left())),
            };
            let asked = response
                .header("Retry-After")
                .and_then(|seconds| seconds.trim().parse().ok())
                .map(Duration::from_secs);
            let mut text = String::new();
            response
                .into_reader()
                .take(MAX_ANSWER)
                .read_to_string(&mut text)
                .map_err(|_| lost(reads))?;
            // Zoho's own way to say it, now and then once much was asked: the next is taken.
            let is_shut_out = status == 400 && is_limit(&reason(&text));
            // A 503 says nothing of whether a change was made: it is lost, as any other 5xx.
            let slower = status == 429
                || (status == 503 && reads)
                || is_shut_out
                || (status == 403 && is_limit(&reason(&text)));
            return match status {
                200..300 if text.trim().is_empty() => Ok(Value::Null),
                200..300 => serde_json::from_str(&text).map_err(|_| match reads {
                    true => anyhow!("{name}'s answer was not readable"),
                    // Done, most likely: not to be told as if it was not.
                    false => lost(false).context(format!("{name}'s answer was not readable")),
                }),
                400..500 if is_scope(&text) => Err(SignInAgain.into()),
                401 if !renewed => {
                    self.tokens.refused(&token);
                    renewed = true;
                    continue;
                }
                _ if slower => {
                    if (reads || is_shut_out) && self.slow_down(asked, rests) {
                        rests += 1;
                        continue;
                    }
                    Err(RateLimited.into())
                }
                // Reads go on with the same sign-in: it is this that it does not cover.
                401 if !reads => Err(SignInAgain.into()),
                // Refused right after it was renewed: not the calendar's doing.
                401 => bail!("{name} refused a sign-in it had just renewed"),
                403 => Err(NotAllowed.into()),
                404 | 410 => Err(Gone.into()),
                408 => Err(lost(reads)),
                409 | 412 => Err(Changed.into()),
                500.. => Err(lost(reads).context(format!("{name} failed ({status})"))),
                _ => Err(Refused(format!(
                    "{name} refused the request ({status} {})",
                    reason(&text)
                ))
                .into()),
            };
        }
    }
}

/// The provider understood what was asked and said no, for a reason of its own.
#[derive(Debug)]
pub(super) struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Whether the provider said no to this, rather than not at all: asking again would not help.
pub(super) fn is_no(error: &anyhow::Error) -> bool {
    error.is::<Refused>() || error.is::<NotAllowed>() || error.is::<Gone>()
}

/// The provider's own code for a refusal: `error.errors[0].reason` (Google), `error.code`
/// (Graph), `error[0].message` (Zoho).
fn reason(text: &str) -> String {
    let answer: Value = serde_json::from_str(text).unwrap_or_default();
    let error = &answer["error"];
    [
        &error["errors"][0]["reason"],
        &error["code"],
        &error["status"],
        &error[0]["message"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .map(code)
    .unwrap_or_default()
}

/// Whether a refusal is about how much was asked, which passes, and not about who asks.
fn is_limit(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase().replace('_', "");
    ["ratelimit", "quotaexceeded", "limitexceeded"]
        .iter()
        .any(|limit| reason.contains(limit))
}

/// Whether a refusal is about what the sign-in covers: Google's reason, and Zoho's codes,
/// which it does not write in one place.
fn is_scope(text: &str) -> bool {
    let answer: Value = serde_json::from_str(text).unwrap_or_default();
    let said = [
        &answer["code"],
        &answer["data"]["errorCode"],
        &answer["error"],
    ];
    let said = said.into_iter().filter_map(Value::as_str).map(code);
    said.chain([reason(text)]).any(|said| {
        [
            "insufficientpermissions",
            "invalid_oauthscope",
            "oauth_scope_mismatch",
        ]
        .contains(&said.to_ascii_lowercase().as_str())
    })
}

/// A refusal's code, as it may be shown or logged: a word of letters. Anything else
/// could be a piece of what was sent, a sign-in with it.
pub(super) fn code(said: &str) -> String {
    let word = |c: char| c.is_ascii_alphabetic() || c == '_';
    match said.len() <= 60 && said.chars().all(word) {
        true => said.to_string(),
        false => "for a reason of its own".into(),
    }
}

/// An id as one path segment. An id that would mean another place (`..`) names nothing.
pub(super) fn segment(id: &str) -> String {
    if matches!(id, "" | "." | "..") {
        return "-".into();
    }
    let mut escaped = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            escaped.push(byte as char);
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}

/// Text from an answer, `""` when there is none.
pub(super) fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().trim().to_string()
}

#[cfg(test)]
pub(super) use tests::api as for_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetching::serve::{Reply, Server};
    use serde_json::json;

    pub(in crate::calendar) fn api(service: Service) -> Api {
        let account = Account {
            id: "abc123".into(),
            service,
            email: "ana@example.com".into(),
            identity: None,
            region: None,
            server: None,
        };
        Api::new(&account, Tokens::holding(service, "t0k"))
    }

    #[test]
    fn a_segment_cannot_leave_its_place() {
        assert_eq!(segment("a/b?c=d#e%"), "a%2Fb%3Fc%3Dd%23e%25");
        assert_eq!(segment(".."), "-");
        assert_eq!(segment("ana@example.com"), "ana%40example.com");
    }

    #[test]
    fn a_refusal_says_which() {
        let server = Server::start(&["www.googleapis.com"]);
        let api = api(Service::Google);
        let path = "/calendar/v3/x";
        server.reply(path, Reply::status(404));
        assert!(api.get("/x", &[]).unwrap_err().is::<Gone>());
        server.reply(path, Reply::status(412));
        assert!(api.get("/x", &[]).unwrap_err().is::<Changed>());
        let rate = json!({"error": {"errors": [{"reason": "userRateLimitExceeded"}]}});
        let mut slower = Reply::json(403, &rate);
        slower.headers.push(("Retry-After".into(), "600".into()));
        server.reply(path, slower);
        assert!(api.get("/x", &[]).unwrap_err().is::<RateLimited>());
        // Told to come back in ten minutes, nothing else is read until then.
        server.reply(path, Reply::ok(""));
        let asked = server.requests();
        assert!(api.get("/x", &[]).unwrap_err().is::<RateLimited>());
        assert_eq!(server.requests(), asked);
        for limit in ["quotaExceeded", "dailyLimitExceeded"] {
            let api = self::api(Service::Google);
            let mut spent = Reply::json(403, &json!({"error": {"errors": [{"reason": limit}]}}));
            spent.headers.push(("Retry-After".into(), "600".into()));
            server.reply(path, spent);
            assert!(
                api.get("/x", &[]).unwrap_err().is::<RateLimited>(),
                "{limit}"
            );
        }
        let api = self::api(Service::Google);
        server.reply(path, Reply::json(403, &json!({})));
        assert!(api.get("/x", &[]).unwrap_err().is::<NotAllowed>());
        server.reply(path, Reply::status(500));
        assert!(api.get("/x", &[]).unwrap_err().is::<Offline>());
        server.reply(path, Reply::ok(""));
        assert_eq!(api.get("/x", &[]).unwrap(), Value::Null);
        let leaking = json!({"error": {"code": "bad ya29.a0AfB_secret"}});
        server.reply(path, Reply::json(400, &leaking));
        let error = format!("{:#}", api.get("/x", &[]).unwrap_err());
        assert!(!error.contains("secret"), "{error}");
        server.reply(path, Reply::status(401));
        assert!(!api.get("/x", &[]).unwrap_err().is::<NotAllowed>());
    }

    #[test]
    fn a_change_whose_answer_got_lost_may_have_been_made() {
        let server = Server::start(&["www.googleapis.com"]);
        let api = api(Service::Google);
        server.reply("/calendar/v3/x", Reply::status(502));
        let ask = |method| api.ask(method, "/x", &[], &[], None).unwrap_err();
        assert!(ask("POST").is::<Unsure>());
        assert!(ask("GET").is::<Offline>());
        for status in [408, 503] {
            server.reply("/calendar/v3/x", Reply::status(status));
            assert!(ask("PATCH").is::<Unsure>(), "{status}");
        }
    }

    #[test]
    fn a_read_waits_when_told_to_slow_down_and_a_change_does_not() {
        let server = Server::start(&["graph.microsoft.com"]);
        let api = api(Service::Microsoft);
        let left = Mutex::new(2);
        server.handle(move |_| {
            let mut left = left.lock().unwrap();
            let busy = *left > 0;
            *left -= i32::from(busy);
            let mut reply = Reply::json(200, &json!({"ok": true}));
            if busy {
                reply = Reply::status(429);
                reply.headers.push(("Retry-After".into(), "0".into()));
            }
            Some(reply)
        });
        assert_eq!(api.get("/calendars", &[]).unwrap()["ok"], true);
        assert_eq!(server.requests(), 3);
        server.handle(|_| {
            let mut reply = Reply::status(429);
            reply.headers.push(("Retry-After".into(), "600".into()));
            Some(reply)
        });
        assert!(api.get("/calendars", &[]).unwrap_err().is::<RateLimited>());
        let changed = api.ask("POST", "/events", &[], &[], None);
        assert!(changed.unwrap_err().is::<RateLimited>());
        assert_eq!(server.requests(), 5);
    }

    #[test]
    fn what_zoho_throttles_is_asked_again() {
        let server = Server::start(&["calendar.zoho.com"]);
        let api = api(Service::Zoho);
        let limit = json!({"error": [{"message": "URL_ROLLING_THROTTLES_LIMIT_EXCEEDED"}]});
        let busy = Mutex::new(false);
        server.handle(move |_| {
            let mut busy = busy.lock().unwrap();
            *busy = !*busy;
            Some(match *busy {
                true => Reply::json(400, &limit),
                false => Reply::json(200, &json!({"ok": true})),
            })
        });
        assert_eq!(api.get("/calendars", &[]).unwrap()["ok"], true);
        let changed = api.ask("PATCH", "/events", &[], &[], None);
        assert_eq!(changed.unwrap()["ok"], true);
        assert_eq!(server.requests(), 4);
    }

    #[test]
    fn the_token_goes_to_the_provider_alone() {
        let server = Server::start(&["graph.microsoft.com", "evil.example.com"]);
        let api = api(Service::Microsoft);
        for url in [
            "https://evil.example.com/v1.0/me/calendars",
            "https://graph.microsoft.com/v1.0/me.evil.com/x",
            "https://graph.microsoft.com/v1.0/users/1",
        ] {
            assert!(api.next(url, &[]).is_err(), "{url}");
        }
        assert_eq!(server.requests(), 0);
        server.reply(
            "graph.microsoft.com/v1.0/me/calendars",
            Reply::redirect("https://evil.example.com/"),
        );
        assert!(api.get("/calendars", &[]).is_err());
        assert_eq!(server.requests(), 1);
    }
}
