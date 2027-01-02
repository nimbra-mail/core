//! A scripted IMAP server for tests: TLS on 127.0.0.1 (the certificate of `testdata/`),
//! answering as Dovecot does, with keywords and, where a test asks for it, CONDSTORE. Rules
//! hold up, cut short or refuse the commands a test names; it can allow only so many
//! connections, number a folder anew, and says what each connection asked.

use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rustls::StreamOwned;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use super::exchange_tests::{
    FINGERPRINT, Mail, astring, fetched, in_set, mailbox_arg, read_line, search, uid_next,
};
use super::*;
use crate::testing::Gate;

/// What the scripted server lets a test change.
#[derive(Clone)]
pub(super) struct Setup {
    /// `\*` in PERMANENTFLAGS: a client may make keywords.
    pub(super) may_create: bool,
    /// CONDSTORE: HIGHESTMODSEQ on SELECT, and FETCH's CHANGEDSINCE.
    pub(super) condstore: bool,
    /// The most keywords a folder keeps (Dovecot's maildir: 26): a STORE of one more is
    /// refused with NO.
    pub(super) keywords_most: Option<usize>,
    /// UNSELECT (RFC 3691).
    pub(super) unselect: bool,
    /// As Gmail's servers, with CONDSTORE: LIST-STATUS, and one HIGHESTMODSEQ for the whole
    /// account, so a change to one folder's message moves every folder's.
    pub(super) gmail: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            may_create: true,
            condstore: false,
            keywords_most: None,
            unselect: false,
            gmail: false,
        }
    }
}

/// The folders it has, as Dovecot lists them with SPECIAL-USE.
const DOVE_FOLDERS: &[(&str, &str)] = &[
    ("\\HasNoChildren \\Archive", "Archive"),
    ("\\HasNoChildren \\Drafts", "Drafts"),
    ("\\HasNoChildren", "INBOX"),
    ("\\HasNoChildren \\Junk", "Junk"),
    ("\\HasNoChildren \\Sent", "Sent"),
    ("\\HasNoChildren \\Trash", "Trash"),
    ("\\HasNoChildren", "Work"),
    (ALL_MAIL, "[Gmail]/All Mail"),
];

/// The attributes of Gmail's All Mail, a folder only the tests that give it mail have.
const ALL_MAIL: &str = "\\HasNoChildren \\All";

/// A scripted IMAP server that keeps keywords. Any user signs in with LOGIN.
pub(super) struct Dove {
    port: u16,
    setup: Setup,
    pub(super) folders: Mutex<BTreeMap<String, Vec<Mail>>>,
    /// The last MODSEQ given.
    mod_seq: Mutex<u64>,
    /// Every command but LOGIN, in order, from every connection.
    commands: Mutex<Vec<String>>,
    /// Every command, with the connection it came on.
    log: Mutex<Vec<Asked>>,
    rules: Mutex<Vec<Rule>>,
    /// The UIDVALIDITY of a folder numbered anew (`renumber`).
    renumbered: Mutex<BTreeMap<String, u32>>,
    connections: Mutex<Connections>,
    /// Bytes written in answer to whole messages asked for (`BODY.PEEK[]`).
    body_bytes: AtomicU64,
    stop: AtomicBool,
}

/// One command, as the server saw it.
#[derive(Clone, Debug)]
pub(super) struct Asked {
    /// Which connection, counted from 1 as they came.
    pub(super) connection: usize,
    /// The folder it had open.
    pub(super) folder: Option<String>,
    /// Without its tag; of LOGIN, the word alone.
    pub(super) command: String,
    /// What was sent of the messages asked for whole.
    pub(super) sent: Sent,
}

/// What was sent in answer to messages asked for whole (`BODY.PEEK[]`).
#[derive(Clone, Debug, Default)]
pub(super) struct Sent {
    /// The messages that went whole.
    pub(super) whole: Vec<u32>,
    /// The connection ended inside this one's text.
    pub(super) cut: Option<u32>,
    /// Bytes of mail, a cut one's part too, without what IMAP writes around them.
    pub(super) bytes: u64,
}

impl Sent {
    /// Of a reply written up to `most` bytes. Messages are ASCII here.
    fn of(reply: &str, most: usize) -> Sent {
        let mut sent = Sent::default();
        for (uid, from, to) in texts(reply) {
            let written = most.clamp(from, to) - from;
            sent.bytes += written as u64;
            if most >= to {
                sent.whole.push(uid);
            } else if written > 0 {
                sent.cut = Some(uid);
            }
        }
        sent
    }
}

