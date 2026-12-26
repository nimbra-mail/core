//! Setting up a phone from a computer: the settings (`backup`, without a sign-in in them) go
//! straight from one to the other over the local network, once, after the phone scans a code
//! the computer shows. Nothing goes through a server.
//!
//! The code holds the computer's addresses on its network, a port and a 256-bit key made for
//! it alone. Whoever sees the code can take the settings, so it works once and for two
//! minutes, and the computer says which phone took them. Everything after the greeting is
//! sealed with keys made from that key and from both sides' random salts: someone on the
//! network without the code learns nothing, and cannot answer for either side.
//!
//! 1. The computer (`Offer`) listens, and greets a connection with `MAGIC` and its salt.
//! 2. The phone (`receive`) answers with its salt and, sealed, its name.
//! 3. The computer seals the settings. While they are being made again, because an account was
//!    just ticked or unticked, it waits for the new ones (`Offer::withdraw`, `Offer::put`).
//! 4. The phone checks that they are settings and says so.
//!
//! The offer is spent from the first byte of the settings, whether or not the phone's word
//! comes back: it may have them all the same.
//!
//! The code is no link (`SCHEME` is registered to no app), and the apps must only take one
//! from their own camera: a link in an email could otherwise bring someone else's settings.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow, bail};
use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::hkdf;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::backup::{self, Backup};

/// How long a code works.
pub const LIFETIME: Duration = Duration::from_secs(120);

const SCHEME: &str = "nimbra-setup:";
/// The code's and the exchange's version.
const VERSION: &str = "1";
const MAGIC: &[u8; 8] = b"NIMBRA/1";
const KEY: usize = 32;
/// What sealing adds to a message.
const TAG: usize = 16;
/// The most addresses in a code: more would only make it harder to scan.
const MAX_HOSTS: usize = 4;
const MAX_CODE: usize = 256;
/// The longest device name kept, in characters.
const MAX_NAME: usize = 64;
const MAX_HELLO: usize = 1024;
/// What one phone's whole exchange may take.
const EXCHANGE: Duration = Duration::from_secs(30);
/// Connections answered at once: one phone, and room for strays.
const MAX_CONNECTIONS: usize = 8;
const ACCEPT_EVERY: Duration = Duration::from_millis(50);
/// How often a connection with nothing to read, or no room to write, is looked at again.
const TICK: Duration = Duration::from_millis(10);
/// How long the phone looks for the computer. The first time, iOS asks the user whether the
/// app may use the local network, and every connection fails until they answer.
const LOOK_FOR: Duration = Duration::from_secs(30);
const CONNECT: Duration = Duration::from_millis(1500);
const LOOK_AGAIN: Duration = Duration::from_millis(400);

const HELLO: &[u8] = b"nimbra phone setup 1: hello";
const SETTINGS: &[u8] = b"nimbra phone setup 1: settings";
const RECEIVED: &[u8] = b"nimbra phone setup 1: received";

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------- The code

struct Code {
    key: [u8; KEY],
    port: u16,
    hosts: Vec<Ipv4Addr>,
}

impl Code {
    fn write(&self) -> String {
        let hosts: Vec<String> = self.hosts.iter().map(Ipv4Addr::to_string).collect();
        format!(
            "{SCHEME}{VERSION}:{}:{}:{}",
            URL_SAFE_NO_PAD.encode(self.key),
            self.port,
            hosts.join(",")
        )
    }

    fn read(text: &str) -> Result<Code, SetupError> {
        let rest = text
            .trim()
            .strip_prefix(SCHEME)
            .filter(|_| text.len() <= MAX_CODE)
            .ok_or(SetupError::NotACode)?;
        let (version, rest) = rest.split_once(':').ok_or(SetupError::NotACode)?;
        if version != VERSION {
            let newer = version.parse::<u32>().is_ok_and(|v| v > 1);
            return Err(if newer {
                SetupError::Newer
            } else {
                SetupError::NotACode
            });
        }
        Code::read_first(rest).ok_or(SetupError::NotACode)
    }

