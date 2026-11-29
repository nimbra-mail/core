//! Cloudflare WARP for the engine's picture downloads (`private_net::Route::warp`): sites see
//! a Cloudflare address, not the user's. Off unless the user turns it on.
//!
//! - The device: registered once with Cloudflare's WARP API as wgcf does (a new X25519 key,
//!   no account details), identifying itself as Nimbra, and kept in a shared encrypted store
//!   (`STORE`). Turning WARP off forgets it there and at Cloudflare (`forget`).
//! - The tunnel: WireGuard in user space (`boringtun`) over UDP to Cloudflare, and TCP over
//!   it (`smoltcp`), on one thread (`Engine`) that starts with the first download and stops
//!   after `IDLE` without one, so nothing runs while nothing is fetched.
//! - The way in: a SOCKS5 proxy on 127.0.0.1 (`Bridge`) with a user name and password made
//!   for this run, which `fetching` hands to its HTTP client. TLS stays end to end: the
//!   tunnel only carries the client's encrypted bytes. Names are looked up at 1.1.1.1 and
//!   only public addresses are connected to (`private_net::doh_addresses`).
//!
//! The WARP API is Cloudflare's app's, not a documented one: it may change. When it, or
//! the tunnel, fails, downloads fail like being offline and are asked again later; they are
//! never made directly instead.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use serde::{Deserialize, Serialize};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device as PhyDevice, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};

/// Cloudflare's WARP API, at the version wgcf uses.
const API: &str = "https://api.cloudflareclient.com/v0a5641";
/// The shared store the device is kept in, and its record.
const STORE: &str = "warp";
const DEVICE: &str = "device";
/// How long the tunnel stays up without a download.
const IDLE: Duration = Duration::from_secs(30);
/// How long a connection waits for the tunnel to carry its first bytes.
const CONNECT: Duration = Duration::from_secs(10);
/// WireGuard's MTU, as Cloudflare's own clients set it.
const MTU: usize = 1280;
/// Each TCP connection's buffers.
const BUFFER: usize = 64 * 1024;

// ---------------------------------------------------------------- the device

/// A registered WARP device: the keys and addresses its tunnel needs.
#[derive(Clone, Serialize, Deserialize)]
struct Device {
    id: String,
    token: String,
    /// This device's private key, base64.
    private_key: String,
    /// Cloudflare's peer key, base64.
    peer_key: String,
    /// Where the tunnel goes, "host:port".
    endpoint: String,
    v4: Ipv4Addr,
    v6: Option<Ipv6Addr>,
}

/// What registering answers, as far as it is read.
#[derive(Deserialize)]
struct Registered {
    id: String,
    token: String,
    config: RegisteredConfig,
}

#[derive(Deserialize)]
struct RegisteredConfig {
    peers: Vec<Peer>,
    interface: Interface_,
}

#[derive(Deserialize)]
struct Peer {
    public_key: String,
    endpoint: PeerEndpoint,
}

#[derive(Deserialize)]
struct PeerEndpoint {
    host: Option<String>,
    v4: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename = "interface")]
struct Interface_ {
    addresses: Addresses,
}

#[derive(Deserialize)]
struct Addresses {
    v4: Ipv4Addr,
    v6: Option<Ipv6Addr>,
}

impl Device {
    fn from_answer(answer: Registered, private_key: &[u8; 32]) -> Result<Device> {
        let peer = answer
            .config
            .peers
            .into_iter()
            .next()
            .context("WARP gave no peer")?;
        let endpoint = peer
            .endpoint
            .host
            .filter(|host| !host.is_empty())
            .or(peer.endpoint.v4)
            .context("WARP gave no endpoint")?;
        let endpoint = if endpoint.contains(':') {
            endpoint
        } else {
            format!("{endpoint}:2408")
        };
        decode_key(&peer.public_key)?;
        Ok(Device {
            id: answer.id,
            token: answer.token,
            private_key: STANDARD.encode(private_key),
            peer_key: peer.public_key,
            endpoint,
            v4: answer.config.interface.addresses.v4,
            v6: answer.config.interface.addresses.v6,
        })
    }
}

