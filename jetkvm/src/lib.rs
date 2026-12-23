//! A JetKVM client: the device's video (WebRTC, H.264, decoded here to
//! BGRA) and its USB keyboard and mouse (the `hidrpc` data channel).
//!
//! Protocol (JetKVM firmware 0.5.x, github.com/jetkvm/kvm):
//! - `GET /device/status` (public): `{isSetup, sku}`.
//! - `POST /auth/login-local {password}` → `authToken` cookie (skipped in
//!   no-password mode).
//! - WebSocket `/webrtc/signaling/client`: we send
//!   `{"type":"offer","data":{"sd": base64(JSON {type, sdp})}}`, it answers
//!   `{"type":"answer","data": base64(JSON {type, sdp})}` and trickles
//!   `{"type":"new-ice-candidate","data":{candidate,…}}`.
//! - Data channel `hidrpc`: binary, first byte is the message type.
//!
//! JetKVM allows one session: connecting takes over from whoever had it.
//!
//! One thread per connection owns the WebRTC state (str0m, sans-I/O) and
//! its UDP socket; a second reads the signaling socket.

use std::io::{ErrorKind, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use serde::Deserialize;
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::ChannelId;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

pub mod audio;
pub mod http_api;

pub use audio::{set_ssh_audio, ssh_audio, start_ssh_audio, AudioPcm};
pub use http_api::{set_token, token, HttpClient, UsbDevices, VideoState};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// hidrpc message types (internal/hidrpc/hidrpc.go).
mod hid {
    pub const HANDSHAKE: u8 = 0x01;
    pub const KEYBOARD_REPORT: u8 = 0x02;
    pub const POINTER_REPORT: u8 = 0x03;
    pub const WHEEL_REPORT: u8 = 0x04;
    pub const KEYPRESS_REPORT: u8 = 0x05;
    pub const KEYPRESS_KEEPALIVE: u8 = 0x09;
    pub const MOUSE_REPORT: u8 = 0x06;
    pub const VERSION: u8 = 0x01;
}

/// The absolute pointer's range on both axes (the gadget's logical max).
pub const POINTER_MAX: u32 = 32767;

/// `GET /device/status`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub is_setup: bool,
    #[serde(default)]
    pub sku: String,
}

fn http_base(host: &str) -> String {
    if host.starts_with("http://") || host.starts_with("https://") {
        host.trim_end_matches('/').to_string()
    } else {
        format!("http://{}", host.trim_end_matches('/'))
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// The key a JetKVM is known by: its address without scheme or slash.
pub fn address_key(address: &str) -> String {
    let a = address.trim();
    let a = a.strip_prefix("jetkvm://").or_else(|| a.strip_prefix("http://")).unwrap_or(a);
    a.trim_end_matches('/').to_ascii_lowercase()
}

fn passwords() -> &'static Mutex<HashMap<String, String>> {
    static P: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

/// The password for the JetKVM at `address` (empty: none, no-password
/// mode). The apps and the capture server set it from their settings
/// before opening the device; `JETKVM_PASSWORD` is the fallback.
pub fn set_password(address: &str, password: &str) {
    let mut p = passwords().lock().unwrap();
    if password.is_empty() {
        p.remove(&address_key(address));
    } else {
        p.insert(address_key(address), password.to_string());
    }
}

/// The password `set_password` gave for `address`, else `JETKVM_PASSWORD`.
pub fn password(address: &str) -> Option<String> {
    passwords()
        .lock()
        .unwrap()
        .get(&address_key(address))
        .cloned()
        .or_else(|| std::env::var("JETKVM_PASSWORD").ok().filter(|p| !p.is_empty()))
}

fn live() -> &'static Mutex<HashMap<String, Weak<Connection>>> {
    static L: OnceLock<Mutex<HashMap<String, Weak<Connection>>>> = OnceLock::new();
    L.get_or_init(Default::default)
}

/// Says another viewer has the JetKVM (`is_in_use`).
pub const IN_USE: &str = "the JetKVM is in use by another viewer (its web page or another app)";

/// Is `reason` (an error or a `State::Closed` reason) "in use by another
/// viewer"? Then don't reconnect until it's free, or until `take_back`.
pub fn is_in_use(reason: &str) -> bool {
    reason.contains(IN_USE)
}

fn take_backs() -> &'static Mutex<HashSet<String>> {
    static T: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// The next `shared` connection to `address` takes the JetKVM even if
/// another viewer has it (a "Take back" button; an app opening the host).
pub fn take_back(address: &str) {
    take_backs().lock().unwrap().insert(address_key(address));
}

/// Does another viewer have a session on the JetKVM right now? From its
/// `/webrtc/stats` (needs the login cookie when it has a password). False
/// when it can't tell: then this doesn't stand in the way.
fn session_busy(host: &str, cookie: Option<&str>) -> bool {
    let mut req = agent().get(format!("{}/webrtc/stats", http_base(host))).header("Origin", http_base(host));
    if let Some(c) = cookie {
        req = req.header("Cookie", format!("authToken={c}"));
    }
    let Ok(mut resp) = req.call() else { return false };
    if resp.status() != 200 {
        return false;
    }
    let Ok(stats) = resp.body_mut().read_json::<serde_json::Value>() else { return false };
    stats["sessionActive"].as_bool() == Some(true) && stats["peerState"].as_str() == Some("connected")
}

/// The open connection to the JetKVM at `address`, or a new one (with
/// `password(address)`). A JetKVM has one session, so its video (a capture
/// device) and its keyboard and mouse (a session) share it; it closes when
/// the last user drops it.
pub fn shared(address: &str) -> Result<Arc<Connection>, String> {
    let key = address_key(address);
    let mut l = live().lock().unwrap();
    if let Some(c) = l.get(&key).and_then(Weak::upgrade) {
        if !matches!(c.state(), State::Closed(_)) {
            return Ok(c);
        }
    }
    let take_over = take_backs().lock().unwrap().remove(&key);
    let c = Arc::new(Connection::connect_with(&key, password(&key).as_deref(), take_over)?);
    l.retain(|_, w| w.strong_count() > 0);
    l.insert(key, Arc::downgrade(&c));
    Ok(c)
}

/// Is there a JetKVM at `host`, and is it set up?
pub fn status(host: &str) -> Result<DeviceStatus, String> {
    let mut resp = agent()
        .get(format!("{}/device/status", http_base(host)))
        .call()
        .map_err(|e| format!("{host}: {e}"))?;
    if resp.status() != 200 {
        return Err(format!("{host}: /device/status returned {}", resp.status()));
    }
    resp.body_mut().read_json().map_err(|e| format!("{host}: not a JetKVM ({e})"))
}

/// MiSTer's custom `video_mode` for standard 1080p at 30 Hz (CEA-861 mode
/// 34: 2200x1125 total at 74.25 MHz), the only mode the JetKVM Mini takes.
pub const MISTER_1080P30: &str = "video_mode=1920,88,44,148,1080,4,5,36,74250,+hsync,+vsync";

/// Recommended `MiSTer.ini` mode for JetKVM v2 (1080p60 with standard CEA timing).
pub const MISTER_1080P60: &str = "video_mode=8";

/// Whether `sku` identifies a JetKVM v2 (capable of 1080p60 and HTTP API).
pub fn is_v2_sku(sku: &str) -> bool {
    let s = sku.to_ascii_lowercase();
    s.contains("v2") || (!s.is_empty() && !s.contains("mini"))
}

/// What to tell someone whose JetKVM connects but shows no picture: the
/// MiSTer side (MiSTer.ini) is the usual cause. `sku` from `status`.
pub fn no_picture_help(sku: &str) -> String {
    let common = "Also check the HDMI cable, and restart the MiSTer while the JetKVM is already on.";
    if sku.to_ascii_lowercase().contains("mini") {
        format!(
            "The JetKVM is connected but gets no picture from the MiSTer. The JetKVM Mini only accepts 1080p at 30 Hz, \
             and MiSTer sends 60 Hz by default. In MiSTer.ini on the SD card, set {MISTER_1080P30} and vsync_adjust=0 \
             under [MiSTer] and in every core section that sets its own video_mode, then restart the MiSTer. {common}"
        )
    } else if is_v2_sku(sku) {
        format!(
            "The JetKVM v2 is connected but gets no picture from the MiSTer. In MiSTer.ini on the SD card, set \
             {MISTER_1080P60} (1080p60), vsync_adjust=0, hdr=0, vrr_mode=0, dvi_mode=0, hdmi_audio_96k=0, and \
             hdmi_limited=0 under [MiSTer] and in any core section that sets its own video_mode, then restart the MiSTer. {common}"
        )
    } else {
        format!(
            "The JetKVM is connected but gets no picture from the MiSTer. MiSTer sends the video_mode from MiSTer.ini \
             whatever the JetKVM supports: try video_mode=8 (1080p60) or video_mode=0 (720p60) and vsync_adjust=0 \
             under [MiSTer] and in any core section that sets its own, then restart the MiSTer. {common}"
        )
    }
}

/// A JetKVM found by `scan`.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub address: std::net::Ipv4Addr,
    /// The model, e.g. "jetkvm-mini-ethernet".
    pub sku: String,
    pub is_setup: bool,
}