    /// What follows the version in the first one.
    fn read_first(rest: &str) -> Option<Code> {
        let mut parts = rest.split(':');
        let key = URL_SAFE_NO_PAD.decode(parts.next()?).ok()?;
        let port = parts.next()?.parse().ok().filter(|port| *port != 0)?;
        let hosts = parts.next()?.split(',').map(|host| host.parse().ok());
        let hosts: Vec<Ipv4Addr> = hosts.collect::<Option<_>>()?;
        if parts.next().is_some() || hosts.is_empty() || hosts.len() > MAX_HOSTS {
            return None;
        }
        Some(Code {
            key: key.try_into().ok()?,
            port,
            hosts,
        })
    }
}

/// Whether `text` is a code from a computer, of any version: for a camera to pass over every
/// other code it sees.
pub fn is_code(text: &str) -> bool {
    text.trim().starts_with(SCHEME)
}

// ---------------------------------------------------------------- Sealing

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no secure random source: {e}"))?;
    Ok(bytes)
}

/// The key for one message of one exchange: it seals only that, so its nonce is always zero.
fn sealer(key: &[u8; KEY], salts: &[u8], what: &[u8]) -> LessSafeKey {
    let key = hkdf::Salt::new(hkdf::HKDF_SHA256, salts).extract(key);
    let info = [what];
    let key = key
        .expand(&info, &CHACHA20_POLY1305)
        .expect("a key is shorter than HKDF's limit");
    LessSafeKey::new(UnboundKey::from(key))
}

fn nonce() -> Nonce {
    Nonce::assume_unique_for_key([0; 12])
}

// ---------------------------------------------------------------- The line

/// A moment that comes even if the computer sleeps meanwhile: `Instant` stands still in a
/// Mac's sleep, and the clock on the wall can be set back, so the first of the two counts.
#[derive(Clone, Copy)]
struct Deadline {
    awake: Instant,
    wall: SystemTime,
}

impl Deadline {
    fn after(time: Duration) -> Deadline {
        Deadline {
            awake: Instant::now() + time,
            wall: SystemTime::now() + time,
        }
    }

    fn left(&self) -> Duration {
        let wall = self.wall.duration_since(SystemTime::now());
        self.awake
            .saturating_duration_since(Instant::now())
            .min(wall.unwrap_or_default())
    }

    fn passed(&self) -> bool {
        self.left().is_zero()
    }
}

/// A connection that ends by `until`, however slowly the bytes come, and as soon as `stop`
/// is set.
struct Line<'a> {
    stream: TcpStream,
    until: Deadline,
    stop: &'a AtomicBool,
}

