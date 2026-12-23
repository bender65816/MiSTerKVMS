//! A PiKVM client: HTTPS/WSS H.264 video (decoded here to BGRA), USB HID
//! keyboard and mouse over `/api/ws`, passive JPEG snapshots, LAN discovery,
//! and HDMI audio (Janus WebRTC Opus by default, or optional SSH ALSA LPCM).
//!
//! Protocol (PiKVM / KVMD v3 / v4):
//! - `GET https://<host>/api/info` (returns 200 or 401 JSON when auth is enabled).
//! - `GET https://<host>/api/streamer` and `GET https://<host>/api/hid`.
//! - `GET https://<host>/api/streamer/snapshot` (passive JPEG snapshot).
//! - `POST https://<host>/api/hid/print?limit=0&keymap=en-us` (text typing).
//! - `WSS https://<host>/api/ws` (control channel + low-latency HID JSON events;
//!   keeping it open also keeps `ustreamer` awake/online).
//! - `WSS https://<host>/api/media/ws`: send
//!   `{"event_type":"start","event":{"type":"video","format":"h264"}}`, receive
//!   binary packets `[1, is_keyframe, <Annex-B H.264 NAL units...>]`.
//! - `WSS https://<host>/janus/ws` (`janus-protocol`): WebRTC Opus HDMI audio.

pub mod audio;
pub mod hid;
mod tls;

use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use serde::Serialize;
use serde_json::{json, Value};

pub use audio::{start_audio, AudioMode, AudioPcm};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// The absolute pointer's logical range (`0..=32767`), matching `kvms-jetkvm`.
pub const POINTER_MAX: u32 = 32767;

/// HTTP Basic credentials for PiKVM (`admin` / password by default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub user: String,
    pub password: String,
}

impl Credentials {
    pub fn new(user: impl Into<String>, password: impl Into<String>) -> Self {
        let user = user.into();
        Self {
            user: if user.trim().is_empty() { "admin".into() } else { user },
            password: password.into(),
        }
    }

    pub fn auth_header(&self) -> String {
        format!("Basic {}", B64.encode(format!("{}:{}", self.user, self.password)))
    }
}

/// Normalize a PiKVM address into its pool/settings key (without scheme or slash).
pub fn address_key(address: &str) -> String {
    let a = address.trim();
    let a = a
        .strip_prefix("pikvm-ssh://")
        .or_else(|| a.strip_prefix("pikvm://"))
        .or_else(|| a.strip_prefix("https://"))
        .or_else(|| a.strip_prefix("http://"))
        .unwrap_or(a);
    a.trim_end_matches('/').to_ascii_lowercase()
}

fn https_base(host: &str) -> String {
    let (name, port) = tls::host_port(host);
    if port == 443 {
        format!("https://{name}")
    } else {
        format!("https://{name}:{port}")
    }
}

fn cred_map() -> &'static Mutex<HashMap<String, Credentials>> {
    static C: OnceLock<Mutex<HashMap<String, Credentials>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

fn audio_mode_map() -> &'static Mutex<HashMap<String, AudioMode>> {
    static M: OnceLock<Mutex<HashMap<String, AudioMode>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn live() -> &'static Mutex<HashMap<String, Weak<Connection>>> {
    static L: OnceLock<Mutex<HashMap<String, Weak<Connection>>>> = OnceLock::new();
    L.get_or_init(Default::default)
}

/// Store in-memory credentials for the PiKVM at `address`.
/// An empty password clears the stored entry (falling back to `PIKVM_PASSWORD`).
pub fn set_credentials(address: &str, user: &str, password: &str) {
    let mut map = cred_map().lock().unwrap();
    let key = address_key(address);
    if password.is_empty() {
        map.remove(&key);
    } else {
        map.insert(key, Credentials::new(user, password));
    }
}

/// Look up credentials stored via `set_credentials`, else `PIKVM_USER`/`PIKVM_PASSWORD`.
pub fn credentials(address: &str) -> Option<Credentials> {
    if let Some(c) = cred_map().lock().unwrap().get(&address_key(address)).cloned() {
        return Some(c);
    }
    let password = std::env::var("PIKVM_PASSWORD").ok().filter(|p| !p.is_empty())?;
    let user = std::env::var("PIKVM_USER").ok().filter(|u| !u.is_empty()).unwrap_or_else(|| "admin".into());
    Some(Credentials::new(user, password))
}

/// Configure the HDMI audio transport for `address` (`Janus` or `Ssh`).
pub fn set_audio_mode(address: &str, mode: AudioMode) {
    audio_mode_map().lock().unwrap().insert(address_key(address), mode);
}

/// Look up configured HDMI audio transport for `address` (`pikvm-ssh://` forces `Ssh`).
pub fn audio_mode(address: &str) -> AudioMode {
    if address.trim().starts_with("pikvm-ssh://") {
        return AudioMode::Ssh;
    }
    if let Some(m) = audio_mode_map().lock().unwrap().get(&address_key(address)).copied() {
        return m;
    }
    if let Ok(v) = std::env::var("PIKVM_AUDIO") {
        return AudioMode::parse(&v);
    }
    AudioMode::Janus
}