/// One address: a JetKVM answers `GET /device/status` (no login needed)
/// with JSON naming its model.
fn probe(ip: std::net::Ipv4Addr, timeout: Duration) -> Option<Found> {
    use std::io::Write;
    let mut tcp = TcpStream::connect_timeout(&SocketAddr::new(ip.into(), 80), timeout).ok()?;
    tcp.set_read_timeout(Some(timeout)).ok()?;
    tcp.set_write_timeout(Some(timeout)).ok()?;
    write!(tcp, "GET /device/status HTTP/1.0\r\nHost: {ip}\r\nConnection: close\r\n\r\n").ok()?;
    let mut reply = Vec::new();
    let _ = tcp.take(4096).read_to_end(&mut reply);
    let text = String::from_utf8_lossy(&reply);
    let body = text.split_once("\r\n\r\n")?.1;
    let status: DeviceStatus = serde_json::from_str(body.trim()).ok()?;
    status.sku.to_ascii_lowercase().contains("jetkvm").then(|| Found { address: ip, sku: status.sku, is_setup: status.is_setup })
}

/// JetKVMs among `addresses`, probed in parallel. JetKVMs announce no mDNS
/// service (only their hostname), so finding them means asking each address.
pub fn scan(addresses: Vec<std::net::Ipv4Addr>, timeout: Duration) -> Vec<Found> {
    const WORKERS: usize = 128;
    let queue = Arc::new(Mutex::new(addresses));
    let found = Arc::new(Mutex::new(Vec::new()));
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (queue, found) = (queue.clone(), found.clone());
            thread::spawn(move || loop {
                let Some(ip) = queue.lock().unwrap().pop() else { break };
                if let Some(f) = probe(ip, timeout) {
                    found.lock().unwrap().push(f);
                }
            })
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
    let mut found = std::mem::take(&mut *found.lock().unwrap());
    found.sort_by_key(|f| f.address);
    found
}

/// Log in (password mode); returns the `authToken` cookie value.
fn login(host: &str, password: &str) -> Result<String, String> {
    let resp = agent()
        .post(format!("{}/auth/login-local", http_base(host)))
        .header("Origin", http_base(host))
        .send_json(serde_json::json!({ "password": password }))
        .map_err(|e| format!("login: {e}"))?;
    if resp.status() != 200 {
        return Err(format!("login: wrong password ({})", resp.status()));
    }
    for v in resp.headers().get_all("set-cookie") {
        let v = v.to_str().unwrap_or_default();
        if let Some(rest) = v.strip_prefix("authToken=") {
            return Ok(rest.split(';').next().unwrap_or_default().to_string());
        }
    }
    Err("login: no authToken cookie".into())
}

