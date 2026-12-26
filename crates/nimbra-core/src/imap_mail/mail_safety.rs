//! No change made here, however it is interrupted, may lose a message or leave it twice.
//!
//! Live tests, against the Dovecot of docs/testing.md. Nimbra reaches it through a relay
//! that reads each command and can lose its answer, drop the connection before it, or
//! refuse it, and that can hide what the server can do (MOVE, UIDPLUS, CONDSTORE...), so
//! one Dovecot stands for many kinds of servers. What is really on the server is read on
//! a connection of its own, past the relay.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rustls::StreamOwned;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use super::exchange_tests::FINGERPRINT;
use super::*;
use crate::mail::Bin;

/// Dovecot's port without TLS, on this computer alone.
fn plain_port() -> u16 {
    std::env::var("NIMBRA_TEST_IMAP_PLAIN_PORT")
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(10143)
}

// ------------------------------------------------------------------ the relay

/// What becomes of the next command that has `on` in it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// The connection drops before the server has the command.
    Before,
    /// The server does it; the connection drops before its answer.
    After,
    /// The server refuses it.
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// All Dovecot can do (but IDLE and COMPRESS, which the relay does not follow).
    Full,
    /// CONDSTORE and LIST-STATUS, no QRESYNC and no PREVIEW.
    Condstore,
    /// Neither MOVE nor CONDSTORE nor UNSELECT; UIDPLUS.
    NoMove,
    /// RFC 3501 alone: no UIDPLUS either.
    Bare,
    /// Keeps each message in one folder: what is copied is moved (Zoho).
    OneFolder,
}

const KINDS: [Kind; 5] = [
    Kind::Full,
    Kind::Condstore,
    Kind::NoMove,
    Kind::Bare,
    Kind::OneFolder,
];

impl Kind {
    fn hides(self) -> &'static [&'static str] {
        match self {
            Kind::Full => &["IDLE", "COMPRESS=DEFLATE"],
            Kind::Condstore | Kind::OneFolder => {
                &["IDLE", "COMPRESS=DEFLATE", "QRESYNC", "PREVIEW"]
            }
            Kind::NoMove => &[
                "IDLE",
                "COMPRESS=DEFLATE",
                "QRESYNC",
                "PREVIEW",
                "CONDSTORE",
                "MOVE",
                "UNSELECT",
                "LIST-STATUS",
            ],
            Kind::Bare => &[
                "IDLE",
                "COMPRESS=DEFLATE",
                "QRESYNC",
                "PREVIEW",
                "CONDSTORE",
                "MOVE",
                "UNSELECT",
                "LIST-STATUS",
                "UIDPLUS",
                "ENABLE",
                "ESEARCH",
            ],
        }
    }
}

struct Relay {
    port: u16,
    kind: Kind,
    /// Each fault waits for its command; the first that matches happens, once.
    faults: Mutex<Vec<(String, Fault)>>,
    /// One command in this many fails some way, picked by `dice`; 0 for none.
    chance: AtomicU32,
    dice: Mutex<Dice>,
    /// Every command, and what became of it.
    seen: Mutex<Vec<String>>,
    stop: AtomicBool,
}

struct Running(Arc<Relay>);

impl std::ops::Deref for Running {
    type Target = Relay;
    fn deref(&self) -> &Relay {
        &self.0
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.0.port));
    }
}

/// A small generator, so a run can be had again from its seed.
#[derive(Clone)]
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.roll() % n.max(1) as u64) as usize
    }

    fn pick<'a, T>(&mut self, of: &'a [T]) -> Option<&'a T> {
        (!of.is_empty()).then(|| &of[self.below(of.len())])
    }
}

/// A line to its CRLF, as bytes.
fn line_of(stream: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    stream.read_until(b'\n', &mut line).ok()?;
    line.ends_with(b"\n").then_some(line)
}

/// The size of the literal a line ends with, and whether it waits for a go-ahead.
fn literal(line: &[u8]) -> Option<(usize, bool)> {
    let line = line.strip_suffix(b"\r\n")?.strip_suffix(b"}")?;
    let open = line.iter().rposition(|b| *b == b'{')?;
    let size = std::str::from_utf8(&line[open + 1..]).ok()?;
    let waits = !size.ends_with('+');
    Some((size.trim_end_matches('+').parse().ok()?, waits))
}

impl Relay {
    fn start(kind: Kind, seed: u64) -> Running {
        let cert =
            CertificateDer::from_pem_slice(include_bytes!("../../testdata/local-server.crt"))
                .unwrap();
        let key = PrivateKeyDer::from_pem_slice(include_bytes!("../../testdata/local-server.key"))
            .unwrap();
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = Arc::new(Relay {
            port: listener.local_addr().unwrap().port(),
            kind,
            faults: Mutex::default(),
            chance: AtomicU32::new(0),
            dice: Mutex::new(Dice(seed ^ 0xFA17)),
            seen: Mutex::default(),
            stop: AtomicBool::new(false),
        });
        let serving = relay.clone();
        std::thread::spawn(move || {
            for tcp in listener.incoming() {
                if serving.stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(tcp) = tcp else { return };
                let (relay, config) = (serving.clone(), config.clone());
                std::thread::spawn(move || relay.serve(tcp, config));
            }
        });
        Running(relay)
    }

