//! One request to a CalDAV server: signed in with the account's password, to that server
//! alone, capped, and its refusals told apart. Neither the password nor an address is put in
//! an error.
//!
//! The password goes as the server asks: `Basic`, or `Digest` (RFC 7616) where that is all it
//! takes. Everything is over HTTPS, which is what keeps it secret either way.

use std::io::Read as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine as _;
use sha2::Digest as _;
use url::Url;

use super::super::{Changed, Gone, NotAllowed, Unsure};
use crate::mail::{Offline, RateLimited, SignedOut};

const TIMEOUT: Duration = Duration::from_secs(30);
/// The largest answer read: months of a busy calendar, with the pictures some apps put there.
const MAX_ANSWER: u64 = 32 * 1024 * 1024;
/// The most redirects followed, each to where the password may go.
const MAX_REDIRECTS: usize = 4;
/// The most pieces of one answer: each takes far more room here than what is written.
const MAX_PIECES: u32 = 1_000_000;

pub(super) const DAV: &str = "DAV:";
pub(super) const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
pub(super) const APPLE: &str = "http://apple.com/ns/ical/";

/// Who signs in, and where: any path asked for is on the server of `home`.
pub(super) struct Dav {
    /// The account's id, for `SignedOut`.
    pub account: String,
    pub home: Url,
    user: String,
    password: String,
    digest: Mutex<Option<Challenge>>,
    count: AtomicU32,
}

pub(super) struct Answer {
    pub status: u16,
    pub text: String,
    /// What the server can do (`DAV`).
    pub can: String,
    /// Which version of the file it is.
    pub etag: Option<String>,
}

impl Dav {
    pub fn new(account: &str, home: Url, user: &str, password: &str) -> Self {
        Dav {
            account: account.into(),
            home,
            user: user.into(),
            password: password.into(),
            digest: Mutex::new(None),
            count: AtomicU32::new(0),
        }
    }

    /// The same sign-in, on another server of the account's.
    pub fn at(&self, home: Url) -> Self {
        Dav {
            digest: Mutex::new(self.digest.lock().unwrap().clone()),
            ..Dav::new(&self.account, home, &self.user, &self.password)
        }
    }

    /// The address of `path`, as the server names it. `None` for another server's.
    pub fn url(&self, path: &str) -> Option<Url> {
        let url = self.home.join(path).ok()?;
        (url.origin() == self.home.origin() && url.scheme() == "https").then_some(url)
    }