/// A decoded picture.
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// BGRA, `width * 4` bytes per row.
    pub bgra: Vec<u8>,
    /// Counts up from 1 with each decoded picture.
    pub number: u64,
    pub received: Instant,
}

/// How far a connection has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Signaling,
    Connecting,
    /// ICE and DTLS done; `hid` once the hidrpc handshake came back.
    Connected { hid: bool },
    /// Gone, and why.
    Closed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mini_help_names_the_ini_line() {
        let h = no_picture_help("jetkvm-mini-ethernet");
        assert!(h.contains("MiSTer.ini") && h.contains(MISTER_1080P30) && h.contains("vsync_adjust=0"));
        assert!(!no_picture_help("jetkvm-v2").contains("30 Hz"));
    }

    #[test]
    fn mids_round_trip() {
        let sdp = "v=0\r\na=group:BUNDLE aB c9\r\nm=video 9\r\na=mid:aB\r\nm=application 9\r\na=mid:c9\r\n";
        let mids = sdp_mids(sdp);
        assert_eq!(mids, ["aB", "c9"]);
        let numbered = vec!["0".to_string(), "1".to_string()];
        let out = rename_mids(sdp, &mids, &numbered);
        assert!(out.contains("BUNDLE 0 1") && out.contains("a=mid:1"));
        assert_eq!(rename_mids(&out, &numbered, &mids), sdp);
    }

    /// The JetKVM drops a signaling socket that's silent for 90 s: the
    /// client must ping on its own clock, with nothing coming in (this is
    /// what failed on Windows). A fake JetKVM that never says anything.
    #[test]
    fn signaling_pings_while_nothing_comes_in() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            ws.get_ref().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut pings = 0;
            let until = Instant::now() + Duration::from_secs(3);
            while pings < 2 && Instant::now() < until {
                match ws.read() {
                    Ok(tungstenite::Message::Text(t)) if t.as_str() == "ping" => {
                        pings += 1;
                        ws.send(tungstenite::Message::text("pong")).unwrap();
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            pings
        });
        let tcp = TcpStream::connect(addr).unwrap();
        let (ws, _) = tungstenite::client(format!("ws://{addr}/webrtc/signaling/client"), tcp).unwrap();
        ws.get_ref().set_nonblocking(true).unwrap();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let client = thread::spawn(move || signal_loop(ws, tx, stop2, Duration::from_millis(300)));
        let pings = server.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        client.join().unwrap();
        assert_eq!(pings, 2, "the client didn't ping on its own");
        // A "pong" isn't news for the worker.
        assert!(rx.try_iter().all(|c| !matches!(c, Cmd::Signal(_))));
    }

    #[test]
    fn c_line_moves_up() {
        let sdp = "v=0\r\nm=video 9\r\na=mid:0\r\nc=IN IP4 0.0.0.0\r\na=ice-ufrag:x";
        assert_eq!(tidy_answer(sdp), "v=0\r\nm=video 9\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=ice-ufrag:x");
    }
}

#[derive(Default)]
struct Shared {
    frame: Option<Frame>,
    state: Option<State>,
    stats: Stats,
    video_state: Option<VideoState>,
}

/// Counters for diagnostics.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub video_packets: u64,
    pub decoded: u64,
    pub decode_errors: u64,
    pub hid_sent: u64,
    pub codec: String,
}

enum Cmd {
    Hid(Vec<u8>),
    Keyframe,
    Rpc(String),
    RpcCall {
        method: String,
        params: serde_json::Value,
        reply: Sender<Result<serde_json::Value, String>>,
    },
    Signal(Signal),
    SignalClosed(String),
}

enum Signal {
    Answer(String),
    Candidate(String),
}