    fn fail(&self, on: &str, fault: Fault) {
        self.faults.lock().unwrap().push((on.into(), fault));
    }

    /// What becomes of this command.
    fn fate(&self, command: &str) -> Option<Fault> {
        let mut faults = self.faults.lock().unwrap();
        if let Some(at) = faults.iter().position(|(on, _)| command.contains(on)) {
            return Some(faults.remove(at).1);
        }
        let chance = self.chance.load(Ordering::SeqCst);
        // Signing in is left alone: what is tested is what comes after.
        let signing_in = ["AUTHENTICATE", "LOGIN", "CAPABILITY", "ENABLE", "ID "]
            .iter()
            .any(|c| command.starts_with(c));
        if chance == 0 || signing_in {
            return None;
        }
        let mut dice = self.dice.lock().unwrap();
        if dice.below(chance as usize) != 0 {
            return None;
        }
        Some(match dice.below(5) {
            0 | 1 => Fault::Before,
            2 | 3 => Fault::After,
            _ => Fault::Refused,
        })
    }

    /// The server's line as this kind of server would say it.
    fn as_said(&self, line: Vec<u8>) -> Vec<u8> {
        let text = String::from_utf8_lossy(&line);
        if !text.contains("CAPABILITY") {
            return line;
        }
        let hidden = self.kind.hides();
        text.trim_end()
            .split(' ')
            .filter(|word| {
                let word = word.trim_end_matches(']');
                !hidden.contains(&word)
            })
            .collect::<Vec<_>>()
            .join(" ")
            .replace("IDLE]", "]")
            .into_bytes()
            .into_iter()
            .chain(*b"\r\n")
            .collect()
    }

    fn serve(&self, tcp: TcpStream, config: Arc<rustls::ServerConfig>) -> Option<()> {
        let mut app = BufReader::new(StreamOwned::new(
            rustls::ServerConnection::new(config).unwrap(),
            tcp,
        ));
        let up = TcpStream::connect(("127.0.0.1", plain_port())).expect("Dovecot's plain port");
        let mut server = BufReader::new(up);
        let say = |app: &mut BufReader<StreamOwned<_, TcpStream>>, line: &[u8]| {
            let out: &mut StreamOwned<rustls::ServerConnection, TcpStream> = app.get_mut();
            out.write_all(line).ok()?;
            out.flush().ok()
        };
        let greeting = line_of(&mut server)?;
        say(&mut app, &self.as_said(greeting))?;
        loop {
            // The command whole, its literals too, before any of it goes on.
            let first = line_of(&mut app)?;
            let mut command = first.clone();
            let mut last = first.clone();
            while let Some((size, waits)) = literal(&last) {
                if waits {
                    say(&mut app, b"+ go ahead\r\n")?;
                }
                let mut bytes = vec![0; size];
                app.read_exact(&mut bytes).ok()?;
                command.extend(bytes);
                last = line_of(&mut app)?;
                command.extend(&last);
            }
            let text = String::from_utf8_lossy(&first).trim_end().to_string();
            let (tag, words) = text.split_once(' ')?;
            let fate = self.fate(words);
            let signing = words.starts_with("AUTHENTICATE") || words.starts_with("LOGIN");
            self.seen.lock().unwrap().push(format!(
                "{}{}",
                if signing { "sign in" } else { words },
                fate.map_or(String::new(), |f| format!("  <- {f:?}")),
            ));
            match fate {
                Some(Fault::Before) => return None,
                Some(Fault::Refused) => {
                    say(&mut app, format!("{tag} NO not now\r\n").as_bytes())?;
                    continue;
                }
                _ => {}
            }
            if self.kind == Kind::OneFolder && words.starts_with("UID COPY") {
                command =
                    format!("{tag} {}\r\n", words.replacen("UID COPY", "UID MOVE", 1)).into_bytes();
            }
            // To the server, a literal at a time as it asks for them.
            let mut rest = command.as_slice();
            loop {
                let end = rest.windows(2).position(|w| w == b"\r\n")? + 2;
                let (line, after) = rest.split_at(end);
                server.get_mut().write_all(line).ok()?;
                rest = after;
                let Some((size, waits)) = literal(line) else {
                    break;
                };
                if waits {
                    line_of(&mut server)?;
                }
                server.get_mut().write_all(&rest[..size]).ok()?;
                rest = &rest[size..];
            }
            // Its answer, to the tagged line.
            let mut answer = Vec::new();
            loop {
                let line = line_of(&mut server)?;
                if line.starts_with(b"+") {
                    say(&mut app, &line)?;
                    let more = line_of(&mut app)?;
                    server.get_mut().write_all(&more).ok()?;
                    continue;
                }
                let done = line.starts_with(format!("{tag} ").as_bytes());
                let bye = words.starts_with("LOGOUT") && done;
                let mut last = line.clone();
                answer.extend(self.as_said(line));
                while let Some((size, _)) = literal(&last) {
                    let mut bytes = vec![0; size];
                    server.read_exact(&mut bytes).ok()?;
                    answer.extend(bytes);
                    last = line_of(&mut server)?;
                    answer.extend(&last);
                }
                if done {
                    if fate == Some(Fault::After) {
                        return None;
                    }
                    say(&mut app, &answer)?;
                    if bye {
                        return None;
                    }
                    break;
                }
            }
        }
    }
}

