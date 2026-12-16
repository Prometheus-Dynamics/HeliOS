//! PhotonVision's time-sync protocol (photon-targeting's `TimeSyncClient` and `TimeSyncServer`
//! natives), as the pinned release has it (v2027.0.0-alpha-2, `photon-targeting/src/main/native/
//! cpp/net/TimeSync*.cpp`). Robots run the server (PhotonLib); PhotonVision runs the client toward
//! the robot, or the server itself when it hosts NetworkTables.
//!
//! - UDP, port chosen by the caller (5810). Little-endian, packed as WPILib structs:
//!   ping `{u8 version = 1, u8 message_id = 1, u64 client_time}` (10 bytes), pong the ping with
//!   `message_id = 2` and `u64 server_time` appended (18 bytes).
//! - The client pings every interval (first one an interval after start) from a socket connected to
//!   the server, and takes a pong only if it answers its latest ping. Its offset is
//!   `server_time - rtt2 / 2 - client_time`, with `rtt2 = pong_local_time - client_time`, through
//!   WPILib's 30-sample `MedianFilter`.
//! - Both ends read the clock `wpi::nt::Now` reads, that is `NetworkTablesJNI.now()`: the adapter
//!   calls it through the JVM, so it is the same clock whatever its unit or mocking.
//! - As in the original, a null handle prints and returns, and nothing here throws.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use jni::JNIEnv;
use jni::objects::{JClass, JString, JValue};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jdouble, jint, jlong, jobject};

use super::Result;

pub const VERSION: u8 = 1;
pub const PING_ID: u8 = 1;
pub const PONG_ID: u8 = 2;
pub const PING_LEN: usize = 10;
pub const PONG_LEN: usize = 18;

/// How often a blocked socket wakes to see whether it was stopped.
const STOP_POLL: Duration = Duration::from_millis(50);

/// The clock both ends stamp with (`wpi::nt::Now`).
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ping {
    pub version: u8,
    pub message_id: u8,
    pub client_time: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pong {
    pub ping: Ping,
    pub server_time: u64,
}

pub fn pack_ping(p: Ping) -> [u8; PING_LEN] {
    let mut b = [0; PING_LEN];
    b[0] = p.version;
    b[1] = p.message_id;
    b[2..10].copy_from_slice(&p.client_time.to_le_bytes());
    b
}

pub fn unpack_ping(b: &[u8]) -> Option<Ping> {
    let b: &[u8; PING_LEN] = b.get(..PING_LEN)?.try_into().ok()?;
    Some(Ping { version: b[0], message_id: b[1], client_time: u64::from_le_bytes(b[2..10].try_into().ok()?) })
}

pub fn pack_pong(p: Pong) -> [u8; PONG_LEN] {
    let mut b = [0; PONG_LEN];
    b[..PING_LEN].copy_from_slice(&pack_ping(p.ping));
    b[10..18].copy_from_slice(&p.server_time.to_le_bytes());
    b
}

pub fn unpack_pong(b: &[u8]) -> Option<Pong> {
    if b.len() != PONG_LEN {
        return None;
    }
    Some(Pong { ping: unpack_ping(b)?, server_time: u64::from_le_bytes(b[10..18].try_into().ok()?) })
}

/// WPILib's `MedianFilter<int64_t>`: the median of the last `size` values, the two middle values'
/// mean (truncated) when there is an even count.
pub struct MedianFilter {
    size: usize,
    ordered: Vec<i64>,
    /// Oldest first.
    buffer: std::collections::VecDeque<i64>,
}

impl MedianFilter {
    pub fn new(size: usize) -> Self {
        MedianFilter { size, ordered: Vec::with_capacity(size + 1), buffer: std::collections::VecDeque::with_capacity(size + 1) }
    }

    pub fn calculate(&mut self, next: i64) -> i64 {
        let at = self.ordered.iter().position(|&e| e >= next).unwrap_or(self.ordered.len());
        self.ordered.insert(at, next);
        let mut n = self.ordered.len();
        if n > self.size {
            if let Some(oldest) = self.buffer.pop_front()
                && let Some(i) = self.ordered.iter().position(|&e| e == oldest)
            {
                self.ordered.remove(i);
            }
            n -= 1;
        }
        self.buffer.push_back(next);
        if !n.is_multiple_of(2) {
            self.ordered[n / 2]
        } else {
            self.ordered[n / 2 - 1].wrapping_add(self.ordered[n / 2]) / 2
        }
    }
}

/// `TimeSyncClient::Metadata`, as `TimeSyncClient.PingMetadata` receives it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub offset: i64,
    pub rtt2: i64,
    pub pings_sent: u64,
    pub pongs_received: u64,
    pub last_pong_time: u64,
}