/// An open JetKVM session. Dropping it closes the session.
pub struct Connection {
    host: String,
    sku: String,
    tx: Sender<Cmd>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Connection {
    /// Start connecting to the JetKVM at `host` (IP or name, optional
    /// `:port`). Returns once signaling has started; follow progress with
    /// `state` / `wait_frame`.
    pub fn connect(host: &str, password: Option<&str>) -> Result<Self, String> {
        Self::connect_with(host, password, true)
    }

    /// `connect`, but with `take_over` false it doesn't connect while
    /// another viewer has the JetKVM (its web page, an app): it returns an
    /// error `is_in_use` recognises instead of knocking them off.
    pub fn connect_with(host: &str, password: Option<&str>, take_over: bool) -> Result<Self, String> {
        let st = status(host)?;
        if !st.is_setup {
            return Err(format!("{host}: JetKVM isn't set up yet; finish its setup in a browser first"));
        }
        // A refused login may just be a JetKVM without a password (its
        // login is off in no-password mode): go on without, and say "wrong
        // password" only if signaling then asks for one.
        let password = password.filter(|p| !p.is_empty());
        let (cookie, login_error) = match password {
            Some(p) => match login(host, p) {
                Ok(c) => (Some(c), None),
                Err(e) => (None, Some(e)),
            },
            None => (None, None),
        };
        if !take_over && session_busy(host, cookie.as_deref()) {
            return Err(IN_USE.to_string());
        }

        let base = http_base(host);
        let authority = base.split("://").nth(1).unwrap_or(&base).to_string();
        let addr = if authority.contains(':') { authority.clone() } else { format!("{authority}:80") };
        let remote: SocketAddr = addr
            .to_socket_addrs()
            .map_err(|e| format!("resolve {addr}: {e}"))?
            .find(|a| a.is_ipv4())
            .ok_or_else(|| format!("no IPv4 address for {addr}"))?;

        // Signaling socket.
        let tcp = TcpStream::connect_timeout(&remote, Duration::from_secs(5)).map_err(|e| format!("connect {remote}: {e}"))?;
        let mut req = tungstenite::client::IntoClientRequest::into_client_request(format!("ws://{authority}/webrtc/signaling/client"))
            .map_err(|e| format!("signaling: {e}"))?;
        // Newer firmware (0.5.20) only accepts its own web page's origin.
        req.headers_mut().insert("Origin", base.parse().map_err(|_| "bad host")?);
        if let Some(c) = &cookie {
            req.headers_mut().insert("Cookie", format!("authToken={c}").parse().unwrap());
        }
        let (mut ws, _) = tungstenite::client(req, tcp).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) if r.status() == 401 => match &login_error {
                Some(_) => "wrong JetKVM password".to_string(),
                None => "JetKVM needs a password".to_string(),
            },
            e => format!("signaling handshake: {e}"),
        })?;

        // Media socket: connected, never bound. Connecting picks the local
        // address (on the interface that reaches the JetKVM) and port, and
        // the Mac App Store sandbox allows it with outgoing access only; it
        // refuses bind() without the network-server entitlement.
        let peer = SocketAddr::new(remote.ip(), 9);
        let socket = connected_udp(peer).map_err(|e| format!("udp: {e}"))?;
        let local = socket.local_addr().map_err(|e| e.to_string())?;

        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_h264(true)
            // str0m takes a stream without RTX for audio and reports on it
            // every 5 s; the Mini's video has no RTX. Report every second,
            // as browsers do, so its loss-based bitrate control has data.
            .set_rtcp_report_interval_audio(Duration::from_secs(1))
            .build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|e| e.to_string())?);
        let mut api = rtc.sdp_api();
        let video = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        // "rpc" first, then "hidrpc", in the web page's order. The Mini's
        // firmware waits for the rpc channel before it counts the session
        // as connected and starts the video.
        let rpc_channel = api.add_channel("rpc".into());
        let hid_channel = api.add_channel("hidrpc".into());
        let (offer, pending) = api.apply().ok_or("no offer")?;

        // The Mini's firmware (esp-webrtc) answers with mids "0", "1", ...
        // whatever the offer said, as browsers number them: offer it that way.
        let offer_sdp = offer.to_sdp_string();
        let mids = sdp_mids(&offer_sdp);
        let numbered: Vec<String> = (0..mids.len()).map(|i| i.to_string()).collect();
        let offer_sdp = rename_mids(&offer_sdp, &mids, &numbered);
        if std::env::var_os("JETKVM_DEBUG").is_some() {
            eprintln!("jetkvm offer:\n{offer_sdp}");
        }
        let offer_json = serde_json::json!({ "type": "offer", "sdp": offer_sdp });
        let msg = serde_json::json!({ "type": "offer", "data": { "sd": B64.encode(offer_json.to_string()) } });
        ws.send(tungstenite::Message::text(msg.to_string())).map_err(|e| format!("send offer: {e}"))?;

        let (tx, rx) = mpsc::channel();
        let shared = Arc::new((Mutex::new(Shared { state: Some(State::Signaling), ..Default::default() }), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));

        // Signaling reader: answer, trickled candidates, pings. Non-blocking,
        // so its ping goes out on a clock, whatever an OS does with read
        // timeouts (on Windows a timeout set on a cloned socket didn't hold:
        // the reader blocked for good, never pinged, and the JetKVM ended
        // the session every 90 s).
        ws.get_ref().set_nonblocking(true).map_err(|e| format!("signaling: {e}"))?;
        let sig_tx = tx.clone();
        let sig_stop = stop.clone();
        thread::Builder::new()
            .name("jetkvm-signal".into())
            .spawn(move || signal_loop(ws, sig_tx, sig_stop, SIGNAL_PING_EVERY))
            .map_err(|e| e.to_string())?;

        let decoder = Decoder::new().map_err(|e| format!("h264 decoder: {e}"))?;
        let (video_tx, video_rx) = mpsc::channel::<Vec<u8>>();
        let decode_shared = shared.clone();
        let decode_cmd = tx.clone();
        thread::Builder::new()
            .name("jetkvm-decode".into())
            .spawn(move || decode_loop(decoder, video_rx, decode_shared, decode_cmd))
            .map_err(|e| e.to_string())?;

        let worker = Worker {
            rtc,
            socket,
            peer,
            local,
            rx,
            shared: shared.clone(),
            stop: stop.clone(),
            pending: Some(pending),
            mids,
            video,
            hid_channel,
            rpc_channel,
            rpc_id: 0,
            rpc_open: false,
            rpc_pending: HashMap::new(),
            video_state_rpc_id: None,
            hid_open: false,
            video_tx,
            asked_keyframe: None,
            held: HashSet::new(),
            keepalive_at: Instant::now(),
        };
        let thread = thread::Builder::new()
            .name("jetkvm-rtc".into())
            .spawn(move || worker.run())
            .map_err(|e| e.to_string())?;

        Ok(Self { host: address_key(host), sku: st.sku, tx, shared, stop, thread: Some(thread) })
    }

    pub fn state(&self) -> State {
        self.shared.0.lock().unwrap().state.clone().unwrap_or(State::Signaling)
    }

    pub fn stats(&self) -> Stats {
        self.shared.0.lock().unwrap().stats.clone()
    }

    /// The latest picture, if any.
    pub fn frame(&self) -> Option<Frame> {
        self.shared.0.lock().unwrap().frame.clone()
    }

    /// Wait for a picture newer than `after` (its `number`), up to `timeout`.
    pub fn wait_frame(&self, after: u64, timeout: Duration) -> Result<Frame, String> {
        let until = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        loop {
            if let Some(f) = g.frame.as_ref().filter(|f| f.number > after) {
                return Ok(f.clone());
            }
            if let Some(State::Closed(why)) = &g.state {
                return Err(why.clone());
            }
            let now = Instant::now();
            if now >= until {
                // Connected, yet not one video packet: the JetKVM has no HDMI signal.
                if matches!(g.state, Some(State::Connected { .. })) && g.stats.video_packets == 0 {
                    return Err(no_picture_help(&self.sku));
                }
                return Err(format!("no picture after {:.1}s ({:?})", timeout.as_secs_f64(), g.state.clone().unwrap()));
            }
            g = cv.wait_timeout(g, until - now).unwrap().0;
        }
    }

    /// The normalized JetKVM host address.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The model, from `/device/status` (e.g. "jetkvm-mini-ethernet" or "jetkvm-v2").
    pub fn sku(&self) -> &str {
        &self.sku
    }

    /// Last `getVideoState` reported by the device (queried automatically once the
    /// `rpc` DataChannel opens).
    pub fn video_state(&self) -> Option<VideoState> {
        self.shared.0.lock().unwrap().video_state.clone()
    }

    /// Best known capture frame rate (`getVideoState.fps`, else 60 fps on JetKVM v2,
    /// 30 fps on JetKVM Mini).
    pub fn video_fps(&self) -> f32 {
        if let Some(vs) = &self.shared.0.lock().unwrap().video_state {
            if vs.fps > 1.0 {
                return vs.fps;
            }
        }
        if is_v2_sku(&self.sku) { 60.0 } else { 30.0 }
    }

    /// Like `wait_frame`, but takes the picture out instead of copying it
    /// (for a capture loop that consumes every frame). `Ok(None)` after
    /// `timeout` without a new one; `Err` once the connection is gone.
    pub fn take_frame(&self, after: u64, timeout: Duration) -> Result<Option<Frame>, String> {
        let until = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        loop {
            if g.frame.as_ref().is_some_and(|f| f.number > after) {
                return Ok(g.frame.take());
            }
            if let Some(State::Closed(why)) = &g.state {
                return Err(why.clone());
            }
            let now = Instant::now();
            if now >= until {
                return Ok(None);
            }
            g = cv.wait_timeout(g, until - now).unwrap().0;
        }
    }

    /// Wait until the hidrpc channel is ready.
    pub fn wait_hid(&self, timeout: Duration) -> Result<(), String> {
        let until = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        loop {
            match &g.state {
                Some(State::Connected { hid: true }) => return Ok(()),
                Some(State::Closed(why)) => return Err(why.clone()),
                _ => {}
            }
            let now = Instant::now();
            if now >= until {
                return Err(format!("keyboard channel not ready ({:?})", g.state.clone().unwrap()));
            }
            g = cv.wait_timeout(g, until - now).unwrap().0;
        }
    }

    /// Caution: on the Mini (firmware 0.5.20) an all-zero report did not
    /// release the keys; use `key` for taps.
    ///
    /// The whole keyboard state: modifier bits (USB HID: bit 0 left ctrl …
    /// bit 7 right GUI) and up to six pressed keys (HID usages).
    pub fn keyboard(&self, modifiers: u8, keys: &[u8]) {
        let mut m = vec![hid::KEYBOARD_REPORT, modifiers];
        let mut k = [0u8; 6];
        for (slot, key) in k.iter_mut().zip(keys) {
            *slot = *key;
        }
        m.extend_from_slice(&k);
        let _ = self.tx.send(Cmd::Hid(m));
    }

    /// One key (HID usage, modifiers included) down or up. The firmware
    /// tracks what's held; on the Mini this is the message that releases
    /// reliably (an all-zero `keyboard` report didn't).
    pub fn key(&self, usage: u8, down: bool) {
        let _ = self.tx.send(Cmd::Hid(vec![hid::KEYPRESS_REPORT, usage, down as u8]));
    }

    /// Send a JSON-RPC call with no parameters; the answer is logged with
    /// JETKVM_DEBUG (for diagnostics such as getVideoLogStatus).
    pub fn rpc(&self, method: &str) {
        let _ = self.tx.send(Cmd::Rpc(method.to_string()));
    }

    /// Call a JSON-RPC method over the WebRTC `rpc` DataChannel and wait for its result.
    pub fn rpc_call(&self, method: &str, params: serde_json::Value, timeout: Duration) -> Result<serde_json::Value, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Cmd::RpcCall { method: method.to_string(), params, reply: reply_tx })
            .map_err(|_| "JetKVM connection closed".to_string())?;
        reply_rx
            .recv_timeout(timeout)
            .map_err(|_| format!("JetKVM RPC {method} timed out"))?
    }

    /// Ask the JetKVM for a full picture (a keyframe).
    pub fn request_keyframe(&self) {
        let _ = self.tx.send(Cmd::Keyframe);
    }

    /// Relative mouse movement and buttons (bit 0 left, 1 right, 2 middle).
    pub fn mouse_relative(&self, dx: i8, dy: i8, buttons: u8) {
        let _ = self.tx.send(Cmd::Hid(vec![hid::MOUSE_REPORT, dx as u8, dy as u8, buttons]));
    }

    /// Absolute pointer: 0..=POINTER_MAX on each axis, and buttons.
    pub fn pointer(&self, x: u32, y: u32, buttons: u8) {
        let mut m = vec![hid::POINTER_REPORT];
        m.extend_from_slice(&(x.min(POINTER_MAX) as i32).to_be_bytes());
        m.extend_from_slice(&(y.min(POINTER_MAX) as i32).to_be_bytes());
        m.push(buttons);
        let _ = self.tx.send(Cmd::Hid(m));
    }

    /// Scroll wheel: positive is up.
    pub fn wheel(&self, delta: i8) {
        let _ = self.tx.send(Cmd::Hid(vec![hid::WHEEL_REPORT, delta as u8]));
    }

    pub fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A UDP socket connected to `to` without an explicit bind (see
/// `Connection::connect`). A connected socket only takes datagrams from its
/// peer, which is all WebRTC with one JetKVM needs.
fn connected_udp(to: SocketAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol as SockProtocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(to), Type::DGRAM, Some(SockProtocol::UDP))?;
    socket.connect(&to.into())?;
    Ok(socket.into())
}

