//! The HTTP connection shared by the Gmail calls.
//!
//! `ureq::get` and friends build a new agent, and with it a new TCP and TLS connection,
//! for every request. One long-lived agent keeps connections to Google open and takes
//! them up again (keep-alive), so a request after the first one skips the handshakes.
//!
//! The agent holds no sign-in: each request carries its own `Authorization` header, so a
//! connection is safe to reuse for any account. TLS is ureq's default (rustls with the
//! bundled roots), the same as `ureq::get` uses, and only HTTPS is allowed.

use std::sync::LazyLock;
use std::time::Duration;

/// How long making a connection may take. A whole request's limit is set on the request
/// (`HTTP_TIMEOUT` in `gmail.rs`, longer for uploads).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The limit for a request that sets none.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
/// Idle connections kept per host: the list fetches a few things side by side.
const IDLE_PER_HOST: usize = 8;

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::AgentBuilder::new()
        .https_only(true)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(DEFAULT_TIMEOUT)
        .max_idle_connections(32)
        .max_idle_connections_per_host(IDLE_PER_HOST)
        .build()
});

/// The shared agent. Cloning a `ureq::Agent` shares its connection pool.
pub(crate) fn agent() -> &'static ureq::Agent {
    &AGENT
}