    /// The properties of `path`, and of what is in it with a `depth` of 1.
    pub fn properties(&self, path: &str, depth: u8, names: &str) -> Result<Vec<Found>> {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:propfind xmlns:d=\"DAV:\" \
             xmlns:c=\"{CALDAV}\" xmlns:a=\"{APPLE}\"><d:prop>{names}</d:prop></d:propfind>"
        );
        let depth = depth.to_string();
        let answer = self.ask("PROPFIND", path, &[("Depth", &depth)], Some((XML, &body)))?;
        found(&answer.text)
    }

    pub fn report(&self, path: &str, body: &str) -> Result<Vec<Found>> {
        found(
            &self
                .ask("REPORT", path, &[("Depth", "1")], Some((XML, body)))?
                .text,
        )
    }

    /// Asks once. A change is `Unsure` when its answer got lost.
    pub fn ask(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<(&str, &str)>,
    ) -> Result<Answer> {
        let url = self
            .url(path)
            .ok_or_else(|| anyhow!("the calendar's server named another one"))?;
        let answer = self.send(method, url, headers, body)?;
        let reads = is_read(method);
        let status = answer.status;
        Err(match status {
            200..300 => return Ok(answer),
            401 => SignedOut {
                account: self.account.clone(),
            }
            .into(),
            403 | 405 | 501 | 507 => NotAllowed.into(),
            404 | 410 => Gone.into(),
            412 | 423 => Changed.into(),
            429 => RateLimited.into(),
            503 if reads => RateLimited.into(),
            408 | 500.. => {
                let error = if reads {
                    anyhow!(Offline)
                } else {
                    anyhow!(Unsure)
                };
                error.context(format!("the calendar's server failed ({status})"))
            }
            _ => anyhow!("the calendar's server refused the request ({status})"),
        })
    }

    /// Asks, whatever the answer is. Redirects are followed on the same server only.
    pub fn send(
        &self,
        method: &str,
        mut url: Url,
        headers: &[(&str, &str)],
        body: Option<(&str, &str)>,
    ) -> Result<Answer> {
        let (mut turns, mut is_challenged) = (0, false);
        loop {
            let mut request = crate::http::direct()
                .request(method, url.as_str())
                .timeout(TIMEOUT)
                .set("User-Agent", "Nimbra")
                .set("Authorization", &self.authorization(method, &url));
            for (name, value) in headers {
                request = request.set(name, value);
            }
            let answer = match body {
                Some((kind, text)) => request
                    .set("Content-Type", kind)
                    .send_bytes(text.as_bytes()),
                None => request.call(),
            };
            let lost = |never_left: bool| match is_read(method) || never_left {
                true => anyhow!(Offline),
                false => anyhow!(Unsure),
            };
            let (status, response) = match answer {
                Ok(response) => (response.status(), response),
                Err(crate::http::Error::Status(status, response)) => (status, response),
                Err(error) => return Err(lost(error.never_left())),
            };
            if status == 401 && !is_challenged {
                is_challenged = true;
                let asked: Vec<&str> = response.all("WWW-Authenticate").collect();
                if let Some(challenge) = Challenge::of(&asked) {
                    *self.digest.lock().unwrap() = Some(challenge);
                    continue;
                }
            }
            if matches!(status, 301 | 302 | 307 | 308) {
                let to = response.header("Location").and_then(|to| url.join(to).ok());
                let to = to.filter(|to| to.origin() == url.origin() && turns < MAX_REDIRECTS);
                url = to.ok_or_else(|| anyhow!("the calendar's server sent Nimbra elsewhere"))?;
                turns += 1;
                continue;
            }
            let can: Vec<&str> = response.all("DAV").collect();
            let can = can.join(",").to_ascii_lowercase();
            let etag = response.header("ETag").map(String::from);
            let mut text = Vec::new();
            response
                .into_reader()
                .take(MAX_ANSWER + 1)
                .read_to_end(&mut text)
                .map_err(|_| lost(false))?;
            if text.len() as u64 > MAX_ANSWER {
                return Err(anyhow!(
                    "the calendar's server has more to say than is read"
                ));
            }
            return Ok(Answer {
                status,
                text: String::from_utf8_lossy(&text).into_owned(),
                can,
                etag,
            });
        }
    }

    fn authorization(&self, method: &str, url: &Url) -> String {
        match &*self.digest.lock().unwrap() {
            Some(challenge) => {
                let count = self.count.fetch_add(1, Ordering::Relaxed) + 1;
                let nonce = crate::mail::random_hex(8).unwrap_or_default();
                let uri = &url[url::Position::BeforePath..url::Position::AfterQuery];
                challenge.answer(&self.user, &self.password, method, uri, count, &nonce)
            }
            None => {
                let pair = format!("{}:{}", self.user, self.password);
                let pair = base64::engine::general_purpose::STANDARD.encode(pair);
                format!("Basic {pair}")
            }
        }
    }
}

const XML: &str = "application/xml; charset=utf-8";
pub(super) const CALENDAR: &str = "text/calendar; charset=utf-8";

fn is_read(method: &str) -> bool {
    matches!(method, "GET" | "PROPFIND" | "REPORT" | "OPTIONS")
}

/// What a server that takes no plain password asks for.
#[derive(Clone, Debug, PartialEq)]
struct Challenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    is_sha: bool,
    has_qop: bool,
}

impl Challenge {
    /// `None` when `Basic` will do, or when nothing known is asked for.
    fn of(asked: &[&str]) -> Option<Self> {
        let is_basic = |text: &&str| text.trim().to_ascii_lowercase().starts_with("basic");
        if asked.iter().any(is_basic) {
            return None;
        }
        let of_one = |text: &&str| {
            let (kind, rest) = text.trim().split_once(' ')?;
            if !kind.eq_ignore_ascii_case("digest") {
                return None;
            }
            let part = |name: &str| {
                parts(rest)
                    .into_iter()
                    .find(|(n, _)| n == name)
                    .map(|p| p.1)
            };
            let is_sha = match part("algorithm").map(|name| name.to_ascii_lowercase()) {
                None => false,
                Some(name) if name == "md5" => false,
                Some(name) if name == "sha-256" => true,
                Some(_) => return None,
            };
            let qop = part("qop");
            if qop
                .as_ref()
                .is_some_and(|qop| !qop.split(',').any(|one| one.trim() == "auth"))
            {
                return None;
            }
            Some(Challenge {
                realm: part("realm")?,
                nonce: part("nonce")?,
                opaque: part("opaque"),
                is_sha,
                has_qop: qop.is_some(),
            })
        };
        let known: Vec<Challenge> = asked.iter().filter_map(of_one).collect();
        let best = known.iter().find(|one| one.is_sha).or(known.first());
        best.cloned()
    }