// ------------------------------------------------------------------ the server's truth

/// Another mail app on the same account, on a connection of its own past the relay.
struct Elsewhere(::imap::Session<TcpStream>);

/// Where each message is: its mark (`X-Lab`) and the folders with a copy, one entry a copy.
type Truth = BTreeMap<String, Vec<String>>;

impl Elsewhere {
    fn sign_in(user: &str) -> Self {
        let tcp = TcpStream::connect(("127.0.0.1", plain_port())).expect("Dovecot's plain port");
        let mut client = ::imap::Client::new(tcp);
        client.read_greeting().unwrap();
        Elsewhere(client.login(user, "pass").map_err(|(e, _)| e).unwrap())
    }

    fn folders(&mut self) -> Vec<String> {
        self.0
            .list(Some(""), Some("*"))
            .unwrap()
            .iter()
            .map(|name| name.name().to_string())
            .collect()
    }

    /// (UID, mark, flags) of each message in `folder`.
    fn in_folder(&mut self, folder: &str) -> Vec<(u32, String, String)> {
        let mailbox = self.0.examine(folder).unwrap();
        if mailbox.exists == 0 {
            return Vec::new();
        }
        self.0
            .fetch("1:*", "(UID FLAGS BODY.PEEK[HEADER.FIELDS (X-Lab)])")
            .unwrap()
            .iter()
            .filter_map(|f| {
                let mark = String::from_utf8_lossy(f.header()?)
                    .split_once(':')
                    .map(|(_, mark)| mark.trim().to_string())
                    .unwrap_or_else(|| "?".into());
                Some((f.uid?, mark, format!("{:?}", f.flags())))
            })
            .collect()
    }

    fn truth(&mut self) -> Truth {
        let mut truth = Truth::new();
        for folder in self.folders() {
            for (_, mark, _) in self.in_folder(&folder) {
                truth.entry(mark).or_default().push(folder.clone());
            }
        }
        truth
    }

    fn put(&mut self, folder: &str, raw: &str, seen: bool) {
        let flags = if seen {
            vec![::imap::types::Flag::Seen]
        } else {
            vec![]
        };
        self.0
            .append(folder, raw.as_bytes())
            .flags(flags)
            .finish()
            .unwrap();
    }

    /// The UID of the message marked `mark` in `folder`.
    fn uid(&mut self, folder: &str, mark: &str) -> Option<u32> {
        self.in_folder(folder)
            .into_iter()
            .find(|(_, m, _)| m == mark)
            .map(|(uid, _, _)| uid)
    }

    fn store(&mut self, folder: &str, mark: &str, what: &str) {
        if let Some(uid) = self.uid(folder, mark) {
            self.0.select(folder).unwrap();
            self.0.uid_store(uid.to_string(), what).unwrap();
            self.0.run_command_and_check_ok("UNSELECT").unwrap();
        }
    }

    fn move_to(&mut self, from: &str, mark: &str, to: &str) {
        if let Some(uid) = self.uid(from, mark) {
            self.0.select(from).unwrap();
            self.0.uid_mv(uid.to_string(), to).unwrap();
            self.0.run_command_and_check_ok("UNSELECT").unwrap();
        }
    }
}

/// A message marked `mark`, with this Message-ID, answering `to` where it is a reply.
fn mail(mark: &str, id: &str, subject: &str, reply: Option<&str>, minute: usize) -> String {
    let answers = reply.map_or(String::new(), |root| {
        format!("In-Reply-To: {root}\r\nReferences: {root}\r\n")
    });
    format!(
        "From: Ana <ana@example.com>\r\nTo: me@example.org\r\nSubject: {subject}\r\n\
         Date: Mon, 23 Nov 2026 {:02}:{:02}:00 +0000\r\nMessage-ID: {id}\r\n{answers}\
         X-Lab: {mark}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n\
         This is {mark}.\r\n",
        minute / 60 % 24,
        minute % 60,
    )
}

/// A user of its own for each test, so they run again without cleaning up.
fn new_user(name: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "{name}{}x{}@example.org",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    )
}