/// Shared connection to the PiKVM at `address`. Video capture and USB HID
/// share one connection; it closes when the last holder drops it.
pub fn shared(address: &str) -> Result<Arc<Connection>, String> {
    let key = address_key(address);
    let mut l = live().lock().unwrap();
    if let Some(c) = l.get(&key).and_then(Weak::upgrade) {
        if !matches!(c.state(), State::Closed(_)) {
            return Ok(c);
        }
    }
    let creds = credentials(&key);
    let c = Arc::new(Connection::connect(&key, creds.as_ref())?);
    l.retain(|_, w| w.strong_count() > 0);
    l.insert(key, Arc::downgrade(&c));
    Ok(c)
}

/// PiKVM streamer summary from `GET /api/streamer`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct StreamerStatus {
    pub online: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub desired_fps: u32,
    pub h264_bitrate: u32,
    pub audio_present: bool,
    pub audio_rate: u32,
}

/// PiKVM USB HID summary from `GET /api/hid`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HidStatus {
    pub online: bool,
    pub keyboard_online: bool,
    pub mouse_online: bool,
    pub mouse_absolute: bool,
    pub jiggler_enabled: bool,
}

/// PiKVM device summary from `GET /api/info`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct InfoSummary {
    pub model: String,
    pub platform: String,
    pub kvmd_version: String,
}

/// A PiKVM discovered on the LAN by `scan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub address: Ipv4Addr,
    pub auth_required: bool,
    pub model: String,
}

fn api_get_json(host: &str, path: &str, creds: Option<&Credentials>) -> Result<Value, String> {
    let url = format!("{}{}", https_base(host), path);
    let mut req = tls::http_agent(Duration::from_secs(6)).get(&url);
    if let Some(c) = creds {
        req = req.header("Authorization", &c.auth_header());
    }
    let mut resp = req.call().map_err(|e| format!("{host} {path}: {e}"))?;
    let status = resp.status();
    if status == 401 || status == 403 {
        return Err(format!("{host}: authentication failed (check PiKVM user/password)"));
    }
    if status != 200 {
        return Err(format!("{host} {path}: HTTP {status}"));
    }
    resp.body_mut().read_json().map_err(|e| format!("{host} {path}: invalid JSON ({e})"))
}