    fn hash(&self, text: &str) -> String {
        let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        match self.is_sha {
            true => hex(&sha2::Sha256::digest(text)),
            false => hex(&md5::Md5::digest(text)),
        }
    }

    fn answer(
        &self,
        user: &str,
        password: &str,
        method: &str,
        uri: &str,
        count: u32,
        own: &str,
    ) -> String {
        let (realm, nonce) = (&self.realm, &self.nonce);
        let who = self.hash(&format!("{user}:{realm}:{password}"));
        let what = self.hash(&format!("{method}:{uri}"));
        let count = format!("{count:08x}");
        let said = match self.has_qop {
            true => self.hash(&format!("{who}:{nonce}:{count}:{own}:auth:{what}")),
            false => self.hash(&format!("{who}:{nonce}:{what}")),
        };
        let quoted = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
        let mut answer = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", \
             response=\"{said}\", algorithm={}",
            quoted(user),
            quoted(realm),
            quoted(nonce),
            if self.is_sha { "SHA-256" } else { "MD5" },
        );
        if self.has_qop {
            answer += &format!(", qop=auth, nc={count}, cnonce=\"{own}\"");
        }
        if let Some(opaque) = &self.opaque {
            answer += &format!(", opaque=\"{}\"", quoted(opaque));
        }
        answer
    }
}

/// `name="value", name=value`, their names in lower case.
fn parts(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some((name, after)) = rest.split_once('=') {
        let name = name.trim_matches([',', ' ']).to_ascii_lowercase();
        let after = after.trim_start();
        let (value, left) = match after.strip_prefix('"') {
            Some(quoted) => {
                let (mut value, mut end, mut is_escaped) = (String::new(), quoted.len(), false);
                for (at, c) in quoted.char_indices() {
                    match c {
                        '\\' if !is_escaped => is_escaped = true,
                        '"' if !is_escaped => {
                            end = at + 1;
                            break;
                        }
                        c => {
                            value.push(c);
                            is_escaped = false;
                        }
                    }
                }
                (value, &quoted[end..])
            }
            None => {
                let (value, left) = after.split_once(',').unwrap_or((after, ""));
                (value.trim().to_string(), left)
            }
        };
        found.push((name, value));
        rest = left;
    }
    found
}

/// One place an answer tells of (`response`), with the properties it has.
#[derive(Debug)]
pub(super) struct Found {
    /// As the server writes it: a path, or a whole address.
    pub href: String,
    props: Vec<Prop>,
}

/// A property: its text, and the names and addresses in it.
#[derive(Debug)]
struct Prop {
    space: String,
    name: String,
    text: String,
    /// The elements in it, at any depth, by space and name.
    has: Vec<(String, String)>,
    hrefs: Vec<String>,
    /// The `name` attribute of each `comp` in it.
    comps: Vec<String>,
}

impl Found {
    fn prop(&self, space: &str, name: &str) -> Option<&Prop> {
        let mut props = self.props.iter();
        props.find(|prop| prop.space == space && prop.name == name)
    }

    pub fn text(&self, space: &str, name: &str) -> Option<&str> {
        self.prop(space, name).map(|prop| prop.text.trim())
    }

    /// Whether the property has this element in it. `None` without the property.
    pub fn has(&self, name: &str, (space, inside): (&str, &str)) -> Option<bool> {
        let prop = self.prop(DAV, name)?;
        Some(prop.has.iter().any(|(s, n)| s == space && n == inside))
    }

    pub fn hrefs(&self, space: &str, name: &str) -> &[String] {
        self.prop(space, name).map_or(&[], |prop| &prop.hrefs)
    }

    pub fn href_in(&self, space: &str, name: &str) -> Option<&str> {
        self.hrefs(space, name).first().map(String::as_str)
    }

    /// What kinds of things a calendar takes. `None` when it does not say.
    pub fn kinds(&self) -> Option<&[String]> {
        let prop = self.prop(CALDAV, "supported-calendar-component-set")?;
        Some(&prop.comps)
    }
}

fn document(text: &str) -> Result<roxmltree::Document<'_>> {
    let limits = roxmltree::ParsingOptions {
        nodes_limit: MAX_PIECES,
        ..Default::default()
    };
    roxmltree::Document::parse_with_options(text, limits)
        .map_err(|_| anyhow!("the calendar server's answer was not readable"))
}

