//! The HTTP connection shared by the Gmail calls, and the one the push calls use.
//!
//! `ureq::get` and friends build a new agent, and with it a new TCP and TLS connection,
//! for every request. One long-lived agent keeps connections to Google open and takes
//! them up again (keep-alive), so a request after the first one skips the handshakes.
//!
//! The agent holds no sign-in: each request carries its own `Authorization` header, so a
//! connection is safe to reuse for any account. TLS is ureq's default (rustls with the
//! bundled roots), the same as `ureq::get` uses, and only HTTPS is allowed.
//!
//! `direct` is the same without following redirects, for requests that carry a token or a
//! secret in their body or headers (Microsoft Graph, the push server): a redirect could
//! take them to another host.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::mail::Offline;

/// How long making a connection may take. A whole request's limit is set on the request
/// (`HTTP_TIMEOUT` in `gmail.rs`, longer for uploads).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The limit for a request that sets none.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
/// Idle connections kept per host: the list fetches a few things side by side.
const IDLE_PER_HOST: usize = 8;

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    builder()
        .https_only(true)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(DEFAULT_TIMEOUT)
        .max_idle_connections(32)
        .max_idle_connections_per_host(IDLE_PER_HOST)
        .build()
});

static DIRECT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    builder()
        .https_only(true)
        .redirects(0)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(DEFAULT_TIMEOUT)
        .max_idle_connections_per_host(2)
        .build()
});

/// The shared agent. Cloning a `ureq::Agent` shares its connection pool.
pub(crate) fn agent() -> &'static ureq::Agent {
    &AGENT
}

/// The shared agent that follows no redirect: a 3xx is the answer.
pub(crate) fn direct() -> &'static ureq::Agent {
    &DIRECT
}

/// How long a request may take: `most`, or less when `deadline` comes first. `Offline`
/// when the deadline has passed (or is too close for a request to finish).
pub(crate) fn within(deadline: Option<Instant>, most: Duration) -> Result<Duration> {
    let Some(deadline) = deadline else {
        return Ok(most);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left < Duration::from_millis(250) {
        return Err(anyhow::Error::new(Offline).context("out of time"));
    }
    Ok(left.min(most))
}

#[cfg(not(test))]
fn builder() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new()
}

// Tests answer named hosts from local servers (`fetching::serve`): an https request to a
// routed host goes over plain TCP to 127.0.0.1, and every other host is unreachable, so no
// test touches the internet. Only in this crate's own test build: nothing can turn it on
// in a library build.
#[cfg(test)]
fn builder() -> ureq::AgentBuilder {
    #[derive(Debug)]
    struct Plain;
    impl ureq::TlsConnector for Plain {
        fn connect(
            &self,
            _: &str,
            io: Box<dyn ureq::ReadWrite>,
        ) -> std::result::Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
            Ok(io)
        }
    }
    ureq::AgentBuilder::new()
        .tls_connector(std::sync::Arc::new(Plain))
        .max_idle_connections(0)
        .resolver(|netloc: &str| {
            let host = netloc.rsplit_once(':').map_or(netloc, |(host, _)| host);
            match crate::fetching::port_of(host) {
                Some(port) => Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))]),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "no route in tests",
                )),
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_shortens_a_request_and_a_passed_one_is_offline() {
        assert_eq!(
            within(None, Duration::from_secs(20)).unwrap(),
            Duration::from_secs(20)
        );
        let soon = Instant::now() + Duration::from_secs(5);
        assert!(within(Some(soon), Duration::from_secs(20)).unwrap() <= Duration::from_secs(5));
        let far = Instant::now() + Duration::from_secs(500);
        assert_eq!(
            within(Some(far), Duration::from_secs(20)).unwrap(),
            Duration::from_secs(20)
        );
        let gone = within(Some(Instant::now()), Duration::from_secs(20)).unwrap_err();
        assert!(gone.is::<Offline>());
    }
}