pub fn info(host: &str, creds: Option<&Credentials>) -> Result<InfoSummary, String> {
    let v = api_get_json(host, "/api/info", creds)?;
    let r = v.get("result").unwrap_or(&v);
    let model = r
        .pointer("/hw/platform/type")
        .or_else(|| r.pointer("/meta/server/host"))
        .and_then(Value::as_str)
        .unwrap_or("pikvm")
        .to_string();
    let platform = r
        .pointer("/hw/platform/base")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let kvmd_version = r
        .pointer("/system/kvmd/version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(InfoSummary { model, platform, kvmd_version })
}

pub fn streamer_status(host: &str, creds: Option<&Credentials>) -> Result<StreamerStatus, String> {
    let v = api_get_json(host, "/api/streamer", creds)?;
    let st = v.pointer("/result/streamer").unwrap_or(&Value::Null);
    let src = st.get("source").unwrap_or(&Value::Null);
    let res = src.get("resolution").unwrap_or(&Value::Null);
    let stream = st.get("stream").unwrap_or(&Value::Null);
    let h264 = st.get("h264").unwrap_or(&Value::Null);

    let online = src.get("online").and_then(Value::as_bool).unwrap_or(false)
        || v.pointer("/result/enabled").and_then(Value::as_bool).unwrap_or(false);
    let width = res.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
    let height = res.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
    let desired_fps = src.get("desired_fps").and_then(Value::as_u64).unwrap_or(0) as u32;
    let captured_fps = src.get("captured_fps").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let queued_fps = stream.get("queued_fps").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let fps = if captured_fps > 0.0 {
        captured_fps
    } else if queued_fps > 0.0 {
        queued_fps
    } else if desired_fps > 0 {
        desired_fps as f32
    } else {
        60.0
    };
    let h264_bitrate = h264.get("bitrate").and_then(Value::as_u64).unwrap_or(0) as u32;
    let audio_present = v
        .pointer("/result/features/has_audio")
        .and_then(Value::as_bool)
        .or_else(|| src.pointer("/audio/present").and_then(Value::as_bool))
        .unwrap_or(true);
    let audio_rate = src.pointer("/audio/rate").and_then(Value::as_u64).unwrap_or(48000) as u32;

    Ok(StreamerStatus {
        online,
        width,
        height,
        fps,
        desired_fps,
        h264_bitrate,
        audio_present,
        audio_rate,
    })
}

pub fn hid_status(host: &str, creds: Option<&Credentials>) -> Result<HidStatus, String> {
    let v = api_get_json(host, "/api/hid", creds)?;
    let r = v.get("result").unwrap_or(&Value::Null);
    Ok(HidStatus {
        online: r.get("online").and_then(Value::as_bool).unwrap_or(false),
        keyboard_online: r.pointer("/keyboard/online").and_then(Value::as_bool).unwrap_or(false),
        mouse_online: r.pointer("/mouse/online").and_then(Value::as_bool).unwrap_or(false),
        mouse_absolute: r.pointer("/mouse/absolute").and_then(Value::as_bool).unwrap_or(false),
        jiggler_enabled: r.pointer("/jiggler/enabled").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// Passive JPEG snapshot (`GET /api/streamer/snapshot`).
/// Does not disturb any active H.264/WebRTC viewer.
pub fn snapshot(host: &str, creds: Option<&Credentials>) -> Result<Vec<u8>, String> {
    let url = format!("{}/api/streamer/snapshot", https_base(host));
    let mut req = tls::http_agent(Duration::from_secs(8)).get(&url);
    if let Some(c) = creds {
        req = req.header("Authorization", &c.auth_header());
    }
    let mut resp = req.call().map_err(|e| format!("{host} snapshot: {e}"))?;
    let status = resp.status();
    if status == 401 || status == 403 {
        return Err(format!("{host}: authentication failed (check PiKVM user/password)"));
    }
    if status != 200 {
        return Err(format!("{host} snapshot: HTTP {status}"));
    }
    resp.body_mut().read_to_vec().map_err(|e| format!("{host} snapshot read: {e}"))
}

/// Type literal ASCII text via PiKVM's `/api/hid/print` endpoint.
pub fn type_text(
    host: &str,
    creds: Option<&Credentials>,
    text: &str,
    slow: bool,
    delay_ms: Option<u32>,
) -> Result<(), String> {
    let mut url = format!("{}/api/hid/print?limit=0&keymap=en-us", https_base(host));
    if slow {
        url.push_str("&slow=1");
    }
    if let Some(ms) = delay_ms {
        let secs = (ms as f64) / 1000.0;
        url.push_str(&format!("&delay={secs:.3}"));
    }
    let mut req = tls::http_agent(Duration::from_secs(15))
        .post(&url)
        .header("Content-Type", "text/plain");
    if let Some(c) = creds {
        req = req.header("Authorization", &c.auth_header());
    }
    let resp = req.send(text).map_err(|e| format!("{host} print: {e}"))?;
    let status = resp.status();
    if status == 401 || status == 403 {
        return Err(format!("{host}: authentication failed (check PiKVM user/password)"));
    }
    if status != 200 {
        return Err(format!("{host} print: HTTP {status}"));
    }
    Ok(())
}

/// Helpful guidance when PiKVM connects but gets no HDMI picture.
pub fn no_picture_help() -> String {
    "The PiKVM is connected but reports no HDMI picture from the MiSTer. Check the HDMI cable, \
     ensure MiSTer.ini has video_mode=8 (1080p60) or video_mode=0 (720p60), vsync_adjust=0, hdr=0, \
     and restart the MiSTer while the PiKVM is powered on."
        .into()
}

/// Probe a single IPv4 address for a PiKVM (`GET https://<ip>/api/info`).
fn probe(ip: Ipv4Addr, timeout: Duration) -> Option<Found> {
    // Fast TCP pre-check so unresponsive LAN hosts don't spin up TLS handshakes.
    let addr = SocketAddr::from((ip, 443));
    let tcp = TcpStream::connect_timeout(&addr, timeout).ok()?;
    drop(tcp);

    let url = format!("https://{ip}/api/info");
    let mut resp = tls::http_agent(timeout).get(&url).call().ok()?;
    let status = resp.status();
    if status != 200 && status != 401 {
        return None;
    }
    let body = resp.body_mut().read_json::<Value>().ok()?;
    if status == 401 {
        let err = body.pointer("/result/error").and_then(Value::as_str)?;
        if err == "UnauthorizedError" && body.get("ok").and_then(Value::as_bool) == Some(false) {
            return Some(Found { address: ip, auth_required: true, model: "PiKVM".into() });
        }
        return None;
    }
    if body.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let has_kvmd = body.pointer("/result/system/kvmd").is_some() || body.pointer("/result/hw/platform").is_some();
    if !has_kvmd {
        return None;
    }
    let model = body
        .pointer("/result/hw/platform/type")
        .and_then(Value::as_str)
        .map(|s| format!("PiKVM ({s})"))
        .unwrap_or_else(|| "PiKVM".into());
    Some(Found { address: ip, auth_required: false, model })
}

/// Scan `addresses` in parallel for PiKVM devices.
pub fn scan(addresses: Vec<Ipv4Addr>, timeout: Duration) -> Vec<Found> {
    if addresses.is_empty() {
        return Vec::new();
    }
    let (tx, rx) = mpsc::channel();
    let work = Arc::new(Mutex::new(addresses.into_iter()));
    // As many as kvms-jetkvm: a /24 in about a second.
    let threads = 128usize;
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let work = work.clone();
        let tx = tx.clone();
        handles.push(thread::spawn(move || loop {
            let ip = match work.lock().unwrap().next() {
                Some(ip) => ip,
                None => break,
            };
            if let Some(found) = probe(ip, timeout) {
                let _ = tx.send(found);
            }
        }));
    }
    drop(tx);
    let mut found: Vec<Found> = rx.iter().collect();
    for h in handles {
        let _ = h.join();
    }
    found.sort_by_key(|f| f.address);
    found
}

/// One decoded video frame (BGRA, 4 bytes per pixel, top-down).
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub number: u64,
    pub received: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Connecting,
    Connected,
    Closed(String),
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub video_packets: u64,
    pub decoded: u64,
    pub decode_errors: u64,
    pub hid_sent: u64,
    pub codec: String,
}

#[derive(Default)]
struct Shared {
    frame: Option<Frame>,
    state: Option<State>,
    hid_ready: bool,
    stats: Stats,
    fps: f32,
}

enum HidCmd {
    Key { usage: u8, down: bool },
    Keyboard { modifiers: u8, keys: [u8; 6] },
    MouseRelative { dx: i32, dy: i32, buttons: Option<u8> },
    MouseButton { bit: u8, down: bool },
    Pointer { x: u32, y: u32, buttons: u8 },
    Wheel { dx: i8, dy: i8 },
}

/// An active connection to a PiKVM: `/api/ws` control+HID and optional
/// `/api/media/ws` H.264 video decode.
pub struct Connection {
    host: String,
    creds: Option<Credentials>,
    hid_tx: Sender<HidCmd>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Connection {
    /// Connect to PiKVM control/HID (`/api/ws`) and H.264 video (`/api/media/ws`).
    pub fn connect(host: &str, creds: Option<&Credentials>) -> Result<Self, String> {
        Self::connect_opts(host, creds, true)
    }

    /// Connect to PiKVM control/HID (`/api/ws`) only, without starting H.264 video.
    pub fn connect_hid_only(host: &str, creds: Option<&Credentials>) -> Result<Self, String> {
        Self::connect_opts(host, creds, false)
    }

    fn connect_opts(host: &str, creds: Option<&Credentials>, with_video: bool) -> Result<Self, String> {
        let key = address_key(host);
        let creds_owned = creds.cloned();
        let auth_header = creds_owned.as_ref().map(Credentials::auth_header);

        // Quick streamer status query to learn real FPS and verify credentials early.
        let initial_fps = match streamer_status(&key, creds_owned.as_ref()) {
            Ok(st) => {
                if st.fps > 1.0 { st.fps } else { 60.0 }
            }
            Err(e) if e.contains("authentication failed") => return Err(e),
            Err(_) => 60.0,
        };

        // Open control/HID WebSocket synchronously so connection/auth errors fail fast.
        let ws = tls::connect_wss(&key, "/api/ws", auth_header.as_deref(), None, Duration::from_secs(6))
            .map_err(|e| format!("PiKVM {key}: {e}"))?;

        let shared = Arc::new((
            Mutex::new(Shared {
                frame: None,
                state: Some(State::Connected),
                hid_ready: true,
                stats: Stats { codec: "H264".into(), ..Default::default() },
                fps: initial_fps,
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let (hid_tx, hid_rx) = mpsc::channel();
        let mut threads = Vec::new();

        // Control + HID thread
        {
            let shared_c = shared.clone();
            let stop_c = stop.clone();
            let name = format!("pikvm-ws-{key}");
            let h = thread::Builder::new()
                .name(name)
                .spawn(move || control_loop(ws, hid_rx, shared_c, stop_c))
                .map_err(|e| format!("spawn pikvm control thread: {e}"))?;
            threads.push(h);
        }

        // H.264 video thread + OpenH264 decoder thread
        if with_video {
            let decoder = Decoder::new().map_err(|e| format!("openh264: {e}"))?;
            let (vid_tx, vid_rx) = mpsc::sync_channel::<Vec<u8>>(8);
            {
                let shared_d = shared.clone();
                let h = thread::Builder::new()
                    .name(format!("pikvm-decode-{key}"))
                    .spawn(move || decode_loop(decoder, vid_rx, shared_d))
                    .map_err(|e| format!("spawn pikvm decode thread: {e}"))?;
                threads.push(h);
            }
            {
                let host_v = key.clone();
                let auth_v = auth_header.clone();
                let shared_v = shared.clone();
                let stop_v = stop.clone();
                let h = thread::Builder::new()
                    .name(format!("pikvm-media-{key}"))
                    .spawn(move || media_loop(&host_v, auth_v.as_deref(), vid_tx, shared_v, stop_v))
                    .map_err(|e| format!("spawn pikvm media thread: {e}"))?;
                threads.push(h);
            }
        }

        Ok(Self {
            host: key,
            creds: creds_owned,
            hid_tx,
            shared,
            stop,
            threads,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn state(&self) -> State {
        self.shared.0.lock().unwrap().state.clone().unwrap_or(State::Connecting)
    }

    pub fn stats(&self) -> Stats {
        self.shared.0.lock().unwrap().stats.clone()
    }

    pub fn video_fps(&self) -> f32 {
        let fps = self.shared.0.lock().unwrap().fps;
        if fps > 1.0 { fps } else { 60.0 }
    }

    pub fn frame(&self) -> Option<Frame> {
        self.shared.0.lock().unwrap().frame.clone()
    }

    pub fn wait_frame(&self, after: u64, timeout: Duration) -> Result<Frame, String> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        loop {
            if let Some(f) = &g.frame {
                if f.number > after {
                    return Ok(f.clone());
                }
            }
            if let Some(State::Closed(why)) = &g.state {
                return Err(why.clone());
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err(no_picture_help());
            };
            let (ng, _) = cv.wait_timeout(g, left).unwrap();
            g = ng;
        }
    }

    pub fn take_frame(&self, after: u64, timeout: Duration) -> Result<Option<Frame>, String> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        loop {
            if g.frame.as_ref().is_some_and(|f| f.number > after) {
                return Ok(g.frame.take());
            }
            if let Some(State::Closed(why)) = &g.state {
                return Err(why.clone());
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let (ng, _) = cv.wait_timeout(g, left).unwrap();
            g = ng;
        }
    }

    pub fn wait_hid(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        loop {
            if g.hid_ready {
                return Ok(());
            }
            if let Some(State::Closed(why)) = &g.state {
                return Err(why.clone());
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err("timed out waiting for PiKVM HID".into());
            };
            let (ng, _) = cv.wait_timeout(g, left).unwrap();
            g = ng;
        }
    }

    /// Press or release a single USB HID keyboard usage ID (page 0x07).
    pub fn key(&self, usage: u8, down: bool) {
        let _ = self.hid_tx.send(HidCmd::Key { usage, down });
    }

    /// Send a full 6KRO keyboard state (compatibility helper matching `kvms-jetkvm`).
    pub fn keyboard(&self, modifiers: u8, keys: &[u8]) {
        let mut k = [0u8; 6];
        let n = keys.len().min(6);
        k[..n].copy_from_slice(&keys[..n]);
        let _ = self.hid_tx.send(HidCmd::Keyboard { modifiers, keys: k });
    }

    /// Relative mouse move + button bitmask (bit 0 left, bit 1 right, bit 2 middle).
    pub fn mouse_relative(&self, dx: i8, dy: i8, buttons: u8) {
        let _ = self.hid_tx.send(HidCmd::MouseRelative {
            dx: dx as i32,
            dy: dy as i32,
            buttons: Some(buttons),
        });
    }

    /// Relative mouse move by an arbitrary delta (chunked to `-127..=127`) without altering buttons.
    pub fn mouse_move_delta(&self, dx: i32, dy: i32) {
        let _ = self.hid_tx.send(HidCmd::MouseRelative { dx, dy, buttons: None });
    }

    /// Explicit mouse button press/release (bit 1=left, 2=right, 4=middle).
    pub fn mouse_button(&self, bit: u8, down: bool) {
        let _ = self.hid_tx.send(HidCmd::MouseButton { bit, down });
    }

    /// Absolute pointer move (`x`, `y` in `0..=POINTER_MAX`) + button bitmask.
    pub fn pointer(&self, x: u32, y: u32, buttons: u8) {
        let _ = self.hid_tx.send(HidCmd::Pointer { x, y, buttons });
    }

    /// Vertical mouse wheel scroll (positive = up, negative = down).
    pub fn wheel(&self, delta: i8) {
        let _ = self.hid_tx.send(HidCmd::Wheel { dx: 0, dy: delta });
    }

    /// Start HDMI audio capture for this PiKVM using the given `AudioMode`.
    pub fn start_audio(
        &self,
        mode: AudioMode,
    ) -> Result<(Receiver<Result<AudioPcm, String>>, Arc<AtomicBool>), String> {
        let auth = self.creds.as_ref().map(Credentials::auth_header);
        audio::start_audio(&self.host, auth, mode)
    }

    /// Take a passive JPEG snapshot from this PiKVM.
    pub fn snapshot(&self) -> Result<Vec<u8>, String> {
        snapshot(&self.host, self.creds.as_ref())
    }

    /// Type text using PiKVM's `/api/hid/print`.
    pub fn type_text(&self, text: &str, slow: bool, delay_ms: Option<u32>) -> Result<(), String> {
        type_text(&self.host, self.creds.as_ref(), text, slow, delay_ms)
    }

    pub fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn set_closed(shared: &Arc<(Mutex<Shared>, Condvar)>, why: String) {
    let (lock, cv) = &**shared;
    let mut g = lock.lock().unwrap();
    if !matches!(g.state, Some(State::Closed(_))) {
        g.state = Some(State::Closed(why));
    }
    cv.notify_all();
}

fn ws_send_text(ws: &mut tungstenite::WebSocket<tls::TlsStream>, text: String) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut msg = Some(tungstenite::Message::text(text));
    loop {
        let res = if let Some(m) = msg.take() { ws.send(m) } else { ws.flush() };
        match res {
            Ok(()) => return Ok(()),
            Err(tungstenite::Error::Io(ref io))
                if matches!(io.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                if Instant::now() >= deadline {
                    return Err("ws write timed out".into());
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(format!("ws send: {e}")),
        }
    }
}

/// Scale `0..=POINTER_MAX` to PiKVM's `-32768..=32767` absolute range.
fn scale_abs(v: u32) -> i32 {
    let clamped = v.min(POINTER_MAX) as i64;
    ((clamped * 65535) / (POINTER_MAX as i64) - 32768) as i32
}

/// Sync a target button bitmask against `cur_buttons`, sending `mouse_button`
/// events only for bits that changed.
fn sync_buttons(
    ws: &mut tungstenite::WebSocket<tls::TlsStream>,
    cur_buttons: &mut u8,
    next_buttons: u8,
    sent: &mut u64,
) -> Result<(), String> {
    for bit in [1u8, 2, 4] {
        let was = (*cur_buttons & bit) != 0;
        let now = (next_buttons & bit) != 0;
        if was != now {
            if let Some(name) = hid::button_name(bit) {
                let ev = json!({"event_type": "mouse_button", "event": {"button": name, "state": now}}).to_string();
                ws_send_text(ws, ev)?;
                *sent += 1;
            }
        }
    }
    *cur_buttons = next_buttons;
    Ok(())
}

fn control_loop(
    mut ws: tungstenite::WebSocket<tls::TlsStream>,
    rx: Receiver<HidCmd>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    stop: Arc<AtomicBool>,
) {
    let _ = ws.get_ref().get_ref().set_nonblocking(true);
    let mut held = Held::default();
    let mut last_ping = Instant::now();
    let mut last_heard = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        // Wait briefly for HID commands so input wakes up immediately without spinning CPU.
        let first = match rx.recv_timeout(Duration::from_millis(15)) {
            Ok(cmd) => Some(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let mut sent = 0u64;
        let mut pending = first;
        while let Some(cmd) = pending {
            if let Err(e) = handle_hid_cmd(&mut ws, cmd, &mut held, &mut sent) {
                set_closed(&shared, format!("PiKVM control: {e}"));
                return;
            }
            pending = match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => None,
            };
        }
        if sent > 0 {
            shared.0.lock().unwrap().stats.hid_sent += sent;
        }

        // Drain incoming messages from /api/ws (pings, state updates, close)
        loop {
            let message = ws.read();
            if message.is_ok() {
                last_heard = Instant::now();
            }
            match message {
                Ok(tungstenite::Message::Ping(p)) => {
                    let _ = ws.send(tungstenite::Message::Pong(p));
                }
                Ok(tungstenite::Message::Text(t)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        if v.get("event_type").and_then(Value::as_str) == Some("streamer_state") {
                            if let Some(fps) = v
                                .pointer("/event/streamer/source/captured_fps")
                                .and_then(Value::as_f64)
                            {
                                if fps > 1.0 {
                                    shared.0.lock().unwrap().fps = fps as f32;
                                }
                            }
                        }
                    }
                }
                Ok(tungstenite::Message::Close(_)) => {
                    set_closed(&shared, "PiKVM control websocket closed".into());
                    return;
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(ref io))
                    if matches!(io.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    break;
                }
                Err(e) => {
                    set_closed(&shared, format!("PiKVM control read: {e}"));
                    return;
                }
            }
        }

        // Unplugged or off the network: TCP alone takes many minutes to say so.
        if last_heard.elapsed() >= SILENT {
            set_closed(&shared, "the PiKVM stopped answering".into());
            return;
        }
        if last_ping.elapsed() >= PING {
            last_ping = Instant::now();
            let _ = ws.send(tungstenite::Message::Ping(Vec::new().into()));
        }
        let _ = ws.flush();
    }

    // Closing: what's still queued is mostly releases. Send it, then let go
    // of anything left, so nothing stays held on the MiSTer.
    let mut sent = 0u64;
    let queued: Vec<HidCmd> = rx.try_iter().collect();
    for cmd in queued {
        if handle_hid_cmd(&mut ws, cmd, &mut held, &mut sent).is_err() {
            return;
        }
    }
    for cmd in held.releases() {
        if handle_hid_cmd(&mut ws, cmd, &mut held, &mut sent).is_err() {
            return;
        }
    }
    let _ = ws.close(None);
    let _ = ws.flush();
}

/// How often the control connection is pinged, and how long the PiKVM may
/// say nothing at all before it's taken for gone.
const PING: Duration = Duration::from_secs(10);
const SILENT: Duration = Duration::from_secs(30);

/// What's held down on the PiKVM's USB keyboard and mouse.
#[derive(Default)]
struct Held {
    buttons: u8,
    /// Keys pressed one at a time (`HidCmd::Key`).
    single: BTreeSet<u8>,
    /// The last full keyboard state (`HidCmd::Keyboard`).
    mods: u8,
    keys: [u8; 6],
}

impl Held {
    /// The commands that let go of everything.
    fn releases(&self) -> Vec<HidCmd> {
        let mut out: Vec<HidCmd> = self.single.iter().map(|&usage| HidCmd::Key { usage, down: false }).collect();
        if self.mods != 0 || self.keys != [0; 6] {
            out.push(HidCmd::Keyboard { modifiers: 0, keys: [0; 6] });
        }
        if self.buttons != 0 {
            out.push(HidCmd::MouseRelative { dx: 0, dy: 0, buttons: Some(0) });
        }
        out
    }
}

fn handle_hid_cmd(
    ws: &mut tungstenite::WebSocket<tls::TlsStream>,
    cmd: HidCmd,
    held: &mut Held,
    sent: &mut u64,
) -> Result<(), String> {
    let Held { buttons: cur_buttons, single, mods: cur_mods, keys: cur_keys } = held;
    match cmd {
        HidCmd::Key { usage, down } => {
            if down {
                single.insert(usage);
            } else {
                single.remove(&usage);
            }
            if let Some(code) = hid::hid_to_web_code(usage) {
                let ev = json!({"event_type": "key", "event": {"key": code, "state": down}}).to_string();
                ws_send_text(ws, ev)?;
                *sent += 1;
            }
        }
        HidCmd::Keyboard { modifiers, keys } => {
            // Diff modifiers (bits 0..8 -> usages 0xE0..=0xE7)
            for bit in 0..8u8 {
                let mask = 1u8 << bit;
                let was = (*cur_mods & mask) != 0;
                let now = (modifiers & mask) != 0;
                if was != now {
                    if let Some(code) = hid::hid_to_web_code(0xE0 + bit) {
                        let ev = json!({"event_type": "key", "event": {"key": code, "state": now}}).to_string();
                        ws_send_text(ws, ev)?;
                        *sent += 1;
                    }
                }
            }
            *cur_mods = modifiers;

            // Release old keys not in new set
            for &old in cur_keys.iter() {
                if old != 0 && !keys.contains(&old) {
                    if let Some(code) = hid::hid_to_web_code(old) {
                        let ev = json!({"event_type": "key", "event": {"key": code, "state": false}}).to_string();
                        ws_send_text(ws, ev)?;
                        *sent += 1;
                    }
                }
            }
            // Press new keys not in old set
            for &new in keys.iter() {
                if new != 0 && !cur_keys.contains(&new) {
                    if let Some(code) = hid::hid_to_web_code(new) {
                        let ev = json!({"event_type": "key", "event": {"key": code, "state": true}}).to_string();
                        ws_send_text(ws, ev)?;
                        *sent += 1;
                    }
                }
            }
            *cur_keys = keys;
        }
        HidCmd::MouseRelative { mut dx, mut dy, buttons } => {
            while dx != 0 || dy != 0 {
                let sx = dx.clamp(-127, 127);
                let sy = dy.clamp(-127, 127);
                let ev = json!({"event_type": "mouse_relative", "event": {"delta": {"x": sx, "y": sy}}}).to_string();
                ws_send_text(ws, ev)?;
                *sent += 1;
                dx -= sx;
                dy -= sy;
            }
            if let Some(b) = buttons {
                sync_buttons(ws, cur_buttons, b, sent)?;
            }
        }
        HidCmd::MouseButton { bit, down } => {
            if let Some(name) = hid::button_name(bit) {
                let ev = json!({"event_type": "mouse_button", "event": {"button": name, "state": down}}).to_string();
                ws_send_text(ws, ev)?;
                *sent += 1;
                if down {
                    *cur_buttons |= bit;
                } else {
                    *cur_buttons &= !bit;
                }
            }
        }
        HidCmd::Pointer { x, y, buttons } => {
            let px = scale_abs(x);
            let py = scale_abs(y);
            let ev = json!({"event_type": "mouse_move", "event": {"to": {"x": px, "y": py}}}).to_string();
            ws_send_text(ws, ev)?;
            *sent += 1;
            sync_buttons(ws, cur_buttons, buttons, sent)?;
        }
        HidCmd::Wheel { dx, dy } => {
            let ev = json!({"event_type": "mouse_wheel", "event": {"delta": {"x": dx, "y": dy}}}).to_string();
            ws_send_text(ws, ev)?;
            *sent += 1;
        }
    }
    Ok(())
}

fn media_loop(
    host: &str,
    auth_header: Option<&str>,
    video_tx: mpsc::SyncSender<Vec<u8>>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    stop: Arc<AtomicBool>,
) {
    let mut ws = match tls::connect_wss(host, "/api/media/ws", auth_header, None, Duration::from_secs(6)) {
        Ok(ws) => ws,
        Err(e) => {
            set_closed(&shared, format!("PiKVM media: {e}"));
            return;
        }
    };
    let start = json!({"event_type": "start", "event": {"type": "video", "format": "h264"}}).to_string();
    if let Err(e) = ws.send(tungstenite::Message::text(start)) {
        set_closed(&shared, format!("PiKVM media start: {e}"));
        return;
    }
    let _ = ws.get_ref().get_ref().set_read_timeout(Some(Duration::from_millis(250)));

    let mut got_keyframe = false;
    while !stop.load(Ordering::Relaxed) {
        match ws.read() {
            Ok(tungstenite::Message::Binary(pay)) => {
                if pay.len() >= 3 && pay[0] == 1 {
                    let is_key = pay[1] == 1;
                    let nal = &pay[2..];
                    if !got_keyframe {
                        if is_key || contains_sps(nal) {
                            got_keyframe = true;
                        } else {
                            continue;
                        }
                    }
                    shared.0.lock().unwrap().stats.video_packets += 1;
                    // If the decoder falls behind, skip to the next keyframe:
                    // the pictures after a missing one would decode to garbage.
                    match video_tx.try_send(nal.to_vec()) {
                        Ok(()) => {}
                        Err(mpsc::TrySendError::Full(data)) => {
                            if is_key {
                                let _ = video_tx.send(data);
                            } else {
                                got_keyframe = false;
                            }
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => return,
                    }
                }
            }
            Ok(tungstenite::Message::Ping(p)) => {
                let _ = ws.send(tungstenite::Message::Pong(p));
            }
            Ok(tungstenite::Message::Close(_)) => {
                set_closed(&shared, "PiKVM media stream closed".into());
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref io))
                if matches!(io.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(e) => {
                set_closed(&shared, format!("PiKVM media read: {e}"));
                return;
            }
        }
    }
}

fn contains_sps(nal: &[u8]) -> bool {
    nal.windows(5)
        .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 0 && w[3] == 1 && (w[4] & 0x1F) == 7)
}

fn decode_loop(
    mut decoder: Decoder,
    rx: Receiver<Vec<u8>>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_key_normalizes_schemes_and_case() {
        assert_eq!(address_key("pikvm://192.168.1.27/"), "192.168.1.27");
        assert_eq!(address_key("pikvm-ssh://PiKVM.Local:443/"), "pikvm.local:443");
        assert_eq!(address_key("https://10.0.0.5"), "10.0.0.5");
        assert_eq!(address_key("  192.168.1.10  "), "192.168.1.10");
    }

    #[test]
    fn credentials_default_user_and_auth_header() {
        let c = Credentials::new("", "secret");
        assert_eq!(c.user, "admin");
        assert_eq!(c.auth_header(), format!("Basic {}", B64.encode("admin:secret")));
    }

    #[test]
    fn scale_abs_maps_full_range() {
        assert_eq!(scale_abs(0), -32768);
        assert_eq!(scale_abs(POINTER_MAX), 32767);
        assert!((-2..=2).contains(&scale_abs(POINTER_MAX / 2)));
    }

    #[test]
    fn contains_sps_detects_annex_b_sps() {
        assert!(contains_sps(&[0, 0, 0, 1, 0x67, 0x42]));
        assert!(!contains_sps(&[0, 0, 0, 1, 0x41, 0x9A]));
    }

    #[test]
    fn closing_releases_everything_held() {
        assert!(Held::default().releases().is_empty());
        let held = Held { buttons: 1, single: BTreeSet::from([0x04, 0xE0]), mods: 2, keys: [5, 0, 0, 0, 0, 0] };
        let r = held.releases();
        assert!(matches!(r[0], HidCmd::Key { usage: 0x04, down: false }));
        assert!(matches!(r[1], HidCmd::Key { usage: 0xE0, down: false }));
        assert!(matches!(r[2], HidCmd::Keyboard { modifiers: 0, keys: [0, 0, 0, 0, 0, 0] }));
        assert!(matches!(r[3], HidCmd::MouseRelative { dx: 0, dy: 0, buttons: Some(0) }));
        assert_eq!(r.len(), 4);
    }

    #[test]
    fn audio_mode_scheme_override() {
        assert_eq!(audio_mode("pikvm-ssh://10.0.0.1"), AudioMode::Ssh);
    }
}
