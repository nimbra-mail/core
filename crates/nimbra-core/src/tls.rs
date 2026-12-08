//! TLS connections to mail servers (IMAP and SMTP), with rustls on aws-lc-rs, and Mozilla's
//! root certificates.
//!
//! Certificates are always checked, against the host name asked for. There is no setting
//! to turn that off.
//!
//! The key exchange is post-quantum where the server supports it: X25519MLKEM768 (X25519 and
//! ML-KEM together) is offered first, then X25519, P-256 and P-384, and the server picks one
//! it knows. A server that doesn't know ML-KEM uses X25519, as before. A few old firewalls
//! drop the larger first message the hybrid needs, so a handshake that fails for any reason
//! but the certificate is tried once more without ML-KEM; when that works, the host gets
//! handshakes without it for as long as the app runs.

use std::collections::HashSet;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::mail::Offline;

/// How long a connection may take to open.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a server may stay silent once it is connected.
pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the handshake may wait on the server: a first message dropped on the way shows
/// as silence, and the try without ML-KEM should not wait a minute for it.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

pub type TlsStream = StreamOwned<ClientConnection, TcpStream>;

/// The client settings, with ML-KEM offered or not.
fn config(post_quantum: bool) -> Arc<ClientConfig> {
    static CONFIGS: OnceLock<[Arc<ClientConfig>; 2]> = OnceLock::new();
    let [classic, hybrid] = CONFIGS.get_or_init(|| [make_config(false), make_config(true)]);
    if post_quantum { hybrid } else { classic }.clone()
}

fn make_config(post_quantum: bool) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Development builds only: one more root (a test server's own CA) from
    // NIMBRA_TEST_CA. A release build has no way to trust anything else.
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("NIMBRA_TEST_CA") {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject as _;
        if let Ok(certs) = CertificateDer::pem_file_iter(&path) {
            for cert in certs.flatten() {
                let _ = roots.add(cert);
            }
        }
    }
    Arc::new(
        ClientConfig::builder_with_provider(Arc::new(provider(post_quantum)))
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// aws-lc-rs, offering the key exchanges in order (the hybrid first when `post_quantum`) and
/// the 256-bit ciphers before AES-128. AES-128 stays last: TLS 1.3 servers need only that one.
fn provider(post_quantum: bool) -> CryptoProvider {
    use rustls::crypto::aws_lc_rs::{self, cipher_suite as suite, kx_group};
    let mut kx_groups = Vec::with_capacity(4);
    if post_quantum {
        kx_groups.push(kx_group::X25519MLKEM768);
    }
    kx_groups.extend([kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1]);
    CryptoProvider {
        cipher_suites: vec![
            suite::TLS13_AES_256_GCM_SHA384,
            suite::TLS13_CHACHA20_POLY1305_SHA256,
            suite::TLS13_AES_128_GCM_SHA256,
            suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            suite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            suite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            suite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
            suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            suite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        ],
        kx_groups,
        ..aws_lc_rs::default_provider()
    }
}

/// The hosts whose handshake worked only without ML-KEM, for as long as the app runs.
fn classic_hosts() -> &'static Mutex<HashSet<String>> {
    static HOSTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

/// A plain TCP connection, with timeouts. Not being able to reach the server at all is
/// `Offline`: no network, most likely (or a wrong host, which setting up an account checks).
pub fn tcp(host: &str, port: u16) -> Result<TcpStream> {
    if !crate::servers::is_host(host) {
        bail!("unexpected server name");
    }
    let addresses: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|_| anyhow!(Offline))
        .with_context(|| format!("looking up {host}"))?
        .collect();
    let mut last = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                stream.set_write_timeout(Some(IO_TIMEOUT))?;
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(error) => last = Some(error),
        }
    }
    Err(anyhow!(Offline)).context(format!(
        "connecting to {host}:{port}{}",
        last.map(|e| format!(" ({e})")).unwrap_or_default()
    ))
}