impl<'a> Line<'a> {
    fn new(stream: TcpStream, until: Deadline, stop: &'a AtomicBool) -> Result<Line<'a>> {
        // Not a read or write timeout: Windows says nothing of what went when one runs out.
        stream.set_nonblocking(true)?;
        Ok(Line {
            stream,
            until,
            stop,
        })
    }

    fn goes_on(&self) -> Result<()> {
        if self.stop.load(Ordering::SeqCst) {
            bail!("stopped");
        }
        if self.until.passed() {
            bail!("took too long");
        }
        Ok(())
    }

    /// What `step` read or wrote, once it could.
    fn moved(
        &mut self,
        mut step: impl FnMut(&mut TcpStream) -> std::io::Result<usize>,
    ) -> Result<usize> {
        loop {
            self.goes_on()?;
            match step(&mut self.stream) {
                Ok(0) => bail!("closed"),
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(TICK),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn read(&mut self, mut into: &mut [u8]) -> Result<()> {
        while !into.is_empty() {
            let n = self.moved(|stream| stream.read(into))?;
            into = &mut into[n..];
        }
        Ok(())
    }

    fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let n = self.moved(|stream| stream.write(bytes))?;
            bytes = &bytes[n..];
        }
        Ok(())
    }

    fn send(&mut self, key: &LessSafeKey, message: &[u8]) -> Result<()> {
        let mut sealed = message.to_vec();
        key.seal_in_place_append_tag(nonce(), Aad::empty(), &mut sealed)
            .map_err(|_| anyhow!("could not seal"))?;
        self.write(&u32::try_from(sealed.len())?.to_be_bytes())?;
        self.write(&sealed)
    }

    fn take(&mut self, key: &LessSafeKey, most: usize) -> Result<Vec<u8>> {
        let mut length = [0; 4];
        self.read(&mut length)?;
        let length = u32::from_be_bytes(length) as usize;
        if !(TAG..=most + TAG).contains(&length) {
            bail!("a message of {length} bytes");
        }
        // Grown as it comes, not at once for a length anyone could claim.
        let mut sealed = Vec::new();
        while sealed.len() < length {
            let start = sealed.len();
            sealed.resize(length.min(start + 64 * 1024), 0);
            self.read(&mut sealed[start..])?;
        }
        let opened = key
            .open_in_place(nonce(), Aad::empty(), &mut sealed)
            .map_err(|_| anyhow!("not sealed with this code's key"))?
            .len();
        sealed.truncate(opened);
        Ok(sealed)
    }
}

// ---------------------------------------------------------------- The computer

/// Where an offer is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferState {
    /// The code can be scanned.
    Waiting,
    /// The phone of this name has the settings. The code no longer works.
    Sent { device: String },
    /// They went to the phone of this name, which never said it has them: the connection was
    /// lost, or it left. It may have them, so the code no longer works: make another.
    Unconfirmed { device: String },
    /// Two minutes went by, or it was closed: make another.
    Expired,
}

struct Inside {
    state: OfferState,
    /// Which settings these are: 0 for `Offer::open`'s, then one more for each `put`.
    number: u64,
    /// The number of those a phone has, or may have.
    taken: Option<u64>,
    /// `None` while they are being made again.
    settings: Option<Vec<u8>>,
    /// A phone is being given them: no other is until that fails.
    claimed: bool,
}

struct Shared {
    key: [u8; KEY],
    until: Deadline,
    inside: Mutex<Inside>,
    changed: Condvar,
    /// The offer is over: every connection stops, one being given the settings too.
    over: AtomicBool,
    connections: AtomicUsize,
}

impl Shared {
    fn finish(&self, state: OfferState) {
        let mut inside = locked(&self.inside);
        if inside.state == OfferState::Waiting {
            inside.state = state;
            inside.settings = None;
        }
        self.over.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    fn waiting(&self) -> bool {
        locked(&self.inside).state == OfferState::Waiting
    }
}

/// The computer's side: listens from `open` until a phone has the settings, two minutes
/// passed, or it is dropped.
pub struct Offer {
    code: String,
    shared: Arc<Shared>,
}

impl Offer {
    /// Starts offering `settings` (`backup::export_with`'s bytes) on the local network. An
    /// error says there is no network to do it on, or that listening was refused.
    pub fn open(settings: Vec<u8>) -> Result<Offer> {
        let mut hosts = local_hosts();
        // Tests run on machines without a network too.
        if hosts.is_empty() && cfg!(any(test, feature = "test-support")) {
            hosts.push(Ipv4Addr::LOCALHOST);
        }
        if hosts.is_empty() {
            bail!("not connected to a local network");
        }
        Offer::open_on(settings, hosts, LIFETIME)
    }