/// Reads a `multistatus`. What was not found is left out, and so are properties that were not.
fn found(text: &str) -> Result<Vec<Found>> {
    let answer = document(text)?;
    let root = answer.root_element();
    if !root.has_tag_name((DAV, "multistatus")) {
        return Err(anyhow!("the calendar server's answer was not readable"));
    }
    let is_ok = |node: &roxmltree::Node| {
        let status = node.children().find(|n| n.has_tag_name((DAV, "status")));
        let status = status.and_then(|status| status.text()).unwrap_or("200");
        status
            .split_whitespace()
            .any(|word| word.starts_with('2') && word.len() == 3)
    };
    let responses = root
        .children()
        .filter(|n| n.has_tag_name((DAV, "response")));
    let read = |node: roxmltree::Node| {
        let href = node.children().find(|n| n.has_tag_name((DAV, "href")))?;
        let href = href.text()?.trim().to_string();
        if !is_ok(&node) {
            return None;
        }
        let stats = node
            .children()
            .filter(|n| n.has_tag_name((DAV, "propstat")));
        let props = stats
            .filter(is_ok)
            .flat_map(|stat| stat.children().filter(|n| n.has_tag_name((DAV, "prop"))))
            .flat_map(|prop| prop.children().filter(|n| n.is_element()));
        Some(Found {
            href,
            props: props.map(prop).collect(),
        })
    };
    Ok(responses.filter_map(read).collect())
}

fn prop(node: roxmltree::Node) -> Prop {
    let inside = || node.descendants().skip(1).filter(|n| n.is_element());
    let tag = |n: roxmltree::Node| {
        let tag = n.tag_name();
        (
            tag.namespace().unwrap_or_default().to_string(),
            tag.name().to_string(),
        )
    };
    let (space, name) = tag(node);
    let texts = node.children().filter(|n| n.is_text());
    let hrefs = inside().filter(|n| n.has_tag_name((DAV, "href")));
    let comps = inside().filter(|n| n.has_tag_name((CALDAV, "comp")));
    Prop {
        space,
        name,
        text: texts.filter_map(|n| n.text()).collect(),
        has: inside().map(tag).collect(),
        hrefs: hrefs
            .filter_map(|n| n.text())
            .map(|href| href.trim().to_string())
            .collect(),
        comps: comps
            .filter_map(|n| n.attribute("name"))
            .map(str::to_ascii_uppercase)
            .collect(),
    }
}

/// The calendar data of each answer to a question about people's time (RFC 6638), with who it
/// is about and whether the server could say.
pub(super) fn schedules(text: &str) -> Result<Vec<(String, bool, String)>> {
    let answer = document(text)?;
    let of = |node: &roxmltree::Node, name: &str| {
        let mut inside = node.descendants();
        let found = inside.find(|n| n.has_tag_name((CALDAV, name)))?;
        let mut texts = found.descendants().filter(|n| n.is_text());
        texts.find_map(|n| {
            n.text()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(String::from)
        })
    };
    let root = answer.root_element();
    let responses = root
        .children()
        .filter(|n| n.has_tag_name((CALDAV, "response")));
    let read = |node: roxmltree::Node| {
        let status = of(&node, "request-status").unwrap_or_default();
        let data = of(&node, "calendar-data").unwrap_or_default();
        Some((of(&node, "recipient")?, status.starts_with('2'), data))
    };
    Ok(responses.filter_map(read).collect())
}

