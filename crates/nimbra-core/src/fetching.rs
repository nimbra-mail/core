//! One hardened GET for what the engine downloads on its own (sender pictures, brand logos):
//! https on a public host name only, checked again at every redirect and connected to only
//! at addresses that are all public (`rich::public_addresses`), so mail cannot make the app
//! probe the local network. With a timeout, at most a few redirects and a cap on the bytes.
//!
//! What came of it is told apart so callers can cache it: `Fetched::Missing` is an answer
//! (not found, refused, too large) worth remembering for a while; an error is transient
//! (offline, a timeout, a server error or rate limit) and worth asking again soon.

use std::io::Read as _;
use std::time::Duration;

use anyhow::{Result, anyhow};

const MAX_REDIRECTS: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(10);

/// What a server answered.
#[derive(Debug)]
pub enum Fetched {
    Body {
        bytes: Vec<u8>,
        /// Where it came from in the end, after redirects (for resolving links in it).
        url: url::Url,
    },
    /// Not there, or not something to keep: a client error status, a target that is not a
    /// public https host, too many redirects, or more than the cap.
    Missing,
}

/// What to do with a body over the cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Oversize {
    /// It is `Missing`: a picture cut short is not a picture.
    Refuse,
    /// Keep its first bytes: enough of a web page to read its head.
    Truncate,
}

/// Downloads `url` (blocking: network), sending `accept` as the Accept header.
pub fn get(url: &str, accept: &str, max_bytes: usize, oversize: Oversize) -> Result<Fetched> {
    let Some(mut url) = target(url) else {
        return Ok(Fetched::Missing);
    };
    let agent = agent();
    for _ in 0..=MAX_REDIRECTS {
        let response = match agent
            .get(routed(&url).as_str())
            .set("Accept", accept)
            .call()
        {
            Ok(response) => response,
            Err(ureq::Error::Status(status, _)) => return answer_to(status),
            Err(ureq::Error::Transport(transport)) if refused(&transport) => {
                return Ok(Fetched::Missing);
            }
            Err(ureq::Error::Transport(_)) => return Err(anyhow!("could not be reached")),
        };
        let status = response.status();
        if (300..400).contains(&status) {
            let next = response
                .header("location")
                .and_then(|location| url.join(location).ok())
                .and_then(|next| target(next.as_str()));
            match next {
                Some(next) => {
                    url = next;
                    continue;
                }
                None => return Ok(Fetched::Missing),
            }
        }
        if !(200..300).contains(&status) {
            return Ok(Fetched::Missing);
        }
        let declared = response
            .header("content-length")
            .and_then(|length| length.trim().parse::<u64>().ok());
        if oversize == Oversize::Refuse && declared.is_some_and(|length| length > max_bytes as u64)
        {
            return Ok(Fetched::Missing);
        }
        let mut bytes =
            Vec::with_capacity(declared.map_or(8192, |l| l.min(max_bytes as u64)) as usize);
        response
            .into_reader()
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| anyhow!("could not be read"))?;
        if bytes.len() > max_bytes {
            match oversize {
                Oversize::Refuse => return Ok(Fetched::Missing),
                Oversize::Truncate => bytes.truncate(max_bytes),
            }
        }
        return Ok(Fetched::Body { bytes, url });
    }
    Ok(Fetched::Missing)
}

/// An https URL on a public host name (`rich::image_url`), on the https port: mail cannot
/// point the app at another service of a public host.
fn target(url: &str) -> Option<url::Url> {
    crate::rich::image_url(url)
        .ok()
        .filter(|url| url.port().is_none_or(|port| port == 443))
}

/// A status that is not a success, as cached: a timeout, rate limit or server error is
/// transient; any other client error is the answer.
fn answer_to(status: u16) -> Result<Fetched> {
    if matches!(status, 408 | 425 | 429) || status >= 500 {
        Err(anyhow!("the server could not answer now ({status})"))
    } else {
        Ok(Fetched::Missing)
    }
}

/// Whether the request was refused here, because the host's addresses are not public.
fn refused(transport: &ureq::Transport) -> bool {
    let mut source = std::error::Error::source(transport);
    while let Some(error) = source {
        if let Some(io) = error.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::PermissionDenied
        {
            return true;
        }
        source = error.source();
    }
    false
}