/// Where each whole message is in a reply: its UID, and its text's start and end.
fn texts(reply: &str) -> Vec<(u32, usize, usize)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(body) = reply[at..].find(" BODY[] {") {
        let size = at + body + " BODY[] {".len();
        let close = size + reply[size..].find('}').unwrap();
        let uid = reply[at..size].rsplit("(UID ").next().unwrap();
        let uid = uid.split(' ').next().unwrap().parse().unwrap();
        let from = close + "}\r\n".len();
        let to = from + reply[size..close].parse::<usize>().unwrap();
        found.push((uid, from, to));
        at = to;
    }
    found
}

/// `reply` with each of its RFC822.SIZE as `size`, or without.
fn with_sizes(reply: &str, size: Option<u32>) -> String {
    let mut parts = reply.split(" RFC822.SIZE ");
    let mut out = parts.next().unwrap().to_string();
    for part in parts {
        if let Some(size) = size {
            out.push_str(&format!(" RFC822.SIZE {size}"));
        }
        out.push_str(part.trim_start_matches(|c: char| c.is_ascii_digit()));
    }
    out
}

impl Asked {
    /// The UIDs of the messages asked for whole, none for any other command.
    pub(super) fn bodies(&self) -> Vec<u32> {
        let Some(set) = self
            .command
            .strip_prefix("UID FETCH ")
            .and_then(|asked| asked.strip_suffix(" (UID BODY.PEEK[])"))
        else {
            return Vec::new();
        };
        set.split(',')
            .flat_map(|part| {
                let (from, to) = part.split_once(':').unwrap_or((part, part));
                from.parse::<u32>().unwrap()..=to.parse().unwrap()
            })
            .collect()
    }
}

/// What becomes of a command a rule is for.
#[derive(Clone)]
pub(super) enum Does {
    /// Answered this much later.
    Delay(Duration),
    /// Answered once the test opens the gate.
    Gate(Arc<Gate>),
    /// The connection ends, the command not answered nor carried out.
    DropBefore,
    /// The connection ends after this many bytes of the answer.
    DropAfter(usize),
    /// The connection ends in the middle of a message asked for whole, once this many went
    /// (in the last one, when there are not so many), whatever their sizes.
    DropInside(usize),
    /// Answered with the first text written as the second, where it is: a server that
    /// describes its mail in a way of its own.
    Rewrite(&'static str, &'static str),
    /// Every RFC822.SIZE in the answer says this, or is left out, whatever the sizes are.
    Sizes(Option<u32>),
    /// Of the messages in the answer, only the last is given.
    Last,
    /// Answered OK with these lines, and not carried out.
    Says(&'static str),
    /// Answered NO with these words, and not carried out.
    No(&'static str),
    /// The server says BYE with these words, and ends the connection.
    Bye(&'static str),
}

/// Commands with `on` in them do `does`: the first `skip` of them aside, and `times` of
/// them. Every rule for a command applies, in the order they were added, until one ends it:
/// a gate and then a drop is a drop when the test says.
struct Rule {
    on: String,
    skip: usize,
    times: usize,
    does: Does,
}

struct Connections {
    /// Made so far.
    made: usize,
    /// Signed in now, and at most at once.
    open: usize,
    most_open: usize,
    /// A sign-in past `limit` of them is refused with NO and these words.
    limit: usize,
    refusal: &'static str,
}

/// A connection signed in, until its thread ends.
struct SignedIn<'a>(&'a Dove);

impl Drop for SignedIn<'_> {
    fn drop(&mut self) {
        self.0.connections.lock().unwrap().open -= 1;
    }
}

/// The server, stopped when dropped.
pub(super) struct DoveRunning(Arc<Dove>);

impl std::ops::Deref for DoveRunning {
    type Target = Dove;
    fn deref(&self) -> &Dove {
        &self.0
    }
}

impl Drop for DoveRunning {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.0.port));
    }
}