/// Makes a connection secure: the TLS handshake, done now so that a certificate that does
/// not check out is said at once rather than on the first read. `open` gives a connection
/// ready for the handshake (a new one, or one where STARTTLS was just agreed). It is called
/// a second time when the handshake with ML-KEM fails, for the try without it.
pub fn secure(host: &str, open: impl FnMut() -> Result<TcpStream>) -> Result<TlsStream> {
    let name = ServerName::try_from(host.to_string()).context("unexpected server name")?;
    with_fallback(&host.to_ascii_lowercase(), open, |tcp, post_quantum| {
        handshake(tcp, name.clone(), post_quantum)
    })
    .map_err(|failure| match failure {
        Failure::Open(error) => error,
        Failure::Handshake(error) => handshake_error(error, host),
    })
}

/// TLS from the first byte.
pub fn connect(host: &str, port: u16) -> Result<TlsStream> {
    secure(host, || tcp(host, port))
}

enum Failure {
    /// The connection could not be opened (or STARTTLS agreed) for a try.
    Open(anyhow::Error),
    Handshake(io::Error),
}

/// The handshake with ML-KEM, then once more without it when that fails for any reason but
/// the certificate (which a second try would not change). A host that worked only without it
/// is remembered, and goes without it from then on.
fn with_fallback<S, T>(
    host: &str,
    mut open: impl FnMut() -> Result<S>,
    mut attempt: impl FnMut(S, bool) -> Result<T, io::Error>,
) -> Result<T, Failure> {
    let remembered = classic_hosts()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(host);
    let opened = open().map_err(Failure::Open)?;
    if remembered {
        return attempt(opened, false).map_err(Failure::Handshake);
    }
    match attempt(opened, true) {
        Ok(stream) => Ok(stream),
        Err(error) if is_certificate(&error) => Err(Failure::Handshake(error)),
        Err(_) => {
            let stream =
                attempt(open().map_err(Failure::Open)?, false).map_err(Failure::Handshake)?;
            classic_hosts()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(host.to_string());
            Ok(stream)
        }
    }
}

fn handshake(
    tcp: TcpStream,
    name: ServerName<'static>,
    post_quantum: bool,
) -> io::Result<TlsStream> {
    let connection = ClientConnection::new(config(post_quantum), name)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut stream = StreamOwned::new(connection, tcp);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }
    stream.sock.set_read_timeout(Some(IO_TIMEOUT))?;
    Ok(stream)
}

fn rustls_error(error: &io::Error) -> Option<&rustls::Error> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
}

fn is_certificate(error: &io::Error) -> bool {
    matches!(
        rustls_error(error),
        Some(rustls::Error::InvalidCertificate(_))
    )
}