#[cfg(not(test))]
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .https_only(true)
        .resolver(crate::rich::public_addresses)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(TIMEOUT)
        .user_agent("Nimbra")
        .build()
}

#[cfg(not(test))]
fn routed(url: &url::Url) -> std::borrow::Cow<'_, url::Url> {
    std::borrow::Cow::Borrowed(url)
}

// Tests answer named hosts from local servers: an https URL on a routed host goes over plain
// http to 127.0.0.1, and every other host is unreachable, so no test touches the internet.
// Only in this crate's own test build: nothing can turn it on in a library build.
#[cfg(test)]
thread_local! {
    static ROUTES: std::cell::RefCell<std::collections::HashMap<String, u16>> =
        Default::default();
}

/// From now on, on this thread, `host` is answered by the local server at `port`.
#[cfg(test)]
pub(crate) fn route(host: &str, port: u16) {
    ROUTES.with(|routes| routes.borrow_mut().insert(host.to_string(), port));
}

#[cfg(test)]
fn port_of(host: &str) -> Option<u16> {
    ROUTES.with(|routes| routes.borrow().get(host).copied())
}

#[cfg(test)]
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .resolver(|netloc: &str| {
            let host = netloc.rsplit_once(':').map_or(netloc, |(host, _)| host);
            match port_of(host) {
                Some(port) => Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))]),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "no route in tests",
                )),
            }
        })
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(TIMEOUT)
        .build()
}

#[cfg(test)]
fn routed(url: &url::Url) -> std::borrow::Cow<'_, url::Url> {
    let Some(port) = url.host_str().and_then(port_of) else {
        return std::borrow::Cow::Borrowed(url);
    };
    let mut local = url.clone();
    let _ = local.set_scheme("http");
    let _ = local.set_port(Some(port));
    std::borrow::Cow::Owned(local)
}