impl Dove {
    pub(super) fn start(setup: Setup, mail: Vec<(&str, Vec<Mail>)>) -> DoveRunning {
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
        let mut folders: BTreeMap<String, Vec<Mail>> = DOVE_FOLDERS
            .iter()
            .filter(|(attributes, _)| *attributes != ALL_MAIL)
            .map(|(_, name)| (name.to_string(), Vec::new()))
            .collect();
        for (folder, mail) in mail {
            folders.insert(folder.to_string(), mail);
        }
        let dove = Arc::new(Dove {
            port: listener.local_addr().unwrap().port(),
            setup,
            folders: Mutex::new(folders),
            mod_seq: Mutex::new(10),
            commands: Mutex::default(),
            log: Mutex::default(),
            rules: Mutex::default(),
            renumbered: Mutex::default(),
            connections: Mutex::new(Connections {
                made: 0,
                open: 0,
                most_open: 0,
                limit: usize::MAX,
                refusal: "",
            }),
            body_bytes: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let serving = dove.clone();
        std::thread::spawn(move || {
            for tcp in listener.incoming() {
                if serving.stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(tcp) = tcp else { return };
                let (dove, config) = (serving.clone(), config.clone());
                std::thread::spawn(move || dove.serve(tcp, config));
            }
        });
        DoveRunning(dove)
    }

    pub(super) fn servers(&self) -> Servers {
        Servers {
            username: "ana@example.com".into(),
            imap: crate::servers::Server::new("127.0.0.1", self.port, Security::Tls)
                .trusting(FINGERPRINT),
            smtp: crate::servers::Server::new("127.0.0.1", 1, Security::StartTls),
        }
    }

    pub(super) fn client(&self) -> Client {
        Client::new(
            "a1".into(),
            "ana@example.com".into(),
            self.servers(),
            Credential::Password("pass".into()),
        )
    }

    /// The commands sent since the last call.
    pub(super) fn take_commands(&self) -> Vec<String> {
        std::mem::take(&mut *self.commands.lock().unwrap())
    }

    /// A folder's messages now.
    pub(super) fn mail(&self, folder: &str) -> Vec<Mail> {
        self.folders.lock().unwrap()[folder].clone()
    }

    /// A message comes into a folder, changed now.
    pub(super) fn receive(&self, folder: &str, mut mail: Mail) {
        let mut folders = self.folders.lock().unwrap();
        let mut mod_seq = self.mod_seq.lock().unwrap();
        *mod_seq += 1;
        mail.mod_seq = *mod_seq;
        folders.get_mut(folder).unwrap().push(mail);
    }

    /// Every message of a folder marked `\\Deleted`, as a program that only marks them
    /// leaves them until its next clean-up.
    pub(super) fn mark_deleted(&self, folder: &str) {
        let mut folders = self.folders.lock().unwrap();
        for mail in folders.get_mut(folder).into_iter().flatten() {
            mail.keywords.push("\\Deleted".into());
        }
    }

    /// A message's keywords now.
    pub(super) fn keywords(&self, folder: &str, uid: u32) -> Vec<String> {
        self.folders.lock().unwrap()[folder]
            .iter()
            .find(|m| m.uid == uid)
            .map(|m| m.keywords.clone())
            .unwrap_or_default()
    }

    /// Another client sets (or takes off) a keyword: its MODSEQ moves on.
    pub(super) fn set_keyword(&self, folder: &str, uid: u32, keyword: &str, on: bool) {
        let mut folders = self.folders.lock().unwrap();
        let mut mod_seq = self.mod_seq.lock().unwrap();
        let mail = folders.get_mut(folder).unwrap();
        let m = mail.iter_mut().find(|m| m.uid == uid).unwrap();
        m.keywords.retain(|k| !k.eq_ignore_ascii_case(keyword));
        if on {
            m.keywords.push(keyword.to_string());
        }
        *mod_seq += 1;
        m.mod_seq = *mod_seq;
    }

    /// The next `times` commands with `on` in them do `does`.
    pub(super) fn rule(&self, on: &str, times: usize, does: Does) {
        self.rule_after(0, on, times, does);
    }

    /// `rule`, once `skip` such commands went by.
    pub(super) fn rule_after(&self, skip: usize, on: &str, times: usize, does: Does) {
        self.rules.lock().unwrap().push(Rule {
            on: on.to_string(),
            skip,
            times,
            does,
        });
    }

    /// No rule applies any more. What waits at a gate still does.
    pub(super) fn forget_rules(&self) {
        self.rules.lock().unwrap().clear();
    }

    /// Holds the next command with `on` in it, until the gate given is opened.
    pub(super) fn gate(&self, on: &str) -> Arc<Gate> {
        let gate = Gate::new();
        self.rule(on, 1, Does::Gate(gate.clone()));
        gate
    }

    /// From now on a sign-in past `most` connections is refused with `NO` and `words`.
    pub(super) fn limit_connections(&self, most: usize, words: &'static str) {
        let mut connections = self.connections.lock().unwrap();
        connections.limit = most;
        connections.refusal = words;
    }

    /// Connections made so far, and the most signed in at once.
    pub(super) fn connections(&self) -> (usize, usize) {
        let connections = self.connections.lock().unwrap();
        (connections.made, connections.most_open)
    }

    /// Every command so far, LOGIN too.
    pub(super) fn log(&self) -> Vec<Asked> {
        self.log.lock().unwrap().clone()
    }

    /// Every message asked for whole so far, as its folder and UID, in the order asked.
    pub(super) fn bodies_asked(&self) -> Vec<(String, u32)> {
        self.log()
            .iter()
            .flat_map(|asked| {
                let folder = asked.folder.clone().unwrap_or_default();
                asked
                    .bodies()
                    .into_iter()
                    .map(move |uid| (folder.clone(), uid))
            })
            .collect()
    }

    /// Bytes written so far in answer to whole messages asked for, cut short ones too.
    pub(super) fn body_bytes(&self) -> u64 {
        self.body_bytes.load(Ordering::SeqCst)
    }

    /// The folder is numbered anew: this mail, under another UIDVALIDITY. A connection that
    /// has it open is ended at its next command there, as Dovecot does.
    pub(super) fn renumber(&self, folder: &str, validity: u32, mail: Vec<Mail>) {
        let mut folders = self.folders.lock().unwrap();
        self.renumbered
            .lock()
            .unwrap()
            .insert(folder.to_string(), validity);
        folders.insert(folder.to_string(), mail);
    }

    fn validity(&self, folder: &str) -> u32 {
        let renumbered = self.renumbered.lock().unwrap().get(folder).copied();
        renumbered.unwrap_or_else(|| {
            500 + DOVE_FOLDERS
                .iter()
                .position(|(_, name)| *name == folder)
                // One a test made (CREATE).
                .unwrap_or(DOVE_FOLDERS.len()) as u32
        })
    }

    /// What the rules say of this command, in order.
    fn fate(&self, command: &str) -> Vec<Does> {
        let mut fate = Vec::new();
        for rule in self.rules.lock().unwrap().iter_mut() {
            if !command.contains(&rule.on) {
                continue;
            }
            if rule.skip > 0 {
                rule.skip -= 1;
            } else if rule.times > 0 {
                rule.times -= 1;
                fate.push(rule.does.clone());
            }
        }
        fate
    }

    /// Takes a sign-in, or says why not.
    fn admit(&self) -> std::result::Result<SignedIn<'_>, &'static str> {
        let mut connections = self.connections.lock().unwrap();
        if connections.open >= connections.limit {
            return Err(connections.refusal);
        }
        connections.open += 1;
        connections.most_open = connections.most_open.max(connections.open);
        Ok(SignedIn(self))
    }

    fn serve(&self, tcp: TcpStream, config: Arc<rustls::ServerConfig>) {
        let connection = {
            let mut connections = self.connections.lock().unwrap();
            connections.made += 1;
            connections.made
        };
        let mut tls = StreamOwned::new(rustls::ServerConnection::new(config).unwrap(), tcp);
        if tls
            .write_all(b"* OK Dovecot ready.\r\n")
            .and_then(|()| tls.flush())
            .is_err()
        {
            return;
        }
        let mut stream = BufReader::new(tls);
        // Dropped before the stream closes: a client that opens another connection in place
        // of one the server ended never finds the old one still counted.
        let mut signed_in = None;
        let mut selected: Option<String> = None;
        // The UIDVALIDITY that folder had when it was opened.
        let mut validity = 0;
        let mut read_only = false;
        while let Some(line) = read_line(&mut stream) {
            let (tag, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            let (tag, rest) = (tag.to_string(), rest.to_string());
            let verb = rest.split(' ').next().unwrap_or("").to_ascii_uppercase();
            let login = verb == "LOGIN";
            let shown = if login { "LOGIN" } else { rest.as_str() };
            let entry = {
                let mut log = self.log.lock().unwrap();
                log.push(Asked {
                    connection,
                    folder: selected.clone(),
                    command: shown.to_string(),
                    sent: Sent::default(),
                });
                log.len() - 1
            };
            // What is written instead of the answer, how much of it, and whether the
            // connection goes on after.
            let (mut said, mut most, mut goes_on) = (None, usize::MAX, true);
            let mut inside = None;
            let mut rewrites = Vec::new();
            let (mut sizes, mut last) = (None, false);
            for does in self.fate(shown) {
                match does {
                    Does::Delay(wait) => std::thread::sleep(wait),
                    Does::Gate(gate) => gate.pass(),
                    Does::DropBefore => (most, goes_on) = (0, false),
                    Does::DropAfter(bytes) => (most, goes_on) = (bytes, false),
                    Does::DropInside(after) => (inside, goes_on) = (Some(after), false),
                    Does::Rewrite(from, to) => rewrites.push((from, to)),
                    Does::Sizes(size) => sizes = Some(size),
                    Does::Last => last = true,
                    Does::Says(lines) => said = Some(format!("{lines}{tag} OK done.\r\n")),
                    Does::No(words) => said = Some(format!("{tag} NO {words}\r\n")),
                    Does::Bye(words) => {
                        (said, goes_on) = (Some(format!("* BYE {words}\r\n")), false);
                    }
                }
                if said.is_some() || !goes_on {
                    break;
                }
            }
            if said.is_none()
                && let Some(folder) = selected.as_deref()
                && ["UID", "FETCH", "EXPUNGE"].contains(&verb.as_str())
                && self.validity(folder) != validity
            {
                (said, goes_on) = (Some("* BYE Mailbox was numbered anew.\r\n".into()), false);
            }
            if login && said.is_none() && most > 0 {
                match self.admit() {
                    Ok(admitted) => signed_in = Some(admitted),
                    Err(words) => said = Some(format!("{tag} NO {words}\r\n")),
                }
            }
            let mut reply = match said {
                Some(said) => said,
                None if most == 0 => String::new(),
                None => self.answer(&mut selected, &mut read_only, &tag, &rest),
            };
            if ["SELECT", "EXAMINE"].contains(&verb.as_str())
                && let Some(folder) = selected.as_deref()
            {
                validity = self.validity(folder);
            }
            for (from, to) in rewrites {
                reply = reply.replace(from, to);
            }
            if let Some(size) = sizes {
                reply = with_sizes(&reply, size);
            }
            if last && let Some(at) = reply.rfind("* ") {
                reply.drain(..at);
            }
            if let Some(after) = inside {
                let texts = texts(&reply);
                let last = texts
                    .len()
                    .checked_sub(1)
                    .expect("no whole message to end in");
                let (_, from, to) = texts[after.min(last)];
                most = from + (to - from) / 2;
            }
            let most = most.min(reply.len());
            if rest.contains("BODY.PEEK[]") {
                self.log.lock().unwrap()[entry].sent = Sent::of(&reply, most);
            }
            let reply = &reply.as_bytes()[..most];
            if rest.contains("BODY.PEEK[]") {
                self.body_bytes
                    .fetch_add(reply.len() as u64, Ordering::SeqCst);
            }
            if !goes_on || verb == "LOGOUT" {
                drop(signed_in.take());
            }
            let out = stream.get_mut();
            if out.write_all(reply).and_then(|()| out.flush()).is_err() {
                return;
            }
            if !goes_on || verb == "LOGOUT" {
                return;
            }
        }
    }

    fn capabilities(&self) -> String {
        let condstore = if self.setup.condstore {
            " CONDSTORE ENABLE"
        } else {
            ""
        };
        let unselect = if self.setup.unselect { " UNSELECT" } else { "" };
        let status = if self.setup.gmail {
            " LIST-EXTENDED LIST-STATUS"
        } else {
            ""
        };
        format!("* CAPABILITY IMAP4rev1 LITERAL+ UIDPLUS{condstore}{unselect}{status}\r\n")
    }

    /// A folder's HIGHESTMODSEQ: its messages' highest, or on Gmail's servers the account's.
    fn highest(&self, mail: &[Mail]) -> u64 {
        if self.setup.gmail {
            return *self.mod_seq.lock().unwrap();
        }
        mail.iter().map(|m| m.mod_seq).max().unwrap_or(1)
    }

    /// Every label's copy of a message (the same text) read or unread, as Gmail has it when
    /// another device says so.
    pub(super) fn read_elsewhere(&self, raw: &str, seen: bool) {
        let mut folders = self.folders.lock().unwrap();
        let mut mod_seq = self.mod_seq.lock().unwrap();
        *mod_seq += 1;
        for mail in folders.values_mut().flatten().filter(|m| m.raw == raw) {
            mail.seen = seen;
            mail.mod_seq = *mod_seq;
        }
    }

    fn answer(
        &self,
        selected: &mut Option<String>,
        read_only: &mut bool,
        tag: &str,
        rest: &str,
    ) -> String {
        let (verb, args) = rest.split_once(' ').unwrap_or((rest, ""));
        let verb = verb.to_ascii_uppercase();
        if verb != "LOGIN" {
            self.commands.lock().unwrap().push(rest.to_string());
        }
        match verb.as_str() {
            "CAPABILITY" => format!("{}{tag} OK done.\r\n", self.capabilities()),
            "LOGIN" => format!("{tag} OK Logged in.\r\n"),
            "NOOP" | "ENABLE" | "ID" => format!("{tag} OK done.\r\n"),
            "LOGOUT" => format!("* BYE Logging out\r\n{tag} OK done.\r\n"),
            "LIST" => {
                let (_, pattern) = mailbox_arg(args);
                let (pattern, _) = mailbox_arg(pattern);
                if pattern.is_empty() {
                    return format!("* LIST (\\Noselect) \"/\" \"\"\r\n{tag} OK done.\r\n");
                }
                let status = args.contains("RETURN (STATUS");
                let mut out = String::new();
                for (name, mail) in self.folders.lock().unwrap().iter() {
                    let known = DOVE_FOLDERS.iter().find(|(_, n)| n == name);
                    let attributes = known.map_or("\\HasNoChildren", |(a, _)| a);
                    out.push_str(&format!(
                        "* LIST ({attributes}) \"/\" {}\r\n",
                        astring(name)
                    ));
                    if status {
                        out.push_str(&format!(
                            "* STATUS {} (MESSAGES {} UIDNEXT {} UIDVALIDITY {} HIGHESTMODSEQ {})\r\n",
                            astring(name),
                            mail.len(),
                            uid_next(mail),
                            self.validity(name),
                            self.highest(mail),
                        ));
                    }
                }
                out + &format!("{tag} OK done.\r\n")
            }
            "APPEND" => self.append(tag, args),
            "CREATE" => {
                let (folder, _) = mailbox_arg(args);
                self.folders.lock().unwrap().insert(folder, Vec::new());
                format!("{tag} OK Create completed.\r\n")
            }
            "RENAME" => {
                let (from, to) = mailbox_arg(args);
                let (to, _) = mailbox_arg(to);
                let mut folders = self.folders.lock().unwrap();
                let Some(mail) = folders.remove(&from) else {
                    return format!("{tag} NO Mailbox doesn't exist.\r\n");
                };
                folders.insert(to, mail);
                format!("{tag} OK Rename completed.\r\n")
            }
            // Only one with no mail in it, as some servers have it.
            "DELETE" => {
                let (folder, _) = mailbox_arg(args);
                let mut folders = self.folders.lock().unwrap();
                if folders.get(&folder).is_none_or(|mail| !mail.is_empty()) {
                    return format!("{tag} NO Mailbox cannot be deleted.\r\n");
                }
                folders.remove(&folder);
                format!("{tag} OK Delete completed.\r\n")
            }
            "SELECT" | "EXAMINE" => {
                let (folder, _) = mailbox_arg(args);
                let folders = self.folders.lock().unwrap();
                let Some(mail) = folders.get(&folder) else {
                    return format!("{tag} NO Mailbox doesn't exist.\r\n");
                };
                let mut keywords: Vec<&str> = Vec::new();
                for keyword in mail.iter().flat_map(|m| &m.keywords) {
                    if !keywords.iter().any(|k| k.eq_ignore_ascii_case(keyword)) {
                        keywords.push(keyword);
                    }
                }
                let system = "\\Answered \\Flagged \\Deleted \\Seen \\Draft";
                let flags = [system].into_iter().chain(keywords).collect::<Vec<_>>();
                let star = if self.setup.may_create { " \\*" } else { "" };
                let mut out = format!(
                    "* FLAGS ({})\r\n* OK [PERMANENTFLAGS ({}{star})] Flags permitted.\r\n\
                     * {} EXISTS\r\n* 0 RECENT\r\n\
                     * OK [UIDVALIDITY {}] UIDs valid\r\n* OK [UIDNEXT {}] Predicted next UID\r\n",
                    flags.join(" "),
                    flags.join(" "),
                    mail.len(),
                    self.validity(&folder),
                    uid_next(mail),
                );
                if self.setup.condstore {
                    let highest = self.highest(mail);
                    out.push_str(&format!("* OK [HIGHESTMODSEQ {highest}] Highest\r\n"));
                }
                *read_only = verb == "EXAMINE";
                let mode = if *read_only {
                    "READ-ONLY"
                } else {
                    "READ-WRITE"
                };
                // A server may first tell of flags changed elsewhere (`select_folder`).
                if *read_only && selected.is_some() {
                    out.insert_str(0, "* 1 FETCH (FLAGS (\\Deleted))\r\n");
                }
                *selected = Some(folder);
                out + &format!("{tag} OK [{mode}] {verb} completed.\r\n")
            }
            "STATUS" => {
                let (folder, _) = mailbox_arg(args);
                let folders = self.folders.lock().unwrap();
                let Some(mail) = folders.get(&folder) else {
                    return format!("{tag} NO Mailbox doesn't exist.\r\n");
                };
                format!(
                    "* STATUS {} (MESSAGES {} UNSEEN {} UIDNEXT {})\r\n{tag} OK done.\r\n",
                    astring(&folder),
                    mail.len(),
                    mail.iter().filter(|m| !m.seen).count(),
                    uid_next(mail)
                )
            }
            "UNSELECT" if self.setup.unselect => {
                *selected = None;
                format!("{tag} OK done.\r\n")
            }
            // Erases what is marked \Deleted, without saying so, unless opened with EXAMINE.
            "CLOSE" => {
                if let Some(folder) = selected.take()
                    && !*read_only
                {
                    self.expunge(&folder, tag);
                }
                format!("{tag} OK done.\r\n")
            }
            "EXPUNGE" => match selected.clone() {
                Some(folder) => self.expunge(&folder, tag),
                None => format!("{tag} BAD No mailbox selected.\r\n"),
            },
            // By sequence number: the UIDs of the newest (`newest_uids`).
            "FETCH" => {
                let Some(folder) = selected.clone() else {
                    return format!("{tag} BAD No mailbox selected.\r\n");
                };
                let folders = self.folders.lock().unwrap();
                let mail = &folders[&folder];
                let (set, items) = args.split_once(' ').unwrap_or((args, ""));
                let mut out = String::new();
                for (at, m) in mail.iter().enumerate() {
                    if in_set(at as u32 + 1, set, mail.len() as u32) {
                        out.push_str(&fetched(at + 1, m, items, false));
                    }
                }
                out + &format!("{tag} OK Fetch completed.\r\n")
            }
            "UID" => {
                let Some(folder) = selected.clone() else {
                    return format!("{tag} BAD No mailbox selected.\r\n");
                };
                let (what, args) = args.split_once(' ').unwrap_or((args, ""));
                match what.to_ascii_uppercase().as_str() {
                    "SEARCH" => {
                        let folders = self.folders.lock().unwrap();
                        let criteria = args.strip_prefix("CHARSET UTF-8 ").unwrap_or(args);
                        let found: String = search(&folders[&folder], criteria)
                            .into_iter()
                            .map(|(_, m)| format!(" {}", m.uid))
                            .collect();
                        format!("* SEARCH{found}\r\n{tag} OK Search completed.\r\n")
                    }
                    "FETCH" => self.fetch(&folder, tag, args),
                    "STORE" => self.store(&folder, tag, args),
                    "COPY" => self.copy(&folder, tag, args),
                    "EXPUNGE" => self.expunge(&folder, tag),
                    _ => format!("{tag} BAD Unknown command.\r\n"),
                }
            }
            _ => {
                eprintln!("dove: unknown command {rest}");
                format!("{tag} BAD Unknown command.\r\n")
            }
        }
    }

    /// UID FETCH, with `(CHANGEDSINCE n)` after the items where CONDSTORE is on.
    fn fetch(&self, folder: &str, tag: &str, args: &str) -> String {
        let folders = self.folders.lock().unwrap();
        let mail = &folders[folder];
        let (set, items) = args.split_once(' ').unwrap_or((args, ""));
        let (items, since) = match items.split_once(" (CHANGEDSINCE ") {
            Some((items, since)) => {
                let since: u64 = since.trim_end_matches([')', ' ']).parse().unwrap();
                (
                    format!("{} MODSEQ)", items.trim_end_matches(')')),
                    Some(since),
                )
            }
            None => (items.to_string(), None),
        };
        let largest = uid_next(mail) - 1;
        let mut out = String::new();
        for (at, m) in mail.iter().enumerate() {
            if in_set(m.uid, set, largest) && since.is_none_or(|since| m.mod_seq > since) {
                out.push_str(&fetched(at + 1, m, &items, true));
            }
        }
        out + &format!("{tag} OK Fetch completed.\r\n")
    }

    /// UID COPY `set` `folder`: each copy with a UID of its own there.
    fn copy(&self, folder: &str, tag: &str, args: &str) -> String {
        let (set, to) = args.split_once(' ').unwrap_or((args, ""));
        let (to, _) = mailbox_arg(to);
        let mut folders = self.folders.lock().unwrap();
        let largest = uid_next(&folders[folder]) - 1;
        let copies: Vec<Mail> = folders[folder]
            .iter()
            .filter(|m| in_set(m.uid, set, largest))
            .cloned()
            .collect();
        let Some(target) = folders.get_mut(&to) else {
            return format!("{tag} NO [TRYCREATE] Mailbox doesn't exist.\r\n");
        };
        for mut copy in copies {
            copy.uid = uid_next(target);
            target.push(copy);
        }
        format!("{tag} OK Copy completed.\r\n")
    }

    /// APPEND `folder` `(flags)` `"date"` and the message (`read_line` put it on a line of
    /// its own after them): kept with a UID of its own there, which APPENDUID says.
    fn append(&self, tag: &str, args: &str) -> String {
        let (head, raw) = args.split_once("\r\n").unwrap_or((args, ""));
        let (folder, rest) = mailbox_arg(head);
        let flags: Vec<String> = rest
            .split_once('(')
            .and_then(|(_, flags)| flags.split_once(')'))
            .map(|(flags, _)| flags.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let date = rest
            .split('"')
            .nth(1)
            .unwrap_or("14-Dec-2026 09:30:00 +0000");
        let validity = self.validity(&folder);
        let mut folders = self.folders.lock().unwrap();
        let Some(target) = folders.get_mut(&folder) else {
            return format!("{tag} NO [TRYCREATE] Mailbox doesn't exist.\r\n");
        };
        let mut mod_seq = self.mod_seq.lock().unwrap();
        *mod_seq += 1;
        let uid = uid_next(target);
        target.push(Mail {
            uid,
            seen: flags.iter().any(|flag| flag == "\\Seen"),
            internal_date: date.to_string(),
            raw: raw.to_string(),
            keywords: flags.into_iter().filter(|flag| flag != "\\Seen").collect(),
            mod_seq: *mod_seq,
        });
        format!("{tag} OK [APPENDUID {validity} {uid}] Append completed.\r\n")
    }

    /// EXPUNGE: the messages marked \Deleted (kept among their keywords here) go.
    fn expunge(&self, folder: &str, tag: &str) -> String {
        let mut folders = self.folders.lock().unwrap();
        let mail = folders.get_mut(folder).unwrap();
        let mut out = String::new();
        while let Some(at) = mail
            .iter()
            .position(|m| m.keywords.iter().any(|k| k == "\\Deleted"))
        {
            mail.remove(at);
            out.push_str(&format!("* {} EXPUNGE\r\n", at + 1));
        }
        out + &format!("{tag} OK Expunge completed.\r\n")
    }

    /// UID STORE `set` `+FLAGS.SILENT (...)` or `-FLAGS.SILENT (...)`: keywords and \Seen.
    fn store(&self, folder: &str, tag: &str, args: &str) -> String {
        let mut parts = args.splitn(3, ' ');
        let (set, what, list) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        let on = what.starts_with('+');
        let flags: Vec<&str> = list.trim_matches(['(', ')']).split_whitespace().collect();
        let mut folders = self.folders.lock().unwrap();
        let mut mod_seq = self.mod_seq.lock().unwrap();
        let mail = folders.get_mut(folder).unwrap();
        if on && let Some(most) = self.setup.keywords_most {
            let mut known: Vec<String> = mail
                .iter()
                .flat_map(|m| &m.keywords)
                .map(|k| k.to_ascii_lowercase())
                .collect();
            known.extend(
                flags
                    .iter()
                    .filter(|f| !f.starts_with('\\'))
                    .map(|f| f.to_ascii_lowercase()),
            );
            known.sort();
            known.dedup();
            if known.len() > most {
                return format!("{tag} NO Too many keywords in mailbox ({most} max).\r\n");
            }
        }
        let largest = uid_next(mail) - 1;
        for m in mail.iter_mut().filter(|m| in_set(m.uid, set, largest)) {
            for flag in &flags {
                if flag.eq_ignore_ascii_case("\\Seen") {
                    m.seen = on;
                    continue;
                }
                m.keywords.retain(|k| !k.eq_ignore_ascii_case(flag));
                if on {
                    m.keywords.push(flag.to_string());
                }
            }
            *mod_seq += 1;
            m.mod_seq = *mod_seq;
        }
        format!("{tag} OK Store completed.\r\n")
    }
}
