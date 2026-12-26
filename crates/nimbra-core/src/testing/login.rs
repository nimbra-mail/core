//! An IMAP or SMTP server on 127.0.0.1 that only signs in, for tests of signing in.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::servers::{Security, Server};

/// The server, which answers until the test ends.
pub struct LoginServer {
    /// How to reach it, its own certificate (`testdata/`) trusted.
    pub server: Server,
    given: Arc<Mutex<Vec<String>>>,
}

impl LoginServer {
    /// Takes `password` alone, whatever the user name. `asked` runs at each sign-in, before
    /// it is answered.
    pub fn new(imap: bool, password: &str, asked: impl Fn() + Send + Sync + 'static) -> Self {
        let cert =
            CertificateDer::from_pem_slice(include_bytes!("../../testdata/local-server.crt"))
                .unwrap();
        let key = PrivateKeyDer::from_pem_slice(include_bytes!("../../testdata/local-server.key"))
            .unwrap();
        let fingerprint = crate::tls::fingerprint(&cert);
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(crate::tls::provider(true)))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let given = Arc::new(Mutex::new(Vec::new()));
        let (seen, password) = (given.clone(), password.to_string());
        let answer = Arc::new(move |token: &str| {
            let plain = STANDARD.decode(token.trim()).unwrap_or_default();
            let plain = String::from_utf8_lossy(&plain).into_owned();
            let typed = plain.rsplit('\0').next().unwrap_or_default().to_string();
            let right = typed == password;
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(typed);
            asked();
            right
        });
        std::thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let (config, answer) = (config.clone(), answer.clone());
                std::thread::spawn(move || {
                    let connection = rustls::ServerConnection::new(config).unwrap();
                    // A client that hangs up ends it.
                    let _ = serve(imap, rustls::StreamOwned::new(connection, tcp), &*answer);
                });
            }
        });
        LoginServer {
            server: Server::new("127.0.0.1", port, Security::Tls).trusting(&fingerprint),
            given,
        }
    }

    /// The passwords it was given, in order.
    pub fn given(&self) -> Vec<String> {
        self.given
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn serve(
    imap: bool,
    tls: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    takes: &dyn Fn(&str) -> bool,
) -> std::io::Result<()> {
    const CAN: &str = "IMAP4rev1 SASL-IR AUTH=PLAIN";
    let mut stream = BufReader::new(tls);
    let say = |stream: &mut BufReader<_>, text: String| -> std::io::Result<()> {
        let tls: &mut rustls::StreamOwned<rustls::ServerConnection, TcpStream> = stream.get_mut();
        tls.write_all(text.as_bytes())?;
        tls.flush()
    };
    let greeting = if imap {
        format!("* OK [CAPABILITY {CAN}] ready\r\n")
    } else {
        "220 ready\r\n".into()
    };
    say(&mut stream, greeting)?;
    let mut line = String::new();
    while stream.read_line(&mut line)? > 0 {
        let words: Vec<&str> = line.split_whitespace().collect();
        let answer = match (imap, words.as_slice()) {
            (true, [tag, "AUTHENTICATE", "PLAIN", token]) if takes(token) => {
                format!("{tag} OK in\r\n")
            }
            (true, [tag, "AUTHENTICATE", ..]) => format!("{tag} NO wrong password\r\n"),
            (true, [tag, "CAPABILITY"]) => format!("* CAPABILITY {CAN}\r\n{tag} OK done\r\n"),
            (true, [tag, "LOGOUT"]) => format!("* BYE\r\n{tag} OK done\r\n"),
            (true, [tag, ..]) => format!("{tag} BAD unknown\r\n"),
            (false, ["EHLO", ..]) => "250-here\r\n250 AUTH PLAIN\r\n".into(),
            (false, ["AUTH", "PLAIN", token]) if takes(token) => "235 in\r\n".into(),
            (false, ["AUTH", ..]) => "535 wrong password\r\n".into(),
            (false, ["QUIT"]) => "221 bye\r\n".into(),
            _ => "500 unknown\r\n".into(),
        };
        say(&mut stream, answer)?;
        line.clear();
    }
    Ok(())
}