/// A local HTTP server for tests: answers each path from a fixed table and counts requests.
#[cfg(test)]
pub(crate) mod serve {
    use std::collections::HashMap;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    pub(crate) struct Reply {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Reply {
        pub fn ok(body: impl Into<Vec<u8>>) -> Self {
            Reply {
                status: 200,
                headers: Vec::new(),
                body: body.into(),
            }
        }

        pub fn status(status: u16) -> Self {
            Reply {
                status,
                headers: Vec::new(),
                body: Vec::new(),
            }
        }

        pub fn redirect(to: &str) -> Self {
            Reply {
                status: 302,
                headers: vec![("Location".into(), to.into())],
                body: Vec::new(),
            }
        }
    }

    pub(crate) struct Server {
        replies: Arc<Mutex<HashMap<String, Reply>>>,
        asked: Arc<Mutex<Vec<String>>>,
        count: Arc<AtomicUsize>,
    }

    impl Server {
        /// A server on a free port, routed from each of `hosts` on this thread.
        pub fn start(hosts: &[&str]) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let replies: Arc<Mutex<HashMap<String, Reply>>> = Default::default();
            let asked: Arc<Mutex<Vec<String>>> = Default::default();
            let count = Arc::new(AtomicUsize::new(0));
            let (r, a, c) = (replies.clone(), asked.clone(), count.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        continue;
                    }
                    let mut host = String::new();
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':')
                            && name.eq_ignore_ascii_case("host")
                        {
                            host = value.trim().split(':').next().unwrap_or("").to_string();
                        }
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let key = format!("{host}{path}");
                    c.fetch_add(1, Ordering::SeqCst);
                    a.lock().unwrap().push(key.clone());
                    let replies = r.lock().unwrap();
                    let fallback = Reply::status(404);
                    let reply = replies
                        .get(&key)
                        .or_else(|| replies.get(&path))
                        .unwrap_or(&fallback);
                    let mut head = format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.body.len()
                    );
                    for (name, value) in &reply.headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&reply.body);
                }
            });
            for host in hosts {
                super::route(host, port);
            }
            Server {
                replies,
                asked,
                count,
            }
        }

        /// Answers `path` (or `host/path`, for a server that stands for several hosts).
        pub fn reply(&self, path: &str, reply: Reply) {
            self.replies.lock().unwrap().insert(path.to_string(), reply);
        }

        pub fn requests(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }

        /// What was asked for, as `host/path?query`, in order.
        pub fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::serve::{Reply, Server};
    use super::*;

    fn body(fetched: Fetched) -> Vec<u8> {
        match fetched {
            Fetched::Body { bytes, .. } => bytes,
            Fetched::Missing => panic!("expected a body"),
        }
    }

    #[test]
    fn a_body_is_read_and_redirects_are_followed_to_their_end() {
        let server = Server::start(&["one.example.com", "two.example.com"]);
        server.reply(
            "one.example.com/a",
            Reply::redirect("https://two.example.com/b"),
        );
        server.reply("two.example.com/b", Reply::ok("hello"));
        let fetched = get("https://one.example.com/a", "*/*", 100, Oversize::Refuse).unwrap();
        let Fetched::Body { bytes, url } = fetched else {
            panic!("expected a body");
        };
        assert_eq!(bytes, b"hello");
        assert_eq!(url.as_str(), "https://two.example.com/b");
        assert_eq!(server.asked(), ["one.example.com/a", "two.example.com/b"]);
    }

    #[test]
    fn a_redirect_to_plain_http_or_a_local_name_is_missing() {
        let server = Server::start(&["one.example.com"]);
        for (path, to) in [
            ("/http", "http://one.example.com/x"),
            ("/local", "https://printer.local/x"),
            ("/ip", "https://127.0.0.1/x"),
            ("/none", ""),
        ] {
            server.reply(path, Reply::redirect(to));
            let url = format!("https://one.example.com{path}");
            assert!(
                matches!(
                    get(&url, "*/*", 100, Oversize::Refuse).unwrap(),
                    Fetched::Missing
                ),
                "{to}"
            );
        }
    }

    #[test]
    fn more_than_three_redirects_is_missing() {
        let server = Server::start(&["loop.example.com"]);
        server.reply("/", Reply::redirect("/"));
        assert!(matches!(
            get("https://loop.example.com/", "*/*", 100, Oversize::Refuse).unwrap(),
            Fetched::Missing
        ));
        assert_eq!(server.requests(), MAX_REDIRECTS + 1);
    }

    #[test]
    fn server_errors_timeouts_and_rate_limits_are_transient_and_other_errors_missing() {
        let server = Server::start(&["s.example.com"]);
        for status in [500, 503, 429, 408] {
            server.reply("/x", Reply::status(status));
            assert!(
                get("https://s.example.com/x", "*/*", 100, Oversize::Refuse).is_err(),
                "{status}"
            );
        }
        for status in [404, 410, 403, 400] {
            server.reply("/x", Reply::status(status));
            assert!(
                matches!(
                    get("https://s.example.com/x", "*/*", 100, Oversize::Refuse).unwrap(),
                    Fetched::Missing
                ),
                "{status}"
            );
        }
    }

    #[test]
    fn an_unreachable_host_is_transient() {
        assert!(
            get(
                "https://nowhere.example.com/x",
                "*/*",
                100,
                Oversize::Refuse
            )
            .is_err()
        );
    }

    #[test]
    fn non_https_and_local_targets_are_missing_without_a_request() {
        for url in [
            "http://example.com/a.png",
            "https://localhost/a.png",
            "https://10.0.0.1/a.png",
            "https://example.com:6379/a.png",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(
                matches!(
                    get(url, "*/*", 100, Oversize::Refuse).unwrap(),
                    Fetched::Missing
                ),
                "{url}"
            );
        }
    }

    #[test]
    fn a_body_over_the_cap_is_refused_or_cut() {
        let server = Server::start(&["big.example.com"]);
        server.reply("/x", Reply::ok(vec![b'a'; 101]));
        assert!(matches!(
            get("https://big.example.com/x", "*/*", 100, Oversize::Refuse).unwrap(),
            Fetched::Missing
        ));
        let cut = body(get("https://big.example.com/x", "*/*", 100, Oversize::Truncate).unwrap());
        assert_eq!(cut.len(), 100);
        server.reply("/y", Reply::ok(vec![b'a'; 100]));
        assert_eq!(
            body(get("https://big.example.com/y", "*/*", 100, Oversize::Refuse).unwrap()).len(),
            100
        );
    }
}