fn decode_key(text: &str) -> Result<[u8; 32]> {
    STANDARD
        .decode(text.trim())
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
        .context("not a WireGuard key")
}

fn api_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .https_only(true)
        .redirects(0)
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .user_agent("Nimbra")
        .build()
}

/// Registers a new device with Cloudflare. Network.
fn register() -> Result<Device> {
    let mut private_key = [0u8; 32];
    getrandom::getrandom(&mut private_key).map_err(|e| anyhow!("no secure random source: {e}"))?;
    let public = PublicKey::from(&StaticSecret::from(private_key));
    let tos = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let answer: Registered = api_agent()
        .post(&format!("{API}/reg"))
        .send_json(serde_json::json!({
            "key": STANDARD.encode(public.as_bytes()),
            "install_id": "",
            "fcm_token": "",
            "tos": tos,
            "model": "Nimbra",
            "serial_number": "",
            "locale": "en_US",
            "key_type": "curve25519",
            "tunnel_type": "wireguard",
        }))
        .map_err(|e| match e {
            ureq::Error::Status(status, _) => anyhow!("WARP refused the device ({status})"),
            ureq::Error::Transport(_) => anyhow!("WARP could not be reached"),
        })?
        .into_json()
        .context("WARP's answer could not be read")?;
    Device::from_answer(answer, &private_key)
}

fn store() -> Result<crate::store::Store> {
    crate::store::Store::open_shared(STORE)
}

/// The device kept, or a new one registered and kept.
fn device() -> Result<Device> {
    let store = store()?;
    if let Some(device) = store.load::<Device>(DEVICE) {
        return Ok(device);
    }
    let device = register()?;
    store.save(DEVICE, &device)?;
    Ok(device)
}

/// Stops the tunnel and forgets the device, here and (as far as it answers) at
/// Cloudflare. For WARP turned off. Blocking (network, briefly).
pub fn forget() {
    if let Some(running) = RUNNING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        running.stop();
    }
    let Ok(store) = store() else {
        return;
    };
    if let Some(device) = store.load::<Device>(DEVICE) {
        let _ = api_agent()
            .delete(&format!("{API}/reg/{}", device.id))
            .set("Authorization", &format!("Bearer {}", device.token))
            .call();
    }
    store.remove(DEVICE);
}

// ---------------------------------------------------------------- the way in