    fn open_on(settings: Vec<u8>, hosts: Vec<Ipv4Addr>, lifetime: Duration) -> Result<Offer> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        listener.set_nonblocking(true)?;
        let key = random()?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            key,
            until: Deadline::after(lifetime),
            inside: Mutex::new(Inside {
                state: OfferState::Waiting,
                number: 0,
                taken: None,
                settings: Some(settings),
                claimed: false,
            }),
            changed: Condvar::new(),
            over: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
        });
        let listening = shared.clone();
        std::thread::Builder::new()
            .name("phone-setup".into())
            .spawn(move || listen(&listener, &listening))?;
        Ok(Offer {
            code: Code { key, port, hosts }.write(),
            shared,
        })
    }

    /// What the QR code says. It holds the key: never log it.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The settings are about to change: a phone that asks from now on waits for `put`. Call
    /// it as soon as an account is unticked, so a scan in between never gets it.
    pub fn withdraw(&self) {
        locked(&self.shared.inside).settings = None;
    }

    /// The settings to give from now on. The code stays the same. Returns their number, for
    /// `taken`.
    pub fn put(&self, settings: Vec<u8>) -> u64 {
        let mut inside = locked(&self.shared.inside);
        inside.number += 1;
        if inside.state == OfferState::Waiting {
            inside.settings = Some(settings);
        }
        self.shared.changed.notify_all();
        inside.number
    }

    /// Once `Sent` or `Unconfirmed`, which settings went: the number `put` gave them, 0 for `open`'s.
    /// Not always the last: a choice made while a phone was receiving came too late.
    pub fn taken(&self) -> Option<u64> {
        locked(&self.shared.inside).taken
    }

    pub fn state(&self) -> OfferState {
        locked(&self.shared.inside).state.clone()
    }

    /// How long the code still works.
    pub fn time_left(&self) -> Duration {
        self.shared.until.left()
    }

    /// Stops offering, and giving the settings to a phone if one is receiving them. Dropping
    /// it does the same.
    pub fn close(&self) {
        self.shared.finish(OfferState::Expired);
    }
}

impl Drop for Offer {
    fn drop(&mut self) {
        self.close();
    }
}

fn listen(listener: &TcpListener, shared: &Arc<Shared>) {
    while shared.waiting() {
        // A phone that came in time is let finish.
        if shared.until.passed() && !locked(&shared.inside).claimed {
            shared.finish(OfferState::Expired);
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if shared.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    shared.connections.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let answering = shared.clone();
                let spawned = std::thread::Builder::new()
                    .name("phone-setup-answer".into())
                    .spawn(move || {
                        // Why one failed is nobody's to see: a stray, or a phone that left.
                        let _ = answer(stream, &answering);
                        answering.connections.fetch_sub(1, Ordering::SeqCst);
                    });
                if spawned.is_err() {
                    shared.connections.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(_) => std::thread::sleep(ACCEPT_EVERY),
        }
    }
}

/// One connection, from the greeting to the phone's word that it has the settings.
fn answer(stream: TcpStream, shared: &Shared) -> Result<()> {
    let mut line = Line::new(stream, Deadline::after(EXCHANGE), &shared.over)?;
    let ours: [u8; KEY] = random()?;
    line.write(MAGIC)?;
    line.write(&ours)?;
    let mut theirs = [0; KEY];
    line.read(&mut theirs)?;
    let salts = [ours, theirs].concat();
    let hello = line.take(&sealer(&shared.key, &salts, HELLO), MAX_HELLO)?;
    let device = device_name(&String::from_utf8_lossy(&hello));

    // It has the code.
    {
        let mut inside = locked(&shared.inside);
        if inside.claimed || inside.state != OfferState::Waiting || shared.until.passed() {
            bail!("the code was used");
        }
        inside.claimed = true;
    }
    let Some(settings) = ready(shared, line.until) else {
        locked(&shared.inside).claimed = false;
        bail!("closed");
    };
    // From here on it may have them, whatever comes back.
    let given = line
        .send(&sealer(&shared.key, &salts, SETTINGS), &settings)
        .and_then(|()| line.take(&sealer(&shared.key, &salts, RECEIVED), 0));
    shared.finish(match given {
        Ok(_) => OfferState::Sent { device },
        Err(_) => OfferState::Unconfirmed { device },
    });
    given.map(drop)
}

/// The settings, once they are made, counted as taken. `None` when the offer is over or they
/// did not come by `until`.
fn ready(shared: &Shared, until: Deadline) -> Option<Vec<u8>> {
    let (mut inside, _) = shared
        .changed
        .wait_timeout_while(locked(&shared.inside), until.left(), |inside| {
            inside.settings.is_none() && inside.state == OfferState::Waiting
        })
        .unwrap_or_else(PoisonError::into_inner);
    let settings = inside.settings.clone().filter(|_| !until.passed())?;
    inside.taken = Some(inside.number);
    Some(settings)
}

/// A phone's name as shown: one line, not too long.
fn device_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    name.trim().to_string()
}