fn handshake_error(error: io::Error, host: &str) -> anyhow::Error {
    match rustls_error(&error) {
        Some(rustls::Error::InvalidCertificate(why)) => anyhow!(
            "{host}’s certificate could not be verified ({why:?}), so Nimbra did not connect."
        ),
        Some(other) => anyhow!("A secure connection to {host} could not be made ({other})."),
        None => anyhow!(Offline).context(format!("connecting securely to {host}: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::net::TcpListener;

    /// The key exchange groups whose keys a ClientHello carries (its key_share extension).
    fn key_share_groups(hello: &[u8]) -> Vec<u16> {
        let u16_at = |at: usize| u16::from_be_bytes([hello[at], hello[at + 1]]);
        // Record header (5), handshake header (4), version (2), random (32).
        let mut at = 5 + 4 + 2 + 32;
        at += 1 + hello[at] as usize; // session id
        at += 2 + u16_at(at) as usize; // cipher suites
        at += 1 + hello[at] as usize; // compression
        let end = at + 2 + u16_at(at) as usize;
        at += 2;
        while at < end {
            let (kind, len) = (u16_at(at), u16_at(at + 2) as usize);
            if kind == 0x0033 {
                let mut groups = Vec::new();
                let (mut share, last) = (at + 6, at + 4 + len);
                while share < last {
                    groups.push(u16_at(share));
                    share += 4 + u16_at(share + 2) as usize;
                }
                return groups;
            }
            at += 4 + len;
        }
        Vec::new()
    }

    const X25519MLKEM768: u16 = 0x11ec;
    const X25519: u16 = 0x001d;

    /// Reads one whole TLS record (the ClientHello) from a connection.
    fn client_hello(stream: &mut TcpStream) -> Vec<u8> {
        let mut header = [0u8; 5];
        stream.read_exact(&mut header).unwrap();
        let mut hello = header.to_vec();
        hello.resize(5 + u16::from_be_bytes([header[3], header[4]]) as usize, 0);
        stream.read_exact(&mut hello[5..]).unwrap();
        hello
    }

    #[test]
    fn a_firewall_that_drops_the_hybrid_hello_gets_a_second_try_without_ml_kem() {
        // Acts like a broken firewall: reads each ClientHello, then drops the connection.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            (0..2)
                .map(|_| {
                    let (mut stream, _) = listener.accept().unwrap();
                    key_share_groups(&client_hello(&mut stream))
                })
                .collect::<Vec<_>>()
        });

        let host = "firewall.test";
        let result = secure(host, || Ok(TcpStream::connect(address)?));
        let hellos = server.join().unwrap();

        assert!(result.is_err(), "the fake server never answers");
        // First the hybrid, with an X25519 key beside it for servers that don't know ML-KEM.
        assert_eq!(hellos[0], [X25519MLKEM768, X25519]);
        // Then X25519 alone.
        assert_eq!(hellos[1], [X25519]);
        // Nothing worked, so the host is not remembered as one without ML-KEM.
        assert!(!classic_hosts().lock().unwrap().contains(host));
    }

    fn certificate_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        )
    }

    #[test]
    fn a_handshake_that_works_with_ml_kem_is_tried_once() {
        let mut tries = Vec::new();
        let result = with_fallback(
            "works.test",
            || Ok(()),
            |(), pq| {
                tries.push(pq);
                Ok::<_, io::Error>(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(tries, [true]);
    }

    #[test]
    fn a_host_that_works_only_without_ml_kem_is_remembered() {
        let host = "old-firewall.test";
        let (mut opened, mut tries) = (0, Vec::new());
        let result = with_fallback(
            host,
            || {
                opened += 1;
                Ok(())
            },
            |(), pq| {
                tries.push(pq);
                if pq {
                    Err(io::Error::from(io::ErrorKind::ConnectionReset))
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_ok());
        assert_eq!((opened, tries.as_slice()), (2, [true, false].as_slice()));

        // From then on it goes straight to the handshake without ML-KEM.
        let mut later = Vec::new();
        with_fallback(
            host,
            || Ok(()),
            |(), pq| {
                later.push(pq);
                Ok::<_, io::Error>(())
            },
        )
        .ok()
        .unwrap();
        assert_eq!(later, [false]);
    }

    #[test]
    fn a_certificate_that_does_not_check_out_is_not_tried_again() {
        let mut tries = Vec::new();
        let result = with_fallback(
            "bad-cert.test",
            || Ok(()),
            |(), pq| {
                tries.push(pq);
                Err::<(), _>(certificate_error())
            },
        );
        assert!(matches!(result, Err(Failure::Handshake(e)) if is_certificate(&e)));
        assert_eq!(tries, [true]);
    }

    /// Live: which key exchange real mail servers agree to. Run with
    /// `cargo test -p nimbra-core live_key_exchange -- --ignored --nocapture`.
    #[test]
    #[ignore = "uses the network"]
    fn live_key_exchange() {
        for (host, port) in [
            ("imap.gmail.com", 993),
            ("smtp.gmail.com", 465),
            ("outlook.office365.com", 993),
            ("imap.mail.me.com", 993),
            ("imap.fastmail.com", 993),
            ("imap.mail.yahoo.com", 993),
            ("imap.zoho.com", 993),
        ] {
            match connect(host, port) {
                Ok(stream) => println!(
                    "{host}:{port} {:?} {:?} {:?}",
                    stream.conn.protocol_version(),
                    stream
                        .conn
                        .negotiated_key_exchange_group()
                        .map(|g| g.name()),
                    stream.conn.negotiated_cipher_suite().map(|s| s.suite()),
                ),
                Err(error) => panic!("{host}:{port} {error:#}"),
            }
        }
    }
}