/// The SOCKS5 proxy for this run, started with the first download.
struct Running {
    port: u16,
    user: String,
    password: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Running {
    fn stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Wakes the listener so it sees the flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

/// The proxy downloads go through: `socks5://user:password@127.0.0.1:port`, started now if
/// it is not yet. The device is registered on the first call (network).
pub(crate) fn proxy() -> Result<ureq::Proxy> {
    let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    if running.is_none() {
        *running = Some(start(device()?)?);
    }
    let running = running.as_ref().context("WARP is not running")?;
    ureq::Proxy::new(format!(
        "socks5://{}:{}@127.0.0.1:{}",
        running.user, running.password, running.port
    ))
    .map_err(|e| anyhow!("the WARP proxy could not be used: {e}"))
}

fn random_word() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow!("no secure random source: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn start(device: Device) -> Result<Running> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("the WARP proxy could not start")?;
    let port = listener.local_addr()?.port();
    let (user, password) = (random_word()?, random_word()?);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let engine = Arc::new(Mutex::new(EngineHandle::new(device)));
    let (u, p, s) = (user.clone(), password.clone(), stop.clone());
    std::thread::Builder::new()
        .name("warp-proxy".into())
        .spawn(move || {
            for stream in listener.incoming() {
                if s.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (u, p, engine) = (u.clone(), p.clone(), engine.clone());
                let _ = std::thread::Builder::new()
                    .name("warp-conn".into())
                    .spawn(move || {
                        let _ = serve(stream, &u, &p, &engine);
                    });
            }
        })
        .context("the WARP proxy could not start")?;
    Ok(Running {
        port,
        user,
        password,
        stop,
    })
}

/// One SOCKS5 connection (RFC 1928, user name and password per RFC 1929, CONNECT only).
fn serve(
    mut local: TcpStream,
    user: &str,
    password: &str,
    engine: &Mutex<EngineHandle>,
) -> Result<()> {
    local.set_read_timeout(Some(CONNECT))?;
    let mut head = [0u8; 2];
    local.read_exact(&mut head)?;
    let mut methods = vec![0u8; usize::from(head[1])];
    local.read_exact(&mut methods)?;
    if head[0] != 5 || !methods.contains(&2) {
        local.write_all(&[5, 0xff])?;
        bail!("no acceptable method");
    }
    local.write_all(&[5, 2])?;
    let mut version = [0u8; 2];
    local.read_exact(&mut version)?;
    let mut given_user = vec![0u8; usize::from(version[1])];
    local.read_exact(&mut given_user)?;
    let mut length = [0u8; 1];
    local.read_exact(&mut length)?;
    let mut given_password = vec![0u8; usize::from(length[0])];
    local.read_exact(&mut given_password)?;
    if version[0] != 1 || given_user != user.as_bytes() || given_password != password.as_bytes() {
        local.write_all(&[1, 1])?;
        bail!("refused");
    }
    local.write_all(&[1, 0])?;
    let mut request = [0u8; 4];
    local.read_exact(&mut request)?;
    if request[0] != 5 || request[1] != 1 {
        reply(&mut local, 7)?;
        bail!("only CONNECT");
    }
    let host = match request[3] {
        1 => {
            let mut ip = [0u8; 4];
            local.read_exact(&mut ip)?;
            Ipv4Addr::from(ip).to_string()
        }
        4 => {
            let mut ip = [0u8; 16];
            local.read_exact(&mut ip)?;
            format!("[{}]", Ipv6Addr::from(ip))
        }
        3 => {
            let mut length = [0u8; 1];
            local.read_exact(&mut length)?;
            let mut name = vec![0u8; usize::from(length[0])];
            local.read_exact(&mut name)?;
            String::from_utf8(name).map_err(|_| anyhow!("not a name"))?
        }
        _ => {
            reply(&mut local, 8)?;
            bail!("unknown address type");
        }
    };
    let mut port = [0u8; 2];
    local.read_exact(&mut port)?;
    let port = u16::from_be_bytes(port);
    // Public addresses only, looked up at 1.1.1.1: never the user's network.
    let Ok(addresses) = crate::private_net::doh_addresses(&format!("{host}:{port}")) else {
        reply(&mut local, 2)?;
        bail!("not a public address");
    };
    let target = addresses
        .iter()
        .find(|a| a.is_ipv4())
        .or(addresses.first())
        .copied()
        .context("no address")?;
    let opened = engine
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .open(target);
    let Ok((to_remote, from_remote)) = opened else {
        reply(&mut local, 5)?;
        bail!("the tunnel could not connect");
    };
    // Wait for the first sign of the remote end before saying it is connected.
    reply(&mut local, 0)?;
    local.set_read_timeout(None)?;
    pump(local, to_remote, from_remote);
    Ok(())
}

fn reply(local: &mut TcpStream, code: u8) -> std::io::Result<()> {
    local.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0])
}