/// A background thread and the flag that stops it.
struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(name: &str, body: impl FnOnce(Arc<AtomicBool>) + Send + 'static) -> Option<Worker> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        match std::thread::Builder::new().name(name.into()).spawn(move || body(flag)) {
            Ok(thread) => Some(Worker { stop, thread: Some(thread) }),
            Err(e) => {
                eprintln!("{name}: ERROR: could not start its thread: {e}");
                None
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub struct Client {
    server: String,
    port: u16,
    interval: Duration,
    clock: Clock,
    metadata: Arc<Mutex<Metadata>>,
    worker: Option<Worker>,
}

impl Client {
    pub fn new(server: &str, port: u16, interval: Duration, clock: Clock) -> Client {
        Client { server: server.into(), port, interval, clock, metadata: Arc::default(), worker: None }
    }

    pub fn start(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let Some(addr) = (self.server.as_str(), self.port).to_socket_addrs().ok().and_then(|mut a| a.find(SocketAddr::is_ipv4))
        else {
            eprintln!("TimeSyncClient: ERROR: cannot resolve {}:{}", self.server, self.port);
            return;
        };
        let socket = match UdpSocket::bind(("0.0.0.0", 0)).and_then(|s| s.connect(addr).map(|()| s)) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("TimeSyncClient: ERROR: socket to {addr}: {e}");
                return;
            }
        };
        let (interval, clock, metadata) = (self.interval.max(Duration::from_millis(1)), self.clock.clone(), self.metadata.clone());
        self.worker = Worker::spawn("TimeSyncClient", move |stop| client_loop(socket, interval, clock, metadata, stop));
    }

    pub fn offset(&self) -> i64 {
        self.metadata.lock().map(|m| m.offset).unwrap_or(0)
    }

    pub fn metadata(&self) -> Metadata {
        self.metadata.lock().map(|m| *m).unwrap_or_default()
    }
}

fn client_loop(socket: UdpSocket, interval: Duration, clock: Clock, metadata: Arc<Mutex<Metadata>>, stop: Arc<AtomicBool>) {
    let mut filter = MedianFilter::new(30);
    let mut last_ping: Option<Ping> = None;
    let mut next_tick = Instant::now() + interval;
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next_tick {
            // Ping whether or not the last one was answered, as the original does.
            let ping = Ping { version: VERSION, message_id: PING_ID, client_time: clock() };
            match socket.send(&pack_ping(ping)) {
                Ok(PING_LEN) => {
                    if let Ok(mut m) = metadata.lock() {
                        m.pings_sent += 1;
                    }
                    last_ping = Some(ping);
                }
                Ok(n) => eprintln!("TimeSyncClient: ERROR: Didn't send the whole ping out? sent {n} bytes"),
                Err(e) => eprintln!("TimeSyncClient: ERROR: ping: {e}"),
            }
            while next_tick <= now {
                next_tick += interval;
            }
            continue;
        }
        let _ = socket.set_read_timeout(Some((next_tick - now).min(STOP_POLL)));
        let Ok(n) = socket.recv(&mut buf) else {
            continue; // timeout, or the server's port refused the last ping
        };
        let pong_local_time = clock();
        let Some(pong) = unpack_pong(&buf[..n]) else {
            eprintln!("TimeSyncClient: ERROR: Got {n} bytes for pong?");
            continue;
        };
        if pong.ping.version != VERSION || pong.ping.message_id != PONG_ID {
            continue;
        }
        let Some(ping) = last_ping.filter(|p| p.client_time == pong.ping.client_time) else {
            continue;
        };
        let rtt2 = pong_local_time.wrapping_sub(ping.client_time);
        let offset = pong.server_time.wrapping_sub(rtt2 / 2).wrapping_sub(ping.client_time) as i64;
        let filtered = filter.calculate(offset);
        if let Ok(mut m) = metadata.lock() {
            m.offset = filtered;
            m.rtt2 = rtt2 as i64;
            m.pongs_received += 1;
            m.last_pong_time = pong_local_time;
        }
    }
}

pub struct Server {
    port: u16,
    clock: Clock,
    worker: Option<Worker>,
}

impl Server {
    pub fn new(port: u16, clock: Clock) -> Server {
        Server { port, clock, worker: None }
    }

    pub fn start(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let socket = match UdpSocket::bind(("0.0.0.0", self.port)) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("TimeSyncServer: ERROR: bind 0.0.0.0:{}: {e}", self.port);
                return;
            }
        };
        let _ = socket.set_read_timeout(Some(STOP_POLL));
        let clock = self.clock.clone();
        self.worker = Worker::spawn("TimeSyncServer", move |stop| server_loop(socket, clock, stop));
    }
}

