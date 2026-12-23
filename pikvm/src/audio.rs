//! PiKVM HDMI audio capture (48 kHz 16-bit stereo PCM):
//! - `AudioMode::Janus` (default): zero-SSH WebRTC Opus over `wss://<host>/janus/ws`
//!   using `str0m` + pure-Rust `mousiki` Opus decoder.
//! - `AudioMode::Ssh`: bit-exact uncompressed 48 kHz `S16_LE` LPCM off
//!   `hw:tc358743,0` over `ssh -o LogLevel=ERROR root@<host> python3 -`.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use mousiki::{Channels, Decoder as OpusDecoder};
use serde_json::{json, Value};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use crate::tls::{connect_wss, host_port};

/// How PiKVM HDMI audio is captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioMode {
    /// PiKVM's built-in Janus WebRTC Opus stream (works with HTTPS login only).
    #[default]
    Janus,
    /// Bit-exact 48 kHz 16-bit stereo LPCM from `hw:tc358743,0` over SSH.
    Ssh,
}

impl AudioMode {
    pub fn parse(s: &str) -> Self {
        if s.trim().eq_ignore_ascii_case("ssh") {
            Self::Ssh
        } else {
            Self::Janus
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Janus => "janus",
            Self::Ssh => "ssh",
        }
    }
}

/// One decoded 48 kHz interleaved 16-bit stereo audio chunk.
pub struct AudioPcm {
    pub channels: u16,
    pub rate: u32,
    pub samples: Vec<i16>,
}

/// Start PiKVM HDMI audio capture in a background thread.
/// Dropping or setting the returned `stop` flag ends the stream cleanly.
pub fn start_audio(
    host: &str,
    auth_header: Option<String>,
    mode: AudioMode,
) -> Result<(Receiver<Result<AudioPcm, String>>, Arc<AtomicBool>), String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel::<Result<AudioPcm, String>>(256);
    let host = host.to_string();
    let stop_bg = stop.clone();
    match mode {
        AudioMode::Janus => {
            thread::Builder::new()
                .name(format!("pikvm-janus-{host}"))
                .spawn(move || {
                    if let Err(e) = run_janus_audio(&host, auth_header.as_deref(), &tx, &stop_bg) {
                        if !stop_bg.load(Ordering::Relaxed) {
                            let _ = tx.send(Err(e));
                        }
                    }
                })
                .map_err(|e| format!("spawn pikvm janus audio thread: {e}"))?;
        }
        AudioMode::Ssh => {
            thread::Builder::new()
                .name(format!("pikvm-ssh-audio-{host}"))
                .spawn(move || {
                    if let Err(e) = run_ssh_alsa_audio(&host, &tx, &stop_bg) {
                        if !stop_bg.load(Ordering::Relaxed) {
                            let _ = tx.send(Err(e));
                        }
                    }
                })
                .map_err(|e| format!("spawn pikvm ssh audio thread: {e}"))?;
        }
    }
    Ok((rx, stop))
}

const REMOTE_ALSA_STREAM: &str = r#"
import ctypes, sys

asound = ctypes.CDLL("libasound.so.2")
pcm = ctypes.c_void_p()
hw = ctypes.c_void_p()

rc = asound.snd_pcm_open(ctypes.byref(pcm), b"hw:tc358743,0", 1, 0)
if rc < 0:
    sys.stderr.write(f"snd_pcm_open failed ({rc}); mute/close PiKVM WebRTC audio first\n")
    sys.exit(2)
assert asound.snd_pcm_hw_params_malloc(ctypes.byref(hw)) == 0
assert asound.snd_pcm_hw_params_any(pcm, hw) >= 0
assert asound.snd_pcm_hw_params_set_access(pcm, hw, 3) == 0
assert asound.snd_pcm_hw_params_set_channels(pcm, hw, 2) == 0
assert asound.snd_pcm_hw_params_set_format(pcm, hw, 2) == 0
rate = ctypes.c_uint(48000)
dirp = ctypes.c_int(0)
assert asound.snd_pcm_hw_params_set_rate_near(pcm, hw, ctypes.byref(rate), ctypes.byref(dirp)) == 0
assert asound.snd_pcm_hw_params(pcm, hw) == 0
if rate.value != 48000:
    sys.stderr.write(f"HDMI audio is {rate.value} Hz, not 48000 (MiSTer.ini: hdmi_audio_96k=0)\n")
    sys.exit(2)
asound.snd_pcm_hw_params_free(hw)