/// This computer's addresses a phone on the same network may reach, the likeliest first.
fn local_hosts() -> Vec<Ipv4Addr> {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    ranked(interfaces.into_iter().filter_map(|i| match i.ip() {
        IpAddr::V4(ip) => Some((i.name, ip)),
        IpAddr::V6(_) => None,
    }))
}

fn ranked(interfaces: impl Iterator<Item = (String, Ipv4Addr)>) -> Vec<Ipv4Addr> {
    // Made by virtual machines, containers and VPNs: a phone is rarely on those.
    const VIRTUAL: [&str; 11] = [
        "utun",
        "tun",
        "tap",
        "wg",
        "docker",
        "br-",
        "bridge",
        "veth",
        "virbr",
        "vmnet",
        "vethernet",
    ];
    let mut hosts: Vec<(u8, Ipv4Addr)> = interfaces
        .filter(|(_, ip)| !ip.is_loopback() && !ip.is_unspecified())
        .map(|(name, ip)| {
            let name = name.to_ascii_lowercase();
            let unlikely = VIRTUAL.iter().any(|v| name.starts_with(v));
            let rank = match (unlikely, ip.is_private(), ip.is_link_local()) {
                (false, true, _) => 0,
                (false, false, false) => 1,
                (true, _, false) => 2,
                (_, _, true) => 3,
            };
            (rank, ip)
        })
        .collect();
    hosts.sort_by_key(|(rank, _)| *rank);
    hosts.truncate(MAX_HOSTS);
    hosts.into_iter().map(|(_, ip)| ip).collect()
}

// ---------------------------------------------------------------- The phone

/// Why a phone did not get the settings. The apps say it in their own words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// Not a code from Nimbra on a computer.
    NotACode,
    /// Made by a newer version: update the phone's app.
    Newer,
    /// The computer did not answer: another network, one that keeps devices apart, local
    /// network access refused, or a code that expired.
    NotFound,
    /// The computer answered but did not give the settings: the code was used, or the
    /// connection was lost.
    Interrupted,
    /// `cancel` was set.
    Cancelled,
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SetupError::NotACode => "This is not a code from Nimbra on a computer.",
            SetupError::Newer => "This code was made by a newer version of Nimbra.",
            SetupError::NotFound => "The computer could not be reached.",
            SetupError::Interrupted => "The settings did not come through.",
            SetupError::Cancelled => "Cancelled.",
        })
    }
}

impl std::error::Error for SetupError {}

/// The phone's side: the settings of the computer that shows `code`, as a backup's bytes,
/// checked to be one (`Backup::read`). `device` is this phone's name, for the computer to
/// show. Goes to the local network and blocks, for half a minute at most when nothing answers;
/// setting `cancel` ends that early.
pub fn receive(code: &str, device: &str, cancel: &AtomicBool) -> Result<Vec<u8>, SetupError> {
    let code = Code::read(code)?;
    let stream = connect(&code, cancel, LOOK_FOR)?;
    let settings = exchange(stream, &code.key, &device_name(device), cancel);
    if cancel.load(Ordering::SeqCst) {
        return Err(SetupError::Cancelled);
    }
    settings.map_err(|_| SetupError::Interrupted)
}