/// Copies bytes both ways until either side ends.
fn pump(local: TcpStream, to_remote: SyncSender<Vec<u8>>, from_remote: Receiver<Vec<u8>>) {
    let Ok(mut reader) = local.try_clone() else {
        return;
    };
    let upward = std::thread::spawn(move || {
        let mut buffer = vec![0u8; 16 * 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_remote.send(buffer[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
        // Dropping the sender tells the engine the client is done.
    });
    let mut writer = local;
    while let Ok(bytes) = from_remote.recv() {
        if writer.write_all(&bytes).is_err() {
            break;
        }
    }
    let _ = writer.shutdown(std::net::Shutdown::Both);
    let _ = upward.join();
}

// ---------------------------------------------------------------- the engine

/// A connection's two ends as a client holds them: bytes to the remote, bytes from it.
type Ends = (SyncSender<Vec<u8>>, Receiver<Vec<u8>>);

/// A connection asked of the engine: where to, and where to send its two ends.
struct Open {
    target: SocketAddr,
    reply: Sender<Result<Ends>>,
}

/// Starts the engine thread when a connection is asked for and none is running.
struct EngineHandle {
    device: Device,
    opens: Option<Sender<Open>>,
}

impl EngineHandle {
    fn new(device: Device) -> EngineHandle {
        EngineHandle {
            device,
            opens: None,
        }
    }

    fn open(&mut self, target: SocketAddr) -> Result<Ends> {
        for _ in 0..2 {
            let opens = match &self.opens {
                Some(opens) => opens.clone(),
                None => {
                    let (sender, receiver) = mpsc::channel();
                    let device = self.device.clone();
                    std::thread::Builder::new()
                        .name("warp-tunnel".into())
                        .spawn(move || {
                            if let Ok(mut engine) = Engine::new(&device) {
                                engine.run(receiver);
                            }
                        })
                        .context("the WARP tunnel could not start")?;
                    self.opens = Some(sender.clone());
                    sender
                }
            };
            let (reply, answer) = mpsc::channel();
            if opens.send(Open { target, reply }).is_err() {
                // The engine stopped when idle: start it again.
                self.opens = None;
                continue;
            }
            return answer
                .recv_timeout(CONNECT)
                .map_err(|_| anyhow!("the WARP tunnel did not answer"))?;
        }
        bail!("the WARP tunnel could not start")
    }
}

/// Packets between smoltcp and the tunnel.
#[derive(Default)]
struct Queue {
    inbound: VecDeque<Vec<u8>>,
    outbound: VecDeque<Vec<u8>>,
}

impl PhyDevice for Queue {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(Rx, Tx<'_>)> {
        let packet = self.inbound.pop_front()?;
        Some((Rx(packet), Tx(&mut self.outbound)))
    }

    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.outbound))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = MTU;
        capabilities
    }
}

struct Rx(Vec<u8>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0u8; len];
        let result = f(&mut packet);
        self.0.push_back(packet);
        result
    }
}

/// One connection through the tunnel.
struct Conn {
    /// Bytes from the client, still to be sent.
    pending: VecDeque<u8>,
    from_client: Receiver<Vec<u8>>,
    to_client: SyncSender<Vec<u8>>,
    client_done: bool,
    /// Connected at some point: a socket still connecting cannot receive either.
    established: bool,
    opened: Instant,
}

struct Engine {
    tunn: Tunn,
    udp: UdpSocket,
    iface: Interface,
    queue: Queue,
    sockets: SocketSet<'static>,
    conns: HashMap<SocketHandle, Conn>,
    next_port: u16,
    buffer: Vec<u8>,
}