period = 480
buf = (ctypes.c_int16 * (period * 2))()
out = sys.stdout.buffer
try:
    while True:
        n = asound.snd_pcm_readi(pcm, buf, period)
        if n < 0:
            if asound.snd_pcm_recover(pcm, n, 1) < 0:
                sys.stderr.write(f"HDMI audio stopped ({n})\n")
                sys.exit(3)
            continue
        out.write(bytes(buf)[: n * 4])
        out.flush()
except BrokenPipeError:
    pass
finally:
    asound.snd_pcm_close(pcm)
"#;

/// `ssh`, without a console window flashing up on Windows.
fn ssh() -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new("ssh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_ssh_alsa_audio(host: &str, tx: &SyncSender<Result<AudioPcm, String>>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let (hostname, _) = host_port(host);
    let target = if hostname.contains('@') { hostname.to_string() } else { format!("root@{hostname}") };
    let mut child = ssh()
        .args(["-o", "LogLevel=ERROR", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5"])
        // Notice a dead connection, or this waits for sound forever.
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
        // "--": an address is never an option.
        .args(["--", &target, "python3", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh {target}: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(REMOTE_ALSA_STREAM.as_bytes());
    }
    let mut stdout = child.stdout.take().ok_or("ssh audio: no stdout")?;

    // 480 stereo frames = 10 ms = 1920 bytes
    let mut buf = [0u8; 480 * 4];
    while !stop.load(Ordering::Relaxed) {
        let mut got = 0usize;
        while got < buf.len() && !stop.load(Ordering::Relaxed) {
            match stdout.read(&mut buf[got..]) {
                Ok(0) => {
                    let mut err_msg = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        let _ = se.read_to_string(&mut err_msg);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    let why = err_msg.trim();
                    return Err(if why.is_empty() {
                        "PiKVM SSH ALSA audio stream closed".into()
                    } else {
                        format!("PiKVM SSH ALSA audio: {why}")
                    });
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("PiKVM SSH ALSA read: {e}"));
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let samples: Vec<i16> = buf.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        match tx.try_send(Ok(AudioPcm { channels: 2, rate: 48000, samples })) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => break,
        }
    }
    drop(stdout);
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

/// Choose a local IPv4 address reachable from `peer_ip` by connecting a UDP probe socket.
fn local_udp_for(peer_ip: IpAddr) -> Result<(UdpSocket, SocketAddr), String> {
    let probe = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("udp bind: {e}"))?;
    probe.connect(SocketAddr::new(peer_ip, 9)).map_err(|e| format!("udp route probe: {e}"))?;
    let local_ip = probe.local_addr().map_err(|e| format!("udp local_addr: {e}"))?.ip();
    drop(probe);

    let sock = UdpSocket::bind(SocketAddr::new(local_ip, 0)).map_err(|e| format!("udp bind {local_ip}: {e}"))?;
    let local = sock.local_addr().map_err(|e| format!("udp local_addr: {e}"))?;
    Ok((sock, local))
}

/// How long WebRTC may take to connect.
const WEBRTC_CONNECT: Duration = Duration::from_secs(15);

enum JanusSignal {
    Candidate(String),
    Closed(String),
}

fn janus_read_json(ws: &mut tungstenite::WebSocket<crate::tls::TlsStream>) -> Result<Value, String> {
    loop {
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                return serde_json::from_str(&t).map_err(|e| format!("janus json: {e}"));
            }
            Ok(tungstenite::Message::Ping(p)) => {
                let _ = ws.send(tungstenite::Message::Pong(p));
            }
            Ok(tungstenite::Message::Close(_)) => return Err("janus websocket closed".into()),
            Ok(_) => {}
            Err(e) => return Err(format!("janus ws read: {e}")),
        }
    }
}

fn run_janus_audio(
    host: &str,
    auth_header: Option<&str>,
    tx: &SyncSender<Result<AudioPcm, String>>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let (name, port) = host_port(host);
    let peer_ip = (name, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {name}: {e}"))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| format!("resolve {name}: no IPv4 address"))?
        .ip();

    let mut ws = connect_wss(host, "/janus/ws", auth_header, Some("janus-protocol"), Duration::from_secs(6))?;

    // 1. Create Janus session
    ws.send(tungstenite::Message::text(json!({"janus": "create", "transaction": "mkvm-1"}).to_string()))
        .map_err(|e| format!("janus create: {e}"))?;
    let resp = janus_read_json(&mut ws)?;
    let session_id = resp
        .pointer("/data/id")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("janus create failed: {resp}"))?;

    // 2. Attach janus.plugin.ustreamer
    ws.send(tungstenite::Message::text(
        json!({
            "janus": "attach",
            "session_id": session_id,
            "plugin": "janus.plugin.ustreamer",
            "transaction": "mkvm-2"
        })
        .to_string(),
    ))
    .map_err(|e| format!("janus attach: {e}"))?;
    let resp = janus_read_json(&mut ws)?;
    let handle_id = resp
        .pointer("/data/id")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("janus attach failed: {resp}"))?;

    // 3. Request watch with audio enabled
    ws.send(tungstenite::Message::text(
        json!({
            "janus": "message",
            "session_id": session_id,
            "handle_id": handle_id,
            "transaction": "mkvm-3",
            "body": {
                "request": "watch",
                "params": { "orientation": 0, "audio": true, "mic": false }
            }
        })
        .to_string(),
    ))
    .map_err(|e| format!("janus watch: {e}"))?;

    // Wait for JSEP offer (skipping initial "ack" and any status events)
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut offer_sdp = None;
    let mut early_candidates: Vec<String> = Vec::new();
    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
        let msg = janus_read_json(&mut ws)?;
        let kind = msg.get("janus").and_then(Value::as_str).unwrap_or("");
        if kind == "error" {
            return Err(format!("janus error: {msg}"));
        }
        if kind == "trickle" {
            if let Some(c) = msg.pointer("/candidate/candidate").and_then(Value::as_str) {
                if !c.is_empty() {
                    early_candidates.push(c.to_string());
                }
            }
            continue;
        }
        if let Some(sdp) = msg.pointer("/jsep/sdp").and_then(Value::as_str) {
            offer_sdp = Some(sdp.to_string());
            break;
        }
    }
    let offer_sdp = offer_sdp.ok_or("janus did not send SDP offer (is HDMI audio enabled on PiKVM?)")?;
    if !offer_sdp.contains("m=audio") {
        return Err("PiKVM Janus offer has no audio track (HDMI audio offline or disabled)".into());
    }

    // 4. Build str0m PeerConnection and accept Janus's SDP offer
    let (sock, local_addr) = local_udp_for(peer_ip)?;
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local_addr, Protocol::Udp).map_err(|e| format!("local cand: {e}"))?);

    let offer = SdpOffer::from_sdp_string(&offer_sdp).map_err(|e| format!("parse janus offer: {e}"))?;
    let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| format!("accept janus offer: {e}"))?;
    let mut answer_sdp = answer.to_sdp_string();
    if answer_sdp.contains("useinbandfec=1") && !answer_sdp.contains("stereo=1") {
        answer_sdp = answer_sdp.replace("useinbandfec=1", "useinbandfec=1;stereo=1");
    }

    for c in early_candidates {
        let c = c.strip_prefix("a=").unwrap_or(&c);
        if let Ok(cand) = Candidate::from_sdp_string(c) {
            if cand.addr().is_ipv4() && cand.proto() == Protocol::Udp {
                rtc.add_remote_candidate(cand);
            }
        }
    }

    // 5. Send SDP answer via Janus "start"
    ws.send(tungstenite::Message::text(
        json!({
            "janus": "message",
            "session_id": session_id,
            "handle_id": handle_id,
            "transaction": "mkvm-4",
            "body": { "request": "start" },
            "jsep": { "type": "answer", "sdp": answer_sdp }
        })
        .to_string(),
    ))
    .map_err(|e| format!("janus start: {e}"))?;

    // Background thread handles Janus trickle candidates and 20s keepalives
    let (sig_tx, sig_rx) = mpsc::channel::<JanusSignal>();
    let sig_stop = stop.clone();
    let _ = ws.get_ref().get_ref().set_nonblocking(true);
    let sig_thread = thread::Builder::new()
        .name(format!("pikvm-janus-sig-{name}"))
        .spawn(move || {
            let mut last_ka = Instant::now();
            let mut ka_n = 10u64;
            let is_wb = |e: &tungstenite::Error| {
                matches!(e, tungstenite::Error::Io(io) if matches!(io.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut))
            };
            while !sig_stop.load(Ordering::Relaxed) {
                if last_ka.elapsed() >= Duration::from_secs(20) {
                    last_ka = Instant::now();
                    ka_n += 1;
                    let ka = json!({"janus": "keepalive", "session_id": session_id, "transaction": format!("ka-{ka_n}")}).to_string();
                    match ws.send(tungstenite::Message::text(ka)) {
                        Ok(()) => {}
                        Err(e) if is_wb(&e) => {}
                        Err(e) => {
                            let _ = sig_tx.send(JanusSignal::Closed(format!("janus keepalive: {e}")));
                            return;
                        }
                    }
                }
                match ws.read() {
                    Ok(tungstenite::Message::Text(t)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            if v.get("janus").and_then(Value::as_str) == Some("trickle") {
                                if let Some(c) = v.pointer("/candidate/candidate").and_then(Value::as_str) {
                                    if !c.is_empty() {
                                        let _ = sig_tx.send(JanusSignal::Candidate(c.to_string()));
                                    }
                                }
                            } else if v.get("janus").and_then(Value::as_str) == Some("hangup") {
                                let _ = sig_tx.send(JanusSignal::Closed("janus hangup".into()));
                                return;
                            }
                        }
                    }
                    Ok(tungstenite::Message::Close(_)) => {
                        let _ = sig_tx.send(JanusSignal::Closed("janus closed".into()));
                        return;
                    }
                    Ok(_) => {}
                    Err(e) if is_wb(&e) => {
                        let _ = ws.flush();
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        let _ = sig_tx.send(JanusSignal::Closed(format!("janus ws: {e}")));
                        return;
                    }
                }
            }
            let _ = ws.send(tungstenite::Message::text(
                json!({"janus": "destroy", "session_id": session_id, "transaction": "bye"}).to_string(),
            ));
            let _ = ws.flush();
        })
        .ok();

    let mut decoder = OpusDecoder::new(48000, Channels::Stereo).map_err(|e| format!("opus decoder init: {e:?}"))?;
    let mut pcm_scratch = vec![0i16; 5760 * 2]; // up to 120ms stereo Opus frame
    let mut udp_buf = vec![0u8; 2048];
    let mut result = Ok(());
    let started = Instant::now();
    let mut connected = false;

    'main: while !stop.load(Ordering::Relaxed) {
        while let Ok(sig) = sig_rx.try_recv() {
            match sig {
                JanusSignal::Candidate(c) => {
                    let c = c.strip_prefix("a=").unwrap_or(&c);
                    if let Ok(cand) = Candidate::from_sdp_string(c) {
                        if cand.addr().is_ipv4() && cand.proto() == Protocol::Udp {
                            rtc.add_remote_candidate(cand);
                        }
                    }
                }
                JanusSignal::Closed(why) => {
                    result = Err(why);
                    break 'main;
                }
            }
        }

        let timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(t)) => {
                    let _ = sock.send_to(&t.contents, t.destination);
                }
                Ok(Output::Event(Event::IceConnectionStateChange(
                    IceConnectionState::Connected | IceConnectionState::Completed,
                ))) => connected = true,
                Ok(Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected))) => {
                    result = Err("janus WebRTC audio disconnected".into());
                    break 'main;
                }
                Ok(Output::Event(Event::MediaData(m))) if m.params.spec().codec == Codec::Opus => {
                    if let Ok(n_per_ch) = decoder.decode(&m.data, &mut pcm_scratch, false) {
                        if n_per_ch > 0 {
                            let samples = pcm_scratch[..n_per_ch * 2].to_vec();
                            match tx.try_send(Ok(AudioPcm { channels: 2, rate: 48000, samples })) {
                                Ok(()) | Err(TrySendError::Full(_)) => {}
                                Err(TrySendError::Disconnected(_)) => break 'main,
                            }
                        }
                    }
                }
                Ok(Output::Event(_)) => {}
                Err(e) => {
                    result = Err(format!("janus webrtc: {e}"));
                    break 'main;
                }
            }
        };

        if !connected && started.elapsed() >= WEBRTC_CONNECT {
            result = Err("no WebRTC connection to the PiKVM for audio (is UDP blocked by a firewall?)".into());
            break;
        }

        let wait = timeout
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), Duration::from_millis(20));
        let _ = sock.set_read_timeout(Some(wait));
        udp_buf.resize(2048, 0);
        let input = match sock.recv_from(&mut udp_buf) {
            Ok((n, source)) => {
                udp_buf.truncate(n);
                match udp_buf.as_slice().try_into() {
                    Ok(contents) => Input::Receive(
                        Instant::now(),
                        Receive { proto: Protocol::Udp, source, destination: local_addr, contents },
                    ),
                    Err(_) => continue,
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Input::Timeout(Instant::now()),
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset) => {
                Input::Timeout(Instant::now())
            }
            Err(e) => {
                result = Err(format!("janus udp: {e}"));
                break;
            }
        };
        if let Err(e) = rtc.handle_input(input) {
            result = Err(format!("janus webrtc input: {e}"));
            break;
        }
    }

    stop.store(true, Ordering::Relaxed);
    rtc.disconnect();
    if let Some(t) = sig_thread {
        let _ = t.join();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_mode_parsing() {
        assert_eq!(AudioMode::parse("ssh"), AudioMode::Ssh);
        assert_eq!(AudioMode::parse("SSH"), AudioMode::Ssh);
        assert_eq!(AudioMode::parse("janus"), AudioMode::Janus);
        assert_eq!(AudioMode::parse(""), AudioMode::Janus);
    }
}