/// The mids of an SDP's media sections, in order.
fn sdp_mids(sdp: &str) -> Vec<String> {
    sdp.lines().filter_map(|l| l.trim_end().strip_prefix("a=mid:")).map(str::to_string).collect()
}

/// Rename mids (`a=mid:` lines and the BUNDLE group), `from[i]` to `to[i]`.
fn rename_mids(sdp: &str, from: &[String], to: &[String]) -> String {
    let map = |m: &str| from.iter().position(|f| f == m).map_or(m.to_string(), |i| to[i].clone());
    sdp.split("\r\n")
        .map(|l| {
            if let Some(m) = l.strip_prefix("a=mid:") {
                format!("a=mid:{}", map(m))
            } else if let Some(g) = l.strip_prefix("a=group:BUNDLE ") {
                format!("a=group:BUNDLE {}", g.split(' ').map(map).collect::<Vec<_>>().join(" "))
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// esp-webrtc puts each section's `c=` line after its `a=` lines; SDP
/// wants it right after `m=`, and str0m stops reading at it otherwise.
fn tidy_answer(sdp: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut section_start = None;
    for line in sdp.split("\r\n") {
        if line.starts_with("m=") {
            out.push(line);
            section_start = Some(out.len());
        } else if line.starts_with("c=") {
            match section_start {
                Some(i) => out.insert(i, line),
                None => out.push(line),
            }
        } else {
            out.push(line);
        }
    }
    out.join("\r\n")
}

/// How often the signaling socket says it's alive (the JetKVM drops it
/// after 90 s of silence).
const SIGNAL_PING_EVERY: Duration = Duration::from_secs(20);

fn signal_loop(mut ws: tungstenite::WebSocket<TcpStream>, tx: Sender<Cmd>, stop: Arc<AtomicBool>, ping_every: Duration) {
    #[derive(Deserialize)]
    struct Msg {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        data: serde_json::Value,
        #[serde(default)]
        error: Option<serde_json::Value>,
    }
    // The JetKVM never pings: it closes a signaling socket that sends it
    // nothing for 90 s, and the session goes with it (the Mini's firmware,
    // webrtc_websocket.c). Its web page sends "ping" (it answers "pong"):
    // do the same, well inside that.
    let mut pinged = Instant::now();
    let would_block = |e: &tungstenite::Error| matches!(e, tungstenite::Error::Io(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut));
    while !stop.load(Ordering::Relaxed) {
        if pinged.elapsed() >= ping_every {
            pinged = Instant::now();
            // Non-blocking: WouldBlock means it's queued; the flush below sends it.
            match ws.send(tungstenite::Message::text("ping")) {
                Ok(()) => {}
                Err(e) if would_block(&e) => {}
                Err(e) => {
                    let _ = tx.send(Cmd::SignalClosed(format!("signaling: {e}")));
                    return;
                }
            }
        }
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                if t.as_str() == "pong" {
                    continue;
                }
                let Ok(m) = serde_json::from_str::<Msg>(&t) else { continue };
                if let Some(e) = m.error {
                    let _ = tx.send(Cmd::SignalClosed(format!("JetKVM refused the session: {e}")));
                    return;
                }
                let sig = match m.kind.as_str() {
                    // Another viewer took the JetKVM (then it closes with 4001).
                    "other-session-connected" => {
                        let _ = tx.send(Cmd::SignalClosed(IN_USE.to_string()));
                        return;
                    }
                    "answer" => m.data.as_str().map(|s| Signal::Answer(s.to_string())),
                    "new-ice-candidate" => {
                        m.data.get("candidate").and_then(|c| c.as_str()).map(|c| Signal::Candidate(c.to_string()))
                    }
                    _ => None,
                };
                if let Some(s) = sig {
                    if tx.send(Cmd::Signal(s)).is_err() {
                        return;
                    }
                }
            }
            Ok(tungstenite::Message::Close(frame)) => {
                // 4001: another viewer took over (if its notice got lost).
                let taken = frame.is_some_and(|f| u16::from(f.code) == 4001);
                let _ = tx.send(Cmd::SignalClosed(if taken { IN_USE.to_string() } else { "signaling closed".into() }));
                return;
            }
            Ok(_) => {}
            Err(e) if would_block(&e) => {
                // Nothing to read: send anything queued (a ping, a pong to a
                // WebSocket ping), then look again shortly.
                match ws.flush() {
                    Ok(()) => {}
                    Err(e) if would_block(&e) => {}
                    Err(e) => {
                        let _ = tx.send(Cmd::SignalClosed(format!("signaling: {e}")));
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                let _ = tx.send(Cmd::SignalClosed(format!("signaling: {e}")));
                return;
            }
        }
    }
    let _ = ws.get_ref().set_nonblocking(false);
    let _ = ws.get_ref().set_read_timeout(Some(Duration::from_millis(300)));
    let _ = ws.close(None);
    let _ = ws.flush();
    // Let the close frame go out before the socket drops.
    let mut sink = [0u8; 64];
    let _ = ws.get_mut().read(&mut sink);
}

struct Worker {
    rtc: Rtc,
    socket: UdpSocket,
    /// Where the socket is connected: the JetKVM's media address once
    /// WebRTC sends there (re-connected when that changes).
    peer: SocketAddr,
    local: SocketAddr,
    rx: Receiver<Cmd>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    stop: Arc<AtomicBool>,
    pending: Option<SdpPendingOffer>,
    /// Our offer's mids, in order (the device sees them as "0", "1", ...).
    mids: Vec<String>,
    video: Mid,
    hid_channel: ChannelId,
    /// JSON-RPC to the device (the web page's "rpc" channel).
    rpc_channel: ChannelId,
    rpc_id: u64,
    rpc_open: bool,
    rpc_pending: HashMap<u64, Sender<Result<serde_json::Value, String>>>,
    video_state_rpc_id: Option<u64>,
    hid_open: bool,
    /// Encoded frames to the decoder thread, which keeps this one free for
    /// the network (decoding 1080p inline let the socket back up).
    video_tx: Sender<Vec<u8>>,
    asked_keyframe: Option<Instant>,
    /// Keys held down (HID usages): kept down with a keepalive every
    /// 50 ms, or the JetKVM lets them go after 100 ms.
    held: HashSet<u8>,
    keepalive_at: Instant,
}

impl Worker {
    fn set_state(&self, state: State) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        if matches!(g.state, Some(State::Closed(_))) {
            return;
        }
        g.state = Some(state);
        cv.notify_all();
    }

    fn run(mut self) {
        let why = match self.run_inner() {
            Ok(()) => "closed".to_string(),
            Err(e) => e,
        };
        self.rtc.disconnect();
        self.set_state(State::Closed(why));
    }

    fn run_inner(&mut self) -> Result<(), String> {
        let mut buf = vec![0u8; 2000];
        loop {
            let timeout = self.drain()?;
            if self.stop.load(Ordering::Relaxed) {
                return Ok(());
            }

            if self.hid_open && !self.held.is_empty() && self.keepalive_at.elapsed() >= Duration::from_millis(50) {
                self.keepalive_at = Instant::now();
                if let Some(mut ch) = self.rtc.channel(self.hid_channel) {
                    ch.write(true, &[hid::KEYPRESS_KEEPALIVE]).map_err(|e| format!("hidrpc: {e}"))?;
                }
                continue;
            }

            // One mutation per drain: a command, else a packet, else the timeout.
            match self.rx.try_recv() {
                Ok(cmd) => {
                    self.command(cmd)?;
                    continue;
                }
                Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {}
            }

            // Short waits so commands (input) don't sit behind a long timeout.
            let wait = timeout.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(1), Duration::from_millis(4));
            self.socket.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
            buf.resize(2000, 0);
            let input = match self.socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    buf.truncate(n);
                    match buf.as_slice().try_into() {
                        Ok(contents) => Input::Receive(
                            Instant::now(),
                            Receive { proto: Protocol::Udp, source, destination: self.local, contents },
                        ),
                        Err(_) => continue,
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Input::Timeout(Instant::now()),
                // An ICMP "port unreachable" for something we sent shows up
                // on the next receive: ConnectionRefused on macOS and Linux,
                // ConnectionReset (WSAECONNRESET) on Windows, even on a
                // socket that's fine. Harmless: ICE retries. (Ending the
                // session on it made the Windows capture server drop the
                // JetKVM for a few seconds every few minutes.)
                Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset) => {
                    if std::env::var_os("JETKVM_DEBUG").is_some() {
                        eprintln!("udp: {e} (ignored)");
                    }
                    Input::Timeout(Instant::now())
                }
                Err(e) => return Err(format!("udp: {e}")),
            };
            self.rtc.handle_input(input).map_err(|e| format!("webrtc: {e}"))?;
        }
    }

    fn command(&mut self, cmd: Cmd) -> Result<(), String> {
        match cmd {
            Cmd::Rpc(m) => self.rpc(&m),
            Cmd::RpcCall { method, params, reply } => {
                if !self.rpc_open {
                    let _ = reply.send(Err("JetKVM rpc channel not open yet".into()));
                } else {
                    self.rpc_id += 1;
                    let id = self.rpc_id;
                    let msg = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
                    if let Some(mut ch) = self.rtc.channel(self.rpc_channel) {
                        if let Err(e) = ch.write(false, msg.as_bytes()) {
                            let _ = reply.send(Err(format!("rpc write: {e}")));
                        } else {
                            self.rpc_pending.insert(id, reply);
                        }
                    } else {
                        let _ = reply.send(Err("JetKVM rpc channel unavailable".into()));
                    }
                }
            }
            Cmd::Keyframe => {
                self.asked_keyframe = None;
                self.request_keyframe();
            }
            Cmd::Hid(m) => {
                if !self.hid_open {
                    return Ok(());
                }
                if m.len() == 3 && m[0] == hid::KEYPRESS_REPORT {
                    if m[2] != 0 {
                        if self.held.insert(m[1]) {
                            self.keepalive_at = Instant::now();
                        }
                    } else {
                        self.held.remove(&m[1]);
                    }
                }
                if let Some(mut ch) = self.rtc.channel(self.hid_channel) {
                    ch.write(true, &m).map_err(|e| format!("hidrpc: {e}"))?;
                    self.shared.0.lock().unwrap().stats.hid_sent += 1;
                }
            }
            Cmd::Signal(Signal::Answer(b64)) => {
                let json = B64.decode(b64.trim()).map_err(|e| format!("answer: {e}"))?;
                let v: serde_json::Value = serde_json::from_slice(&json).map_err(|e| format!("answer: {e}"))?;
                let sdp = v.get("sdp").and_then(|s| s.as_str()).ok_or("answer without sdp")?;
                if std::env::var_os("JETKVM_DEBUG").is_some() {
                    eprintln!("jetkvm answer:\n{sdp}");
                }
                let numbered: Vec<String> = (0..self.mids.len()).map(|i| i.to_string()).collect();
                let sdp = tidy_answer(&rename_mids(sdp, &numbered, &self.mids));
                let answer = SdpAnswer::from_sdp_string(&sdp).map_err(|e| format!("answer: {e}"))?;
                let pending = self.pending.take().ok_or("second answer")?;
                self.rtc.sdp_api().accept_answer(pending, answer).map_err(|e| format!("answer: {e}"))?;
                self.set_state(State::Connecting);
            }
            Cmd::Signal(Signal::Candidate(c)) => {
                let c = c.strip_prefix("a=").unwrap_or(&c);
                // Only IPv4 UDP host/srflx: that's what our socket can reach.
                if let Ok(cand) = Candidate::from_sdp_string(c) {
                    if cand.addr().is_ipv4() && cand.proto() == Protocol::Udp {
                        self.rtc.add_remote_candidate(cand);
                    }
                }
            }
            // The JetKVM ends the session with its signaling socket (idle,
            // HDMI mode change, another viewer): end here too, at once, so
            // whoever opened it reconnects instead of waiting for ICE to
            // notice the media stopped (some 20 s).
            Cmd::SignalClosed(why) => return Err(why),
        }
        Ok(())
    }

    /// Poll until the engine wants to wait; returns when to wake up.
    fn drain(&mut self) -> Result<Instant, String> {
        loop {
            match self.rtc.poll_output().map_err(|e| format!("webrtc: {e}"))? {
                Output::Timeout(t) => return Ok(t),
                Output::Transmit(t) => {
                    if t.destination != self.peer && self.socket.connect(t.destination).is_ok() {
                        if std::env::var_os("JETKVM_DEBUG").is_some() {
                            eprintln!("udp: now connected to {} (was {})", t.destination, self.peer);
                        }
                        self.peer = t.destination;
                    }
                    let _ = self.socket.send(&t.contents);
                }
                Output::Event(e) => self.event(e)?,
            }
        }
    }

    fn event(&mut self, e: Event) -> Result<(), String> {
        match e {
            Event::Connected => {
                self.set_state(State::Connected { hid: false });
                self.request_keyframe();
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                return Err("connection to the JetKVM lost".into());
            }
            Event::ChannelOpen(id, _) if id == self.rpc_channel => {
                self.rpc_open = true;
                // Query real video resolution & FPS (60 fps on JetKVM v2, 30 fps on Mini)
                // and trigger an immediate PLI keyframe so first-frame latency stays < 1s.
                self.rpc_id += 1;
                let req_id = self.rpc_id;
                self.video_state_rpc_id = Some(req_id);
                let msg = serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "method": "getVideoState", "params": {} }).to_string();
                if let Some(mut ch) = self.rtc.channel(id) {
                    let _ = ch.write(false, msg.as_bytes());
                }
                self.asked_keyframe = None;
                self.request_keyframe();
            }
            Event::ChannelClose(id) if id == self.rpc_channel => {
                self.rpc_open = false;
                for (_, reply) in self.rpc_pending.drain() {
                    let _ = reply.send(Err("JetKVM rpc channel closed".into()));
                }
            }
            Event::ChannelData(d) if d.id == self.rpc_channel => {
                if std::env::var_os("JETKVM_DEBUG").is_some() {
                    eprintln!("rpc: {}", String::from_utf8_lossy(&d.data));
                }
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&d.data) {
                    if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
                        let res = if let Some(err) = v.get("error").filter(|x| !x.is_null()) {
                            Err(err.to_string())
                        } else {
                            Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null))
                        };
                        if self.video_state_rpc_id == Some(id) {
                            self.video_state_rpc_id = None;
                            if let Ok(ref val) = res {
                                if let Ok(vs) = serde_json::from_value::<VideoState>(val.clone()) {
                                    self.shared.0.lock().unwrap().video_state = Some(vs);
                                }
                            }
                        }
                        if let Some(reply) = self.rpc_pending.remove(&id) {
                            let _ = reply.send(res);
                        }
                    } else if v.get("method").and_then(|x| x.as_str()) == Some("videoInputState") {
                        if let Some(params) = v.get("params") {
                            if let Ok(vs) = serde_json::from_value::<VideoState>(params.clone()) {
                                self.shared.0.lock().unwrap().video_state = Some(vs);
                            }
                        }
                    }
                }
            }
            Event::ChannelOpen(id, _) if id == self.hid_channel => {
                self.hid_open = true;
                if let Some(mut ch) = self.rtc.channel(id) {
                    ch.write(true, &[hid::HANDSHAKE, hid::VERSION]).map_err(|e| format!("hidrpc: {e}"))?;
                }
            }
            Event::ChannelData(d) if d.id == self.hid_channel => {
                if d.data.first() == Some(&hid::HANDSHAKE) {
                    self.set_state(State::Connected { hid: true });
                }
            }
            Event::ChannelClose(id) if id == self.hid_channel => {
                self.hid_open = false;
            }
            Event::MediaData(m) if m.mid == self.video => {
                {
                    let mut g = self.shared.0.lock().unwrap();
                    g.stats.video_packets += 1;
                    if g.stats.codec.is_empty() {
                        g.stats.codec = format!("{:?}", m.params.spec().codec);
                    }
                }
                self.decode(&m.data, m.contiguous);
            }
            _ => {}
        }
        Ok(())
    }

    /// Send a JSON-RPC call (no params) on the rpc channel.
    fn rpc(&mut self, method: &str) {
        self.rpc_id += 1;
        let msg = serde_json::json!({ "jsonrpc": "2.0", "id": self.rpc_id, "method": method, "params": {} }).to_string();
        if let Some(mut ch) = self.rtc.channel(self.rpc_channel) {
            let _ = ch.write(false, msg.as_bytes());
        }
    }

    fn request_keyframe(&mut self) {
        let min_gap = if self.shared.0.lock().unwrap().stats.decoded == 0 {
            Duration::from_millis(150)
        } else {
            Duration::from_millis(500)
        };
        if self.asked_keyframe.is_some_and(|t| t.elapsed() < min_gap) {
            return;
        }
        self.asked_keyframe = Some(Instant::now());
        if let Some(mut w) = self.rtc.writer(self.video) {
            let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
        }
    }

    fn decode(&mut self, data: &[u8], contiguous: bool) {
        if !contiguous {
            self.request_keyframe();
        }
        let _ = self.video_tx.send(data.to_vec());
    }
}

/// The decoder thread: H.264 in, the latest BGRA picture out (`Shared`).
/// Ends when the connection's worker drops its sender.
fn decode_loop(mut decoder: Decoder, rx: Receiver<Vec<u8>>, shared: Arc<(Mutex<Shared>, Condvar)>, cmd: Sender<Cmd>) {
    let mut frames = 0u64;
    while let Ok(data) = rx.recv() {
        let picture = match decoder.decode(&data) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimensions();
                let mut bgra = vec![0u8; w * h * 4];
                yuv.write_rgba8(&mut bgra);
                for px in bgra.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                Some((w as u32, h as u32, bgra))
            }
            Ok(None) => None,
            Err(_) => {
                shared.0.lock().unwrap().stats.decode_errors += 1;
                let _ = cmd.send(Cmd::Keyframe);
                None
            }
        };
        if let Some((width, height, bgra)) = picture {
            frames += 1;
            let (lock, cv) = &*shared;
            let mut g = lock.lock().unwrap();
            g.stats.decoded += 1;
            g.frame = Some(Frame { width, height, bgra, number: frames, received: Instant::now() });
            cv.notify_all();
        }
    }
}