impl Engine {
    fn new(device: &Device) -> Result<Engine> {
        let secret = StaticSecret::from(decode_key(&device.private_key)?);
        let peer = PublicKey::from(decode_key(&device.peer_key)?);
        let mut index = [0u8; 4];
        getrandom::getrandom(&mut index).map_err(|e| anyhow!("no secure random source: {e}"))?;
        let tunn = Tunn::new(
            secret,
            peer,
            None,
            Some(25),
            u32::from_le_bytes(index) >> 8,
            None,
        );
        let endpoint = resolve_endpoint(&device.endpoint)?;
        let udp = UdpSocket::bind(if endpoint.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
        } else {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
        })?;
        udp.connect(endpoint)?;
        udp.set_read_timeout(Some(Duration::from_millis(5)))?;
        let mut queue = Queue::default();
        let mut seed = [0u8; 8];
        getrandom::getrandom(&mut seed).map_err(|e| anyhow!("no secure random source: {e}"))?;
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = u64::from_le_bytes(seed);
        let mut iface = Interface::new(config, &mut queue, smoltcp::time::Instant::now());
        iface.update_ip_addrs(|addresses| {
            let _ = addresses.push(IpCidr::new(IpAddress::Ipv4(device.v4), 32));
            if let Some(v6) = device.v6 {
                let _ = addresses.push(IpCidr::new(IpAddress::Ipv6(v6), 128));
            }
        });
        // Everything goes into the tunnel: the gateway named here is never used as one.
        let _ = iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Addr::new(172, 16, 0, 1));
        if device.v6.is_some() {
            let _ = iface
                .routes_mut()
                .add_default_ipv6_route(Ipv6Addr::new(0xfd01, 0xdb8, 0x1111, 0, 0, 0, 0, 1));
        }
        let mut port = [0u8; 2];
        getrandom::getrandom(&mut port).map_err(|e| anyhow!("no secure random source: {e}"))?;
        let mut engine = Engine {
            tunn,
            udp,
            iface,
            queue,
            sockets: SocketSet::new(Vec::new()),
            conns: HashMap::new(),
            next_port: 49152 + u16::from_le_bytes(port) % 16000,
            buffer: vec![0u8; 65536],
        };
        engine.handshake();
        Ok(engine)
    }

    fn handshake(&mut self) {
        if let TunnResult::WriteToNetwork(packet) = self
            .tunn
            .format_handshake_initiation(&mut self.buffer, false)
        {
            let _ = self.udp.send(packet);
        }
    }

    fn run(&mut self, opens: Receiver<Open>) {
        let mut last_used = Instant::now();
        let mut timers = Instant::now();
        loop {
            loop {
                match opens.try_recv() {
                    Ok(open) => {
                        let _ = open.reply.send(self.connect(open.target));
                        last_used = Instant::now();
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            self.receive();
            let now = smoltcp::time::Instant::now();
            self.iface.poll(now, &mut self.queue, &mut self.sockets);
            if self.move_bytes() {
                last_used = Instant::now();
            }
            self.iface.poll(now, &mut self.queue, &mut self.sockets);
            self.send();
            if timers.elapsed() >= Duration::from_millis(250) {
                timers = Instant::now();
                match self.tunn.update_timers(&mut self.buffer) {
                    TunnResult::WriteToNetwork(packet) => {
                        let _ = self.udp.send(packet);
                    }
                    TunnResult::Err(
                        boringtun::noise::errors::WireGuardError::ConnectionExpired,
                    ) => {
                        self.handshake();
                    }
                    _ => {}
                }
            }
            if self.conns.is_empty() && last_used.elapsed() >= IDLE {
                // Nothing runs while nothing is fetched; the next download starts it again.
                return;
            }
        }
    }

    fn connect(&mut self, target: SocketAddr) -> Result<Ends> {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; BUFFER]),
            tcp::SocketBuffer::new(vec![0u8; BUFFER]),
        );
        self.next_port = if self.next_port >= 65000 {
            49152
        } else {
            self.next_port + 1
        };
        socket
            .connect(
                self.iface.context(),
                (IpAddress::from(target.ip()), target.port()),
                self.next_port,
            )
            .map_err(|e| anyhow!("the tunnel could not connect: {e}"))?;
        let handle = self.sockets.add(socket);
        let (to_remote, from_client) = mpsc::sync_channel(16);
        let (to_client, from_remote) = mpsc::sync_channel(16);
        self.conns.insert(
            handle,
            Conn {
                pending: VecDeque::new(),
                from_client,
                to_client,
                client_done: false,
                established: false,
                opened: Instant::now(),
            },
        );
        Ok((to_remote, from_remote))
    }

    /// Datagrams from Cloudflare, opened into packets for smoltcp.
    fn receive(&mut self) {
        let mut datagram = vec![0u8; 65536];
        while let Ok(n) = self.udp.recv(&mut datagram) {
            let mut input: &[u8] = &datagram[..n];
            loop {
                match self.tunn.decapsulate(None, input, &mut self.buffer) {
                    TunnResult::WriteToNetwork(packet) => {
                        let _ = self.udp.send(packet);
                        // More may be queued behind it.
                        input = &[];
                        continue;
                    }
                    TunnResult::WriteToTunnelV4(packet, _)
                    | TunnResult::WriteToTunnelV6(packet, _) => {
                        self.queue.inbound.push_back(packet.to_vec());
                    }
                    TunnResult::Done | TunnResult::Err(_) => {}
                }
                break;
            }
            let _ = self.udp.set_read_timeout(Some(Duration::from_millis(1)));
        }
        // Waits longer between looks while nothing is being downloaded.
        let wait = if self.conns.is_empty() { 100 } else { 5 };
        let _ = self.udp.set_read_timeout(Some(Duration::from_millis(wait)));
    }

    /// Packets from smoltcp, sealed and sent to Cloudflare.
    fn send(&mut self) {
        while let Some(packet) = self.queue.outbound.pop_front() {
            if let TunnResult::WriteToNetwork(sealed) =
                self.tunn.encapsulate(&packet, &mut self.buffer)
            {
                let _ = self.udp.send(sealed);
            }
        }
    }

    /// Moves bytes between the sockets and their clients, and drops finished connections.
    /// Whether any moved.
    fn move_bytes(&mut self) -> bool {
        let mut moved = false;
        let mut finished = Vec::new();
        for (handle, conn) in &mut self.conns {
            let socket = self.sockets.get_mut::<tcp::Socket>(*handle);
            loop {
                match conn.from_client.try_recv() {
                    Ok(bytes) => conn.pending.extend(bytes),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        conn.client_done = true;
                        break;
                    }
                }
            }
            if socket.can_send() && !conn.pending.is_empty() {
                let (front, _) = conn.pending.as_slices();
                if let Ok(sent) = socket.send_slice(front) {
                    conn.pending.drain(..sent);
                    moved |= sent > 0;
                }
            }
            while socket.can_recv() {
                let mut chunk = vec![0u8; 16 * 1024];
                match socket.recv_slice(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        chunk.truncate(n);
                        moved = true;
                        if conn.to_client.send(chunk).is_err() {
                            conn.client_done = true;
                            break;
                        }
                    }
                }
            }
            if conn.client_done && conn.pending.is_empty() && socket.may_send() {
                socket.close();
            }
            conn.established |= socket.may_send() || socket.may_recv();
            let ended = conn.established && !socket.may_recv() && !socket.can_recv();
            let never = !conn.established && conn.opened.elapsed() >= CONNECT;
            if never {
                socket.abort();
            }
            if !socket.is_active() || ended || never {
                finished.push(*handle);
            }
        }
        for handle in finished {
            self.conns.remove(&handle);
            self.sockets.remove(handle);
        }
        moved
    }
}