/// `text` as it is written in XML.
pub(super) fn xml(text: &str) -> String {
    let mut written = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => written.push_str("&amp;"),
            '<' => written.push_str("&lt;"),
            '>' => written.push_str("&gt;"),
            '"' => written.push_str("&quot;"),
            c if c.is_control() => {}
            c => written.push(c),
        }
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetching::serve::{Reply, Server};

    fn dav() -> Dav {
        let home = Url::parse("https://dav.example.com/ana/").unwrap();
        Dav::new("abc123", home, "ana", "secret")
    }

    #[test]
    fn the_password_goes_to_its_server_alone() {
        let server = Server::start(&["dav.example.com", "evil.example.com"]);
        let dav = dav();
        for url in [
            "https://evil.example.com/x",
            "//evil.example.com/x",
            "http://dav.example.com/",
        ] {
            assert!(dav.ask("GET", url, &[], None).is_err(), "{url}");
        }
        assert_eq!(server.requests(), 0);
        server.reply("/x", Reply::redirect("https://evil.example.com/"));
        assert!(dav.ask("GET", "/x", &[], None).is_err());
        assert_eq!(server.requests(), 1);
        server.reply("/x", Reply::redirect("/y"));
        server.reply("/y", Reply::ok("here"));
        assert_eq!(dav.ask("GET", "/x", &[], None).unwrap().text, "here");
    }

    #[test]
    fn a_refusal_says_which_and_never_the_password() {
        let server = Server::start(&["dav.example.com"]);
        let dav = dav();
        let ask = |method, status| {
            server.reply("/x", Reply::status(status));
            dav.ask(method, "/x", &[], None).err().unwrap()
        };
        assert!(ask("GET", 401).is::<SignedOut>());
        assert!(ask("PUT", 403).is::<NotAllowed>());
        assert!(ask("PUT", 412).is::<Changed>());
        assert!(ask("GET", 404).is::<Gone>());
        assert!(ask("GET", 502).is::<Offline>());
        assert!(ask("PUT", 502).is::<Unsure>());
        assert!(ask("PUT", 503).is::<Unsure>());
        assert!(ask("REPORT", 503).is::<RateLimited>());
        assert!(!format!("{:#}", ask("PUT", 418)).contains("secret"));
    }

    #[test]
    fn a_digest_is_answered_as_the_standard_has_it() {
        // RFC 7616, 3.9.1.
        let asked = |algorithm: &str| {
            format!(
                "Digest realm=\"http-auth@example.org\", qop=\"auth, auth-int\", \
                 algorithm={algorithm}, nonce=\"7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v\", \
                 opaque=\"FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS\""
            )
        };
        let (md5, sha) = (asked("MD5"), asked("SHA-256"));
        let say = |asked: &[&str]| {
            Challenge::of(asked).unwrap().answer(
                "Mufasa",
                "Circle of Life",
                "GET",
                "/dir/index.html",
                1,
                "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
            )
        };
        assert!(say(&[&md5]).contains("response=\"8ca523f5e9506fed4657c9700eebdbec\""));
        let better = say(&[&md5, &sha]);
        let known = "753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1";
        assert!(better.contains(known), "{better}");
        // A plain password will do.
        assert_eq!(Challenge::of(&[&md5, "Basic realm=\"x\""]), None);
        assert_eq!(Challenge::of(&["Negotiate"]), None);
    }

    #[test]
    fn a_server_that_asks_for_a_digest_gets_one() {
        let server = Server::start(&["dav.example.com"]);
        server.handle(|asked| {
            let said = asked.header("authorization").unwrap_or_default();
            if said.starts_with("Digest username=\"ana\"") && said.contains("uri=\"/x?a=1\"") {
                return Some(Reply::ok("in"));
            }
            let mut reply = Reply::status(401);
            let asks = "Digest realm=\"r\", nonce=\"n\", qop=\"auth\"";
            reply.headers.push(("WWW-Authenticate".into(), asks.into()));
            Some(reply)
        });
        let dav = dav();
        assert_eq!(dav.ask("GET", "/x?a=1", &[], None).unwrap().text, "in");
        // It is known from then on.
        assert_eq!(dav.ask("GET", "/x?a=1", &[], None).unwrap().text, "in");
        assert_eq!(server.requests(), 3);
    }

    #[test]
    fn only_the_properties_found_are_read() {
        let text = r#"<?xml version="1.0"?>
            <multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
              <response><href>/ana/work/</href>
                <propstat><prop>
                  <resourcetype><collection/><C:calendar/></resourcetype>
                  <displayname>Work &amp; more</displayname>
                  <C:supported-calendar-component-set><C:comp name="VEVENT"/></C:supported-calendar-component-set>
                </prop><status>HTTP/1.1 200 OK</status></propstat>
                <propstat><prop><owner/></prop><status>HTTP/1.1 404 Not Found</status></propstat>
              </response>
              <response><href>/ana/gone/</href><status>HTTP/1.1 404 Not Found</status></response>
            </multistatus>"#;
        let all = found(text).unwrap();
        assert_eq!(all.len(), 1);
        let work = &all[0];
        assert_eq!(work.text(DAV, "displayname"), Some("Work & more"));
        assert_eq!(work.has("resourcetype", (CALDAV, "calendar")), Some(true));
        assert_eq!(work.has("owner", (DAV, "href")), None);
        assert_eq!(work.kinds(), Some(&["VEVENT".to_string()][..]));
        let endless = format!("<multistatus xmlns=\"DAV:\">{}", "<a/>".repeat(1_000_001));
        for bad in [
            "",
            "<html/>",
            &format!("{endless}</multistatus>"),
            "<!DOCTYPE x [<!ENTITY a \"b\">]><multistatus xmlns=\"DAV:\"/>",
        ] {
            assert!(found(bad).is_err(), "{:.80}", bad);
        }
    }
}