fn server_loop(socket: UdpSocket, clock: Clock, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        let Ok((n, sender)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let Some(ping) = unpack_ping(&buf[..n]) else {
            continue;
        };
        if ping.version != VERSION {
            eprintln!("TimeSyncServer: ERROR: Bad version from client?");
            continue;
        }
        if ping.message_id != PING_ID {
            eprintln!("TimeSyncServer: ERROR: Bad message id from client?");
            continue;
        }
        let pong = Pong { ping: Ping { message_id: PONG_ID, ..ping }, server_time: clock() };
        if !matches!(socket.send_to(&pack_pong(pong), sender), Ok(PONG_LEN)) {
            eprintln!("TimeSyncServer: ERROR: Didn't send the whole pong back?");
        }
    }
}

/// `wpi::nt::Now` as Java sees it: `NetworkTablesJNI.now()`, called through the JVM from any thread.
fn nt_clock(env: &mut JNIEnv) -> Result<Clock> {
    let vm = env.get_java_vm()?;
    let class = env.find_class("org/wpilib/networktables/NetworkTablesJNI")?;
    let method = env.get_static_method_id(&class, "now", "()J")?;
    let class = env.new_global_ref(class)?;
    Ok(Arc::new(move || {
        let Ok(mut env) = vm.attach_current_thread_permanently() else {
            return 0;
        };
        let jclass: &JClass = class.as_obj().into();
        // SAFETY: `method` is `NetworkTablesJNI.now()J`, looked up on this class; no arguments.
        let now = unsafe { env.call_static_method_unchecked(jclass, method, ReturnType::Primitive(Primitive::Long), &[]) };
        match now.and_then(|v| v.j()) {
            Ok(t) => t as u64,
            Err(_) => {
                let _ = env.exception_clear();
                0
            }
        }
    }))
}

fn null(what: &str) {
    eprintln!("Got invalid pointer?? {what}");
}

// --- photon-targeting's natives (org/photonvision/jni/TimeSyncClient, TimeSyncServer)

pub fn client_create(env: &mut JNIEnv, server: jobject, port: jint, interval: jdouble) -> Result<jlong> {
    // SAFETY: TimeSyncClient.create passes a String.
    let server = unsafe { JString::from_raw(server) };
    let server: String = env.get_string(&server)?.into();
    let clock = nt_clock(env)?;
    // The original turns the interval into whole milliseconds.
    let interval = Duration::from_millis((interval * 1000.0).max(0.0) as u64);
    Ok(Box::into_raw(Box::new(Client::new(&server, port as u16, interval, clock))) as jlong)
}

fn client<'a>(h: jlong) -> Option<&'a mut Client> {
    // SAFETY: a handle from `client_create`, not yet stopped (TimeSyncClient's own contract).
    (h != 0).then(|| unsafe { &mut *(h as *mut Client) })
}

pub fn client_start(_: &mut JNIEnv, h: jlong) -> Result<()> {
    match client(h) {
        Some(c) => c.start(),
        None => null("TimeSyncClient.start"),
    }
    Ok(())
}

/// Stops and frees, as the original's `stop` does.
pub fn client_stop(_: &mut JNIEnv, h: jlong) -> Result<()> {
    if h == 0 {
        null("TimeSyncClient.stop");
        return Ok(());
    }
    // SAFETY: as in `client`; Java zeroes its handle after this call.
    drop(unsafe { Box::from_raw(h as *mut Client) });
    Ok(())
}

pub fn client_get_offset(_: &mut JNIEnv, h: jlong) -> Result<jlong> {
    Ok(match client(h) {
        Some(c) => c.offset(),
        None => {
            null("TimeSyncClient.getOffset");
            0
        }
    })
}

pub fn client_get_latest_metadata(env: &mut JNIEnv, h: jlong) -> Result<jobject> {
    let Some(c) = client(h) else {
        null("TimeSyncClient.getLatestMetadata");
        return Ok(std::ptr::null_mut());
    };
    let m = c.metadata();
    let args = [m.offset, m.pings_sent as i64, m.pongs_received as i64, m.last_pong_time as i64, m.rtt2].map(JValue::Long);
    let o = env.new_object("org/photonvision/jni/TimeSyncClient$PingMetadata", "(JJJJJ)V", &args)?;
    Ok(o.into_raw())
}

pub fn server_create(env: &mut JNIEnv, port: jint) -> Result<jlong> {
    let clock = nt_clock(env)?;
    Ok(Box::into_raw(Box::new(Server::new(port as u16, clock))) as jlong)
}