/// Cloudflare's WireGuard endpoint, looked up at 1.1.1.1.
fn resolve_endpoint(endpoint: &str) -> Result<SocketAddr> {
    if let Ok(address) = endpoint.parse::<SocketAddr>() {
        return Ok(address);
    }
    let addresses = crate::private_net::doh_addresses_direct(endpoint)
        .map_err(|_| anyhow!("WARP's endpoint could not be found"))?;
    addresses
        .iter()
        .find(|a| a.is_ipv4())
        .or(addresses.first())
        .copied()
        .context("WARP's endpoint could not be found")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device registered by hand: NIMBRA_WARP_TEST holds a folder with `reg.json` (the
    /// registration's answer) and `key.raw` (the private key's 32 bytes).
    fn test_device() -> Device {
        let folder =
            std::path::PathBuf::from(std::env::var("NIMBRA_WARP_TEST").expect("NIMBRA_WARP_TEST"));
        let answer: Registered =
            serde_json::from_slice(&std::fs::read(folder.join("reg.json")).unwrap()).unwrap();
        let key: [u8; 32] = std::fs::read(folder.join("key.raw"))
            .unwrap()
            .try_into()
            .unwrap();
        Device::from_answer(answer, &key).unwrap()
    }

    #[test]
    #[ignore = "network: needs a registered WARP device in NIMBRA_WARP_TEST"]
    fn live_a_download_goes_through_warp() {
        let running = start(test_device()).unwrap();
        let proxy = ureq::Proxy::new(format!(
            "socks5://{}:{}@127.0.0.1:{}",
            running.user, running.password, running.port
        ))
        .unwrap();
        let agent = ureq::AgentBuilder::new()
            .proxy(proxy)
            .timeout(Duration::from_secs(20))
            .build();
        let started = Instant::now();
        let trace = agent
            .get("https://www.cloudflare.com/cdn-cgi/trace")
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        println!("first answer in {:?}", started.elapsed());
        assert!(trace.lines().any(|line| line == "warp=on"), "{trace}");
        let icon = agent.get("https://github.com/favicon.ico").call().unwrap();
        let mut bytes = Vec::new();
        icon.into_reader().read_to_end(&mut bytes).unwrap();
        assert!(bytes.len() > 1000, "{} bytes", bytes.len());
        // Without the password, nothing.
        let stranger = ureq::AgentBuilder::new()
            .proxy(ureq::Proxy::new(format!("socks5://x:y@127.0.0.1:{}", running.port)).unwrap())
            .timeout(Duration::from_secs(5))
            .build();
        assert!(
            stranger
                .get("https://github.com/favicon.ico")
                .call()
                .is_err()
        );
        // Nor to an address that is not public.
        assert!(agent.get("https://127.0.0.1/").call().is_err());
        running.stop();
    }

    #[test]
    fn a_registration_answer_gives_a_device_or_an_error() {
        let answer = serde_json::json!({
            "id": "dev-1",
            "token": "tok",
            "config": {
                "peers": [{
                    "public_key": "bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=",
                    "endpoint": {"host": "engage.cloudflareclient.com:2408", "v4": "162.159.192.1:0"}
                }],
                "interface": {"addresses": {"v4": "172.16.0.2", "v6": "2606:4700:110:8a36::1"}}
            }
        });
        let device =
            Device::from_answer(serde_json::from_value(answer).unwrap(), &[7u8; 32]).unwrap();
        assert_eq!(device.endpoint, "engage.cloudflareclient.com:2408");
        assert_eq!(device.v4, Ipv4Addr::new(172, 16, 0, 2));
        assert!(device.v6.is_some());
        assert_eq!(decode_key(&device.private_key).unwrap(), [7u8; 32]);

        let no_peer = serde_json::json!({
            "id": "d", "token": "t",
            "config": {"peers": [], "interface": {"addresses": {"v4": "172.16.0.2"}}}
        });
        assert!(Device::from_answer(serde_json::from_value(no_peer).unwrap(), &[7u8; 32]).is_err());
        let bad_key = serde_json::json!({
            "id": "d", "token": "t",
            "config": {
                "peers": [{"public_key": "short", "endpoint": {"host": "e.example:2408"}}],
                "interface": {"addresses": {"v4": "172.16.0.2"}}
            }
        });
        assert!(Device::from_answer(serde_json::from_value(bad_key).unwrap(), &[7u8; 32]).is_err());
    }
}