fn client(relay: &Relay, user: &str) -> Client {
    let servers = Servers {
        username: user.into(),
        imap: crate::servers::Server::new("127.0.0.1", relay.port, Security::Tls)
            .trusting(FINGERPRINT),
        smtp: crate::servers::Server::new("localhost", 10587, Security::StartTls),
    };
    let client = Client::new(
        "acct".into(),
        user.into(),
        servers,
        Credential::Password("pass".into()),
    );
    if relay.kind == Kind::OneFolder {
        client.state.lock().unwrap().one_folder = true;
    }
    client
}

/// The thread with this first message.
fn thread(root: &str) -> String {
    thread_id(root)
}

/// The folders a message is in, sorted.
fn places(truth: &Truth, mark: &str) -> Vec<String> {
    let mut places = truth.get(mark).cloned().unwrap_or_default();
    places.sort();
    places
}

/// Everything looked at, as the app's own checks do it.
fn look(client: &Client) {
    client.sync_watched(true).unwrap();
    for view in [
        View::Trash,
        View::Spam,
        View::Done,
        View::Sent,
        View::Drafts,
    ] {
        client.threads_page(view, None, 30, None).unwrap();
    }
}

// ------------------------------------------------------------------ one danger at a time

/// Without UIDPLUS a message is taken out with EXPUNGE, which takes every message marked
/// \Deleted: those another mail app only marked (many keep them so, to be undone) stay.
#[test]
#[ignore]
fn live_what_another_app_marked_deleted_is_not_erased() {
    for kind in KINDS {
        let user = new_user("mark");
        let relay = Relay::start(kind, 1);
        let mut other = Elsewhere::sign_in(&user);
        for (n, mark) in ["a", "b", "c"].into_iter().enumerate() {
            other.put(
                "INBOX",
                &mail(mark, &format!("<{mark}@x>"), mark, None, n),
                true,
            );
        }
        other.put("Trash", &mail("t", "<t@x>", "t", None, 9), true);
        other.put("Trash", &mail("u", "<u@x>", "u", None, 9), true);
        let c = client(&relay, &user);
        look(&c);
        other.store("INBOX", "b", "+FLAGS.SILENT (\\Deleted)");
        other.store("Trash", "u", "+FLAGS.SILENT (\\Deleted)");
        c.change(&thread("<a@x>"), Change::Archive).unwrap();
        c.delete_thread(&thread("<t@x>")).unwrap();
        let truth = other.truth();
        assert_eq!(places(&truth, "a"), ["Archive"], "{kind:?}");
        assert_eq!(
            places(&truth, "b"),
            ["INBOX"],
            "{kind:?}: another app's mark erased it"
        );
        assert_eq!(
            places(&truth, "u"),
            ["Trash"],
            "{kind:?}: another app's mark erased it"
        );
        assert_eq!(places(&truth, "t"), Vec::<String>::new(), "{kind:?}");
        // Still marked, as that app left it.
        let marked = other.in_folder("INBOX");
        assert!(marked[0].2.contains("Deleted"), "{kind:?}: {marked:?}");
    }
}

/// Deleted forever from Trash: what is in Trash, never the rest of its conversation (an
/// answer that came since, the user's own in Sent).
#[test]
#[ignore]
fn live_deleting_a_trashed_conversation_forever_leaves_what_is_not_in_trash() {
    for kind in KINDS {
        let user = new_user("fore");
        let relay = Relay::start(kind, 1);
        let mut other = Elsewhere::sign_in(&user);
        other.put("INBOX", &mail("old", "<old@x>", "Trip", None, 1), true);
        let c = client(&relay, &user);
        look(&c);
        c.change(&thread("<old@x>"), Change::Trash).unwrap();
        other.put(
            "INBOX",
            &mail("new", "<new@x>", "Re: Trip", Some("<old@x>"), 2),
            false,
        );
        other.put(
            "Sent",
            &mail("mine", "<mine@x>", "Re: Trip", Some("<old@x>"), 3),
            true,
        );
        look(&c);
        c.delete_thread(&thread("<old@x>")).unwrap();
        let truth = other.truth();
        assert_eq!(places(&truth, "old"), Vec::<String>::new(), "{kind:?}");
        assert_eq!(
            places(&truth, "new"),
            ["INBOX"],
            "{kind:?}: a new answer was erased"
        );
        assert_eq!(
            places(&truth, "mine"),
            ["Sent"],
            "{kind:?}: the user's own was erased"
        );
    }
}