fn connect(code: &Code, cancel: &AtomicBool, wait: Duration) -> Result<TcpStream, SetupError> {
    let until = Instant::now() + wait;
    loop {
        for host in &code.hosts {
            if cancel.load(Ordering::SeqCst) {
                return Err(SetupError::Cancelled);
            }
            let address = SocketAddr::from((*host, code.port));
            if let Ok(stream) = TcpStream::connect_timeout(&address, CONNECT)
                && let Some(stream) = greeted(stream, cancel)
            {
                return Ok(stream);
            }
        }
        if Instant::now() >= until {
            return Err(SetupError::NotFound);
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

/// The connection, if it is Nimbra at the other end: the same address can be someone else's
/// on this network.
fn greeted(stream: TcpStream, cancel: &AtomicBool) -> Option<TcpStream> {
    let mut magic = [0; MAGIC.len()];
    let mut line = Line::new(stream, Deadline::after(CONNECT), cancel).ok()?;
    line.read(&mut magic).ok()?;
    (&magic == MAGIC).then_some(line.stream)
}

fn exchange(
    stream: TcpStream,
    key: &[u8; KEY],
    device: &str,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut line = Line::new(stream, Deadline::after(EXCHANGE), cancel)?;
    let mut theirs = [0; KEY];
    line.read(&mut theirs)?;
    let ours: [u8; KEY] = random()?;
    let salts = [theirs, ours].concat();
    line.write(&ours)?;
    line.send(&sealer(key, &salts, HELLO), device.as_bytes())?;
    let settings = line.take(&sealer(key, &salts, SETTINGS), backup::MAX_BYTES)?;
    Backup::read(&settings)?;
    // Not once cancelled: the computer must not say that a phone has them.
    line.send(&sealer(key, &salts, RECEIVED), &[])?;
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;

    fn settings(undo_send: u32) -> Vec<u8> {
        let settings = Settings {
            undo_send,
            ..Settings::default()
        };
        backup::export(&settings, Default::default()).unwrap()
    }

    fn offer(settings: Vec<u8>) -> Offer {
        Offer::open_on(settings, vec![HERE], LIFETIME).unwrap()
    }

    fn scan(code: &str) -> Result<Vec<u8>, SetupError> {
        receive(code, "Camille's iPhone", &AtomicBool::new(false))
    }

    /// `receive` without the half minute it looks for a computer that is not there.
    fn reach(code: &str) -> Result<TcpStream, SetupError> {
        let code = Code::read(code)?;
        connect(&code, &AtomicBool::new(false), Duration::ZERO)
    }

    fn settled(offer: &Offer) -> OfferState {
        let until = Instant::now() + Duration::from_secs(5);
        while offer.state() == OfferState::Waiting && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        offer.state()
    }

    #[test]
    fn a_phone_that_scans_the_code_gets_the_settings_and_the_computer_its_name() {
        let sent = settings(20);
        let offer = offer(sent.clone());
        assert_eq!(offer.state(), OfferState::Waiting);
        assert_eq!(scan(offer.code()).unwrap(), sent);
        let device = "Camille's iPhone".to_string();
        assert_eq!(settled(&offer), OfferState::Sent { device });
    }

    #[test]
    fn a_code_works_once() {
        let offer = offer(settings(10));
        scan(offer.code()).unwrap();
        settled(&offer);
        std::thread::sleep(ACCEPT_EVERY * 4);
        assert_eq!(reach(offer.code()).err(), Some(SetupError::NotFound));
    }

    #[test]
    fn a_code_stops_working_when_its_time_is_up_or_it_is_closed() {
        let short = Duration::from_millis(100);
        let brief = Offer::open_on(settings(10), vec![HERE], short).unwrap();
        assert_eq!(settled(&brief), OfferState::Expired);
        let closed = offer(settings(10));
        let code = closed.code().to_string();
        drop(closed);
        std::thread::sleep(ACCEPT_EVERY * 4);
        assert_eq!(reach(&code).err(), Some(SetupError::NotFound));
    }

    #[test]
    fn another_key_gets_nothing_and_the_code_still_works() {
        let offer = offer(settings(10));
        let real = Code::read(offer.code()).unwrap();
        let guess = Code {
            key: [7; KEY],
            port: real.port,
            hosts: real.hosts,
        };
        assert_eq!(scan(&guess.write()), Err(SetupError::Interrupted));
        assert_eq!(offer.state(), OfferState::Waiting);
        assert!(scan(offer.code()).is_ok());
    }

    #[test]
    fn a_scan_while_the_choice_changes_gets_only_the_new_choice() {
        let offer = offer(settings(5));
        offer.withdraw();
        let code = offer.code().to_string();
        let phone = std::thread::spawn(move || scan(&code));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!phone.is_finished());
        offer.put(settings(30));
        assert_eq!(phone.join().unwrap().unwrap(), settings(30));
        settled(&offer);
        assert_eq!(offer.taken(), Some(1));
        // Too late: the phone has the ones before.
        assert_eq!(offer.put(settings(5)), 2);
        assert_eq!(offer.taken(), Some(1));
    }

    static GOES_ON: AtomicBool = AtomicBool::new(false);

    /// A phone that said hello and reads nothing more by itself, and its salts.
    fn phone_at_hello(offer: &Offer) -> (Line<'static>, [u8; KEY], Vec<u8>) {
        let key = Code::read(offer.code()).unwrap().key;
        let stream = reach(offer.code()).unwrap();
        let mut line = Line::new(stream, Deadline::after(EXCHANGE), &GOES_ON).unwrap();
        let mut theirs = [0; KEY];
        line.read(&mut theirs).unwrap();
        let ours = [1; KEY];
        line.write(&ours).unwrap();
        let salts = [theirs, ours].concat();
        line.send(&sealer(&key, &salts, HELLO), b"Gone").unwrap();
        (line, key, salts)
    }

    fn unconfirmed() -> OfferState {
        OfferState::Unconfirmed {
            device: "Gone".into(),
        }
    }

    /// More than the system keeps for a phone that reads nothing.
    fn long_settings() -> Vec<u8> {
        vec![b' '; backup::MAX_BYTES]
    }

    #[test]
    fn a_phone_that_leaves_before_they_are_sent_leaves_the_code_for_a_second_try() {
        let offer = Offer::open_on(settings(10), vec![HERE], LIFETIME).unwrap();
        // Before its hello: it never asked for them.
        drop(reach(offer.code()).unwrap());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(offer.state(), OfferState::Waiting);
        assert!(scan(offer.code()).is_ok());
    }

    #[test]
    fn a_phone_that_has_them_but_never_says_so_spends_the_code() {
        let offer = offer(settings(10));
        let (mut line, key, salts) = phone_at_hello(&offer);
        let sealed = sealer(&key, &salts, SETTINGS);
        assert_eq!(line.take(&sealed, backup::MAX_BYTES).unwrap(), settings(10));
        drop(line);
        assert_eq!(settled(&offer), unconfirmed());
        assert_eq!(offer.taken(), Some(0));
        std::thread::sleep(ACCEPT_EVERY * 4);
        assert_eq!(reach(offer.code()).err(), Some(SetupError::NotFound));
    }

    #[test]
    fn closing_stops_a_phone_that_is_receiving() {
        let offer = offer(long_settings());
        let (mut line, key, salts) = phone_at_hello(&offer);
        let shared = offer.shared.clone();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(shared.connections.load(Ordering::SeqCst), 1);
        drop(offer);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(shared.connections.load(Ordering::SeqCst), 0);
        let got = line.take(&sealer(&key, &salts, SETTINGS), backup::MAX_BYTES);
        assert!(got.is_err());
        assert_eq!(locked(&shared.inside).state, OfferState::Expired);
    }

    #[test]
    fn a_phone_cancelled_while_receiving_stops_and_does_not_say_it_has_them() {
        let offer = offer(settings(10));
        offer.withdraw();
        let code = offer.code().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = cancel.clone();
        let phone = std::thread::spawn(move || receive(&code, "Gone", &cancelled));
        std::thread::sleep(Duration::from_millis(200));
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(phone.join().unwrap(), Err(SetupError::Cancelled));
        offer.put(settings(10));
        assert_eq!(settled(&offer), unconfirmed());
    }

    #[test]
    fn a_code_expires_while_the_computer_sleeps() {
        let mut asleep = Deadline::after(LIFETIME);
        assert!(!asleep.passed());
        // The wall clock went on, `Instant` did not.
        asleep.wall = SystemTime::now() - Duration::from_secs(1);
        assert!(asleep.passed());
        assert_eq!(asleep.left(), Duration::ZERO);
        // Set back, the wall clock does not make it last.
        let mut set_back = Deadline::after(Duration::ZERO);
        set_back.wall = SystemTime::now() + LIFETIME;
        assert!(set_back.passed());
    }

    #[test]
    fn what_is_not_settings_is_refused_and_not_counted_as_sent() {
        let offer = offer(b"{\"kind\":\"something else\"}".to_vec());
        assert_eq!(scan(offer.code()), Err(SetupError::Interrupted));
        let device = "Camille's iPhone".to_string();
        assert_eq!(settled(&offer), OfferState::Unconfirmed { device });
    }

    #[test]
    fn strays_that_say_nothing_do_not_keep_a_phone_out() {
        let offer = offer(settings(10));
        let port = Code::read(offer.code()).unwrap().port;
        let _strays: Vec<TcpStream> = (0..MAX_CONNECTIONS - 1)
            .map(|_| TcpStream::connect((HERE, port)).unwrap())
            .collect();
        assert!(scan(offer.code()).is_ok());
    }

    #[test]
    fn a_length_longer_than_allowed_is_refused() {
        let offer = offer(settings(10));
        let port = Code::read(offer.code()).unwrap().port;
        let stream = TcpStream::connect((HERE, port)).unwrap();
        let until = Deadline::after(Duration::from_secs(5));
        let mut line = Line::new(stream, until, &GOES_ON).unwrap();
        line.read(&mut [0; MAGIC.len() + KEY]).unwrap();
        line.write(&[0; KEY]).unwrap();
        line.write(&u32::MAX.to_be_bytes()).unwrap();
        assert!(line.read(&mut [0]).is_err());
        assert!(!until.passed());
    }

    #[test]
    fn a_cancelled_scan_stops_looking() {
        let code = Code {
            key: [1; KEY],
            port: 9,
            hosts: vec![HERE],
        };
        let cancelled = AtomicBool::new(true);
        let got = receive(&code.write(), "", &cancelled);
        assert_eq!(got, Err(SetupError::Cancelled));
    }

    #[test]
    fn only_a_computers_code_is_read() {
        let key = URL_SAFE_NO_PAD.encode([3; KEY]);
        let good = format!("nimbra-setup:1:{key}:5000:192.168.1.4,10.0.0.2");
        let code = Code::read(&good).unwrap();
        assert_eq!(code.write(), good);
        assert_eq!((code.port, code.hosts.len()), (5000, 2));
        assert!(is_code(&good) && is_code("nimbra-setup:2:other"));
        assert!(!is_code("https://nimbra.me"));
        let why = |text: &str| Code::read(text).err();
        assert_eq!(why("nimbra-setup:2:other"), Some(SetupError::Newer));
        for bad in [
            "https://nimbra.me".to_string(),
            "nimbra://message/x".to_string(),
            "nimbra-setup:".to_string(),
            "nimbra-setup:1:short:5000:10.0.0.2".to_string(),
            format!("nimbra-setup:1:{key}:0:10.0.0.2"),
            format!("nimbra-setup:1:{key}:5000:"),
            format!("nimbra-setup:1:{key}:5000:example.com"),
            format!("nimbra-setup:1:{key}:5000:1.1.1.1,1.1.1.2,1.1.1.3,1.1.1.4,1.1.1.5"),
            format!("nimbra-setup:1:{key}:5000:10.0.0.2:more"),
            format!("{good}{}", ",10.0.0.3".repeat(40)),
        ] {
            assert_eq!(why(&bad), Some(SetupError::NotACode), "{bad}");
        }
    }

    #[test]
    fn a_name_is_one_short_line() {
        assert_eq!(device_name(" Pixel\n9\u{7} "), "Pixel9");
        assert_eq!(device_name(&"x".repeat(500)).len(), MAX_NAME);
    }

    #[test]
    fn the_code_has_the_wifi_before_virtual_networks_and_never_loopback() {
        let interfaces = [
            ("lo0", [127, 0, 0, 1]),
            ("utun4", [10, 8, 0, 2]),
            ("en5", [169, 254, 9, 9]),
            ("en0", [192, 168, 1, 24]),
            ("bridge100", [192, 168, 64, 1]),
            ("eth0", [130, 60, 1, 2]),
            ("docker0", [172, 17, 0, 1]),
        ];
        let hosts = ranked(
            interfaces
                .map(|(n, ip)| (n.to_string(), ip.into()))
                .into_iter(),
        );
        let shown: Vec<String> = hosts.iter().map(Ipv4Addr::to_string).collect();
        assert_eq!(
            shown,
            ["192.168.1.24", "130.60.1.2", "10.8.0.2", "192.168.64.1"]
        );
    }
}