pub fn server_start(_: &mut JNIEnv, h: jlong) -> Result<()> {
    if h == 0 {
        null("TimeSyncServer.start");
        return Ok(());
    }
    // SAFETY: a handle from `server_create`, not yet stopped.
    unsafe { &mut *(h as *mut Server) }.start();
    Ok(())
}

pub fn server_stop(_: &mut JNIEnv, h: jlong) -> Result<()> {
    if h == 0 {
        null("TimeSyncServer.stop");
        return Ok(());
    }
    // SAFETY: as in `server_start`; Java zeroes its handle after this call.
    drop(unsafe { Box::from_raw(h as *mut Server) });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The byte layout photonlibpy's own server uses (`struct.pack("<BBQ")`, `"<BBQQ"`).
    #[test]
    fn layout_is_photonlibpys() {
        let ping = Ping { version: 1, message_id: 1, client_time: 0x0102_0304_0506_0708 };
        assert_eq!(pack_ping(ping), [1, 1, 8, 7, 6, 5, 4, 3, 2, 1]);
        let pong = Pong { ping: Ping { message_id: 2, ..ping }, server_time: 0x1112_1314_1516_1718 };
        assert_eq!(pack_pong(pong), [1, 2, 8, 7, 6, 5, 4, 3, 2, 1, 0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11]);
        assert_eq!(unpack_pong(&pack_pong(pong)), Some(pong));
        assert_eq!(unpack_pong(&pack_pong(pong)[..17]), None);
    }

    /// WPILib's MedianFilter: odd count the middle, even count the truncated mean of the two
    /// middles, the oldest value leaving once the window is full.
    #[test]
    fn median_filter_is_wpilibs() {
        let mut f = MedianFilter::new(3);
        assert_eq!(f.calculate(10), 10);
        assert_eq!(f.calculate(-3), 3); // (-3 + 10) / 2, truncated
        assert_eq!(f.calculate(5), 5);
        assert_eq!(f.calculate(100), 5); // window {-3, 5, 100}
        assert_eq!(f.calculate(7), 7); // window {5, 100, 7}
        assert_eq!(f.calculate(7), 7); // window {100, 7, 7}
        assert_eq!(f.calculate(1), 7); // window {7, 7, 1}
    }

    fn clock(start: Instant, offset: u64) -> Clock {
        Arc::new(move || start.elapsed().as_nanos() as u64 + offset)
    }

    fn free_udp_port() -> u16 {
        UdpSocket::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
    }

    /// Our client against our server over loopback: the server's clock runs 5 s ahead, and the
    /// client's offset lands within the round trip of it.
    #[test]
    fn client_finds_the_servers_offset() {
        const AHEAD: u64 = 5_000_000_000;
        let port = free_udp_port();
        let start = Instant::now();
        let mut server = Server::new(port, clock(start, AHEAD));
        server.start();
        let mut client = Client::new("127.0.0.1", port, Duration::from_millis(10), clock(start, 0));
        client.start();
        // A busy machine delays some pings one way only, so it may take more of them.
        let within = |m: &Metadata| (m.offset - AHEAD as i64).abs() <= m.rtt2.max(200_000);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut m = client.metadata();
        while (m.pongs_received < 10 || !within(&m)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            m = client.metadata();
        }
        assert!(m.pongs_received >= 10 && m.pings_sent >= m.pongs_received, "{m:?}");
        assert!(within(&m), "offset {} vs {AHEAD}, {m:?}", m.offset);
        drop(client);
        drop(server);
    }

    /// The server ignores a wrong version or message id, and short datagrams; the client takes
    /// only a pong to its latest ping.
    #[test]
    fn server_answers_only_good_pings() {
        let port = free_udp_port();
        let mut server = Server::new(port, Arc::new(|| 42));
        server.start();
        let s = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        s.connect(("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 64];
        for bad in [Ping { version: 2, message_id: 1, client_time: 7 }, Ping { version: 1, message_id: 2, client_time: 7 }] {
            s.send(&pack_ping(bad)).unwrap();
            assert!(s.recv(&mut buf).is_err(), "answered {bad:?}");
        }
        s.send(&[1, 1, 0]).unwrap();
        assert!(s.recv(&mut buf).is_err());
        s.send(&pack_ping(Ping { version: 1, message_id: 1, client_time: 7 })).unwrap();
        let n = s.recv(&mut buf).unwrap();
        assert_eq!(unpack_pong(&buf[..n]), Some(Pong { ping: Ping { version: 1, message_id: 2, client_time: 7 }, server_time: 42 }));
    }
}