/// A folder the server numbers anew (moved to another server, or made again) has other
/// messages under the numbers Nimbra knew: a change made before the next look must not
/// reach them.
#[test]
#[ignore]
fn live_a_folder_numbered_anew_does_not_change_another_message() {
    for kind in KINDS {
        for delete in [false, true] {
            let user = new_user("anew");
            let relay = Relay::start(kind, 1);
            let mut other = Elsewhere::sign_in(&user);
            let folder = if delete { "Trash" } else { "Work" };
            if !delete {
                other.0.create(folder).unwrap();
            }
            other.put(folder, &mail("junk", "<junk@x>", "Junk", None, 1), true);
            other.put(folder, &mail("dear", "<dear@x>", "Dear", None, 2), true);
            let c = client(&relay, &user);
            look(&c);
            c.threads_page(View::Label(0), Some(&label_id(folder)), 30, None)
                .unwrap();
            // Made again, its messages in another order.
            other.0.delete(folder).unwrap();
            other.0.create(folder).unwrap();
            other.put(folder, &mail("dear", "<dear@x>", "Dear", None, 2), true);
            other.put(folder, &mail("junk", "<junk@x>", "Junk", None, 1), true);
            let result = match delete {
                true => c.delete_thread(&thread("<junk@x>")),
                false => c.change(&thread("<junk@x>"), Change::Trash),
            };
            let truth = other.truth();
            assert_eq!(
                places(&truth, "dear"),
                [folder],
                "{kind:?}: the wrong message went ({result:?})"
            );
        }
    }
}

/// Two messages with one Message-ID (some devices send every message with the same one)
/// are two messages: neither goes for the other's sake.
#[test]
#[ignore]
fn live_two_messages_with_one_message_id_are_both_kept() {
    for kind in KINDS {
        for change in [Change::Archive, Change::Trash] {
            let user = new_user("same");
            let relay = Relay::start(kind, 1);
            let mut other = Elsewhere::sign_in(&user);
            other.put(
                "INBOX",
                &mail("mon", "<scan@x>", "Scan of Monday", None, 1),
                true,
            );
            other.put(
                "INBOX",
                &mail("tue", "<scan@x>", "Scan of Tuesday", None, 99),
                true,
            );
            other.put(
                "Archive",
                &mail("sun", "<scan@x>", "Scan of Sunday", None, 200),
                true,
            );
            let c = client(&relay, &user);
            look(&c);
            c.change(&thread("<scan@x>"), change).unwrap();
            let truth = other.truth();
            for mark in ["mon", "tue", "sun"] {
                assert_eq!(
                    places(&truth, mark).len(),
                    1,
                    "{kind:?} {change:?}: {truth:?}"
                );
            }
            look(&c);
            let _ = c.change(&thread("<scan@x>"), change.inverse().unwrap());
            let truth = other.truth();
            for mark in ["mon", "tue", "sun"] {
                assert_eq!(
                    places(&truth, mark).len(),
                    1,
                    "{kind:?} undone {change:?}: {truth:?}"
                );
            }
        }
    }
}

/// Restore whose connection broke, made again: each message still goes back where it was.
#[test]
#[ignore]
fn live_restore_made_again_still_knows_where_each_message_was() {
    for kind in KINDS {
        for (command, fault) in [
            ("UID", Fault::Before),
            ("UID", Fault::After),
            ("UID", Fault::Refused),
        ] {
            let user = new_user("back");
            let relay = Relay::start(kind, 1);
            let mut other = Elsewhere::sign_in(&user);
            other.0.create("Work").unwrap();
            other.put("Work", &mail("a", "<a@x>", "Plan", None, 1), true);
            let c = client(&relay, &user);
            look(&c);
            c.change(&thread("<a@x>"), Change::Trash).unwrap();
            assert_eq!(places(&other.truth(), "a"), ["Trash"], "{kind:?}");
            relay.fail(command, fault);
            assert!(c.change(&thread("<a@x>"), Change::Untrash).is_err());
            let _ = c.change(&thread("<a@x>"), Change::Untrash);
            assert_eq!(places(&other.truth(), "a"), ["Work"], "{kind:?} {fault:?}");
        }
    }
}

/// A message without a Message-ID stays itself when it moves: undone, it is back.
#[test]
#[ignore]
fn live_a_message_without_an_id_is_known_again_where_it_went() {
    for kind in KINDS {
        for change in [Change::Trash, Change::Archive, Change::Spam] {
            let user = new_user("none");
            let relay = Relay::start(kind, 1);
            let mut other = Elsewhere::sign_in(&user);
            other.0.create("Work").unwrap();
            let raw = mail("a", "<a@x>", "Alarm", None, 1).replace("Message-ID: <a@x>\r\n", "");
            let from = if change == Change::Archive {
                "INBOX"
            } else {
                "Work"
            };
            other.put(from, &raw, true);
            let c = client(&relay, &user);
            look(&c);
            let id = {
                let state = c.state.lock().unwrap();
                state.folders[from]
                    .messages
                    .values()
                    .next()
                    .unwrap()
                    .thread
                    .clone()
            };
            c.change(&id, change).unwrap();
            assert_ne!(places(&other.truth(), "a"), [from], "{kind:?} {change:?}");
            c.change(&id, change.inverse().unwrap()).unwrap();
            assert_eq!(
                places(&other.truth(), "a"),
                [from],
                "{kind:?} {change:?} undone"
            );
        }
    }
}

/// Another app moved a message (from Archive to the inbox) and the app has seen it come but
/// not go, as it looks at the inbox far more often: done with it, the copy in the inbox is
/// not an extra one of a copy in Archive.
#[test]
#[ignore]
fn live_a_message_another_app_moved_is_not_deleted_as_an_extra_copy() {
    for kind in KINDS {
        for change in [Change::Archive, Change::Trash] {
            let user = new_user("moved");
            let relay = Relay::start(kind, 1);
            let mut other = Elsewhere::sign_in(&user);
            other.put("Archive", &mail("a", "<a@x>", "Plan", None, 1), true);
            let c = client(&relay, &user);
            look(&c);
            other.move_to("Archive", "a", "INBOX");
            c.threads_page(View::Inbox, None, 30, None).unwrap();
            c.change(&thread("<a@x>"), change).unwrap();
            assert_eq!(places(&other.truth(), "a").len(), 1, "{kind:?} {change:?}");
        }
    }
}

/// One message of a conversation was deleted: what is done to the conversation after
/// leaves it in Trash.
#[test]
#[ignore]
fn live_a_deleted_message_stays_deleted_when_its_conversation_is_changed() {
    for kind in KINDS {
        let user = new_user("stay");
        let relay = Relay::start(kind, 1);
        let mut other = Elsewhere::sign_in(&user);
        other.0.create("Work").unwrap();
        other.put("INBOX", &mail("a", "<a@x>", "Plan", None, 1), true);
        other.put(
            "INBOX",
            &mail("b", "<b@x>", "Re: Plan", Some("<a@x>"), 2),
            true,
        );
        let c = client(&relay, &user);
        look(&c);
        let id = thread("<a@x>");
        let row = crate::mail::message_row_id(&id, &message_hash("<b@x>"));
        c.change(&row, Change::Trash).unwrap();
        c.change(&id, Change::Archive).unwrap();
        c.change(&id, Change::Unarchive).unwrap();
        let truth = other.truth();
        assert_eq!(places(&truth, "a"), ["INBOX"], "{kind:?}");
        assert_eq!(
            places(&truth, "b"),
            ["Trash"],
            "{kind:?}: back after Done was undone"
        );
        Provider::relabel(&c, &id, &[&label_id("Work")], &["INBOX"]).unwrap();
        let truth = other.truth();
        assert_eq!(places(&truth, "a"), ["Work"], "{kind:?}");
        assert_eq!(
            places(&truth, "b"),
            ["Trash"],
            "{kind:?}: back after a move"
        );
        c.change(&row, Change::Untrash).unwrap();
        assert_eq!(places(&other.truth(), "b"), ["INBOX"], "{kind:?}");
    }
}

/// Emptying Trash takes what is in Trash alone, and a server that drops the connection
/// half way through loses nothing else.
#[test]
#[ignore]
fn live_emptying_trash_takes_trash_alone() {
    for kind in KINDS {
        for fault in [
            None,
            Some(Fault::Before),
            Some(Fault::After),
            Some(Fault::Refused),
        ] {
            let user = new_user("empty");
            let relay = Relay::start(kind, 1);
            let mut other = Elsewhere::sign_in(&user);
            other.put("Trash", &mail("t", "<t@x>", "t", None, 1), true);
            other.put(
                "INBOX",
                &mail("i", "<i@x>", "Re: t", Some("<t@x>"), 2),
                true,
            );
            let c = client(&relay, &user);
            look(&c);
            if let Some(fault) = fault {
                relay.fail("STORE", fault);
                let _ = c.empty_bin(Bin::Trash);
            }
            c.empty_bin(Bin::Trash).unwrap();
            let truth = other.truth();
            assert_eq!(places(&truth, "t"), Vec::<String>::new(), "{kind:?}");
            assert_eq!(places(&truth, "i"), ["INBOX"], "{kind:?}");
        }
    }
}

// ------------------------------------------------------------------ everything at once

/// What the app was asked to do, as its offline queue has it.
#[derive(Clone, Debug)]
enum Asked {
    Change(Change),
    Relabel(Vec<String>, Vec<String>),
    Delete,
}

/// Hours of use in seconds: changes made here while another mail app moves, marks and
/// files mail, new mail comes, the connection drops or the server refuses at any command,
/// and the app is killed and started again. What fails is made again, as the offline queue
/// does. After every step no message is gone that was not deleted for good from Trash or
/// Spam, and none is in a folder twice; at the end the app shows what the server has.
///
/// `NIMBRA_SOAK=<first seed>,<how many>,<steps>` for longer runs.
#[test]
#[ignore]
fn live_nothing_is_lost_or_doubled_whatever_happens() {
    let plan = std::env::var("NIMBRA_SOAK").unwrap_or_else(|_| "1,8,30".into());
    let plan: Vec<u64> = plan.split(',').map(|n| n.parse().unwrap()).collect();
    let (first, runs, steps) = (plan[0], plan[1], plan[2]);
    let next = std::sync::atomic::AtomicU64::new(first);
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::SeqCst);
                    if seed >= first + runs {
                        return;
                    }
                    for kind in KINDS {
                        let run = std::panic::AssertUnwindSafe(|| soak(kind, seed, steps));
                        if std::panic::catch_unwind(run).is_err() {
                            failed.lock().unwrap().push((kind, seed));
                        }
                    }
                }
            });
        }
    });
    let mut failed = failed.into_inner().unwrap();
    failed.sort_by_key(|(_, seed)| *seed);
    assert!(failed.is_empty(), "{} runs: {failed:?}", failed.len());
}

const PLACES: [&str; 7] = ["INBOX", "Work", "Play", "Archive", "Trash", "Junk", "Sent"];

struct Soak {
    kind: Kind,
    seed: u64,
    relay: Running,
    other: Elsewhere,
    /// Every message there is, and the thread it is in.
    mail: BTreeMap<String, String>,
    /// Those deleted for good here.
    deleted: BTreeSet<String>,
    did: Vec<String>,
}

impl Soak {
    /// Nothing gone, nothing twice in a folder.
    fn check(&mut self) -> Truth {
        let truth = self.other.truth();
        for mark in self.mail.keys() {
            let places = places(&truth, mark);
            let mut once = places.clone();
            once.dedup();
            let why = if places.is_empty() && !self.deleted.contains(mark) {
                "is gone"
            } else if once != places {
                "is twice in a folder"
            } else {
                continue;
            };
            let seen = self.relay.seen.lock().unwrap();
            let last = seen.len().saturating_sub(60);
            panic!(
                "{:?} seed {}: {mark} {why}: {places:?}\n{}\n--\n{}",
                self.kind,
                self.seed,
                self.did.join("\n"),
                seen[last..].join("\n"),
            );
        }
        truth
    }
}

fn soak(kind: Kind, seed: u64, steps: u64) {
    let user = new_user(&format!("soak{seed}x"));
    let mut dice = Dice(seed.wrapping_mul(31) + kind as u64);
    let mut s = Soak {
        kind,
        seed,
        relay: Relay::start(kind, seed),
        other: Elsewhere::sign_in(&user),
        mail: BTreeMap::new(),
        deleted: BTreeSet::new(),
        did: Vec::new(),
    };
    for folder in ["Work", "Play"] {
        s.other.0.create(folder).unwrap();
    }
    for _ in 0..12 {
        arrives(&mut s, &mut dice);
    }
    let mut store = Store::temp_held().0;
    let start = |s: &Soak, store: &Arc<Store>| {
        let c = client(&s.relay, &user);
        c.keep_rows_in(store);
        c
    };
    let mut c = start(&s, &store);
    look(&c);
    let mut waiting: Vec<(String, Asked)> = Vec::new();
    for _ in 0..steps {
        s.relay
            .chance
            .store(if dice.below(3) == 0 { 0 } else { 8 }, Ordering::SeqCst);
        match dice.below(12) {
            0 => arrives(&mut s, &mut dice),
            1 | 2 => {
                // The other mail app moves one, or marks it to be deleted later.
                // Not one that is in two places: the app cannot know of the second before it
                // looks, and would add a third.
                let truth = s.other.truth();
                let all: Vec<(String, String)> = truth
                    .iter()
                    .filter(|(_, at)| at.len() == 1)
                    .flat_map(|(m, at)| at.iter().map(|f| (m.clone(), f.clone())))
                    .collect();
                let Some((mark, from)) = dice.pick(&all).cloned() else {
                    continue;
                };
                let to = *dice.pick(&PLACES[..6]).unwrap();
                if dice.below(5) == 0 {
                    s.did.push(format!("other marks {mark} in {from} deleted"));
                    s.other.store(&from, &mark, "+FLAGS.SILENT (\\Deleted)");
                } else if !truth[&mark].iter().any(|f| f == to) {
                    s.did.push(format!("other moves {mark} {from} -> {to}"));
                    s.other.move_to(&from, &mark, to);
                }
            }
            3 => {
                s.did.push("the app is killed and started again".into());
                store = Arc::new(store.temp_killed());
                c = start(&s, &store);
            }
            4 => {
                s.did.push("a look for changes".into());
                let _ = c.sync_watched(true);
            }
            5 if dice.below(3) == 0 => {
                // A folder made again: the same mail, numbered anew in another order.
                s.did.push("Work is numbered anew".into());
                let mut raws: Vec<Vec<u8>> = Vec::new();
                if s.other.0.examine("Work").unwrap().exists > 0 {
                    let all = s.other.0.fetch("1:*", "(BODY.PEEK[])").unwrap();
                    raws = all
                        .iter()
                        .rev()
                        .map(|f| f.body().unwrap().to_vec())
                        .collect();
                }
                s.other.0.run_command_and_check_ok("UNSELECT").ok();
                s.other.0.delete("Work").unwrap();
                s.other.0.create("Work").unwrap();
                for raw in raws {
                    s.other.0.append("Work", &raw).finish().unwrap();
                }
            }
            _ => {
                let threads: Vec<String> = {
                    let state = c.state.lock().unwrap();
                    let all: BTreeSet<&String> = state
                        .folders
                        .values()
                        .flat_map(|k| k.messages.values().map(|e| &e.thread))
                        .collect();
                    all.into_iter().cloned().collect()
                };
                let Some(id) = dice.pick(&threads).cloned() else {
                    continue;
                };
                let labels = |name: &str| {
                    if name == "INBOX" {
                        name.into()
                    } else {
                        label_id(name)
                    }
                };
                let asked = match dice.below(13) {
                    0 | 1 => Asked::Change(Change::Archive),
                    2 | 3 => Asked::Change(Change::Trash),
                    4 => Asked::Change(Change::Untrash),
                    5 => Asked::Change(Change::Spam),
                    6 => Asked::Change(Change::NotSpam),
                    7 => Asked::Change(Change::Unarchive),
                    8 => Asked::Change(Change::Star),
                    9 => Asked::Relabel(vec![labels("Work")], vec!["INBOX".into()]),
                    10 => Asked::Relabel(vec![labels("Play")], vec![]),
                    11 => Asked::Relabel(vec!["INBOX".into()], vec![labels("Work")]),
                    _ => Asked::Delete,
                };
                waiting.push((id, asked));
            }
        }
        make(&mut s, &c, &mut waiting);
        s.check();
    }
    s.relay.chance.store(0, Ordering::SeqCst);
    s.did.push("the server is well again".into());
    make(&mut s, &c, &mut waiting);
    s.check();
    // The app has what the server has, and one started afresh says the same.
    look(&c);
    look(&c);
    let truth = s.check();
    let mut there: Vec<(String, usize)> = Vec::new();
    for folder in PLACES {
        there.push((
            folder.into(),
            truth.values().flatten().filter(|f| *f == folder).count(),
        ));
    }
    let state = c.state.lock().unwrap();
    let shown: Vec<(String, usize)> = PLACES
        .iter()
        .map(|f| {
            (
                f.to_string(),
                state.folders.get(*f).map_or(0, |k| k.messages.len()),
            )
        })
        .collect();
    assert_eq!(
        shown,
        there,
        "{kind:?} seed {seed}: the app shows other mail\n{}",
        s.did.join("\n")
    );
}

/// A new message, on its own or in a conversation there is, some with the Message-ID of
/// another or none.
fn arrives(s: &mut Soak, dice: &mut Dice) {
    let n = s.mail.len();
    let mark = format!("m{n}");
    let root = dice.below(n.max(1));
    let (id, reply) = match dice.below(8) {
        0..=2 if n > 0 => (format!("<m{n}@x>"), Some(format!("<m{root}@x>"))),
        3 if n > 0 => (format!("<m{root}@x>"), None),
        _ => (format!("<m{n}@x>"), None),
    };
    let mut raw = mail(&mark, &id, &format!("About {root}"), reply.as_deref(), n);
    if dice.below(9) == 0 {
        raw = raw.replace(&format!("Message-ID: {id}\r\n"), "");
    }
    let folder = match dice.below(6) {
        0 => "Sent",
        1 => "Work",
        _ => "INBOX",
    };
    s.did
        .push(format!("{mark} comes to {folder}: {id} {reply:?}"));
    s.other.put(folder, &raw, dice.below(2) == 0);
    s.mail.insert(mark, root.to_string());
}

/// Makes what waits, as the offline queue does: in order, stopping at one that did not get
/// through, and passing one the server refused.
fn make(s: &mut Soak, c: &Client, waiting: &mut Vec<(String, Asked)>) {
    while let Some((id, asked)) = waiting.first().cloned() {
        let before = s.other.truth();
        let made = match &asked {
            Asked::Change(change) => c.change(&id, *change),
            Asked::Relabel(add, remove) => {
                let (add, remove): (Vec<&str>, Vec<&str>) = (
                    add.iter().map(String::as_str).collect(),
                    remove.iter().map(String::as_str).collect(),
                );
                Provider::relabel(c, &id, &add, &remove)
            }
            Asked::Delete => {
                // Only what is in Trash, or Spam, may go.
                let binned = |at: &Vec<String>| at.iter().any(|f| f == "Trash" || f == "Junk");
                let made = c.delete_thread(&id);
                let after = s.other.truth();
                for (mark, at) in &before {
                    if binned(at) && !after.contains_key(mark) {
                        s.deleted.insert(mark.clone());
                    }
                }
                made
            }
        };
        let said = match &made {
            Ok(()) => "done".to_string(),
            Err(error) => format!("{error:#}"),
        };
        s.did.push(format!("{asked:?} of {}: {said}", &id[..6]));
        match made {
            Err(error) if error.is::<Offline>() || broken(&error) => return,
            _ => waiting.remove(0),
        };
        s.check();
    }
}
