//! Optional JetKVM v2 HDMI I2S audio capture over SSH ALSA.
//!
//! Requires JetKVM v2 with Developer Mode SSH enabled and HDMI I2S capture
//! support (`/dev/snd/pcmC0D0c`, 48 kHz 16-bit stereo `S16_LE`).
//! Streams raw PCM via `/userdata/bin/jetkvm-alsa-cap` (if installed on the
//! device) or `arecord -q -D hw:0,0 -f S16_LE -r 48000 -c 2 -t raw -`.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use crate::address_key;

/// One 48 kHz interleaved 16-bit stereo audio chunk.
pub struct AudioPcm {
    pub channels: u16,
    pub rate: u32,
    pub samples: Vec<i16>,
}

fn ssh_audio_map() -> &'static Mutex<HashMap<String, bool>> {
    static M: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// Enable or disable SSH ALSA HDMI audio for a JetKVM v2 address.
pub fn set_ssh_audio(address: &str, enabled: bool) {
    ssh_audio_map().lock().unwrap().insert(address_key(address), enabled);
}

/// Whether SSH ALSA HDMI audio is enabled for `address` (or `JETKVM_SSH_AUDIO=1`).
pub fn ssh_audio(address: &str) -> bool {
    if let Some(&v) = ssh_audio_map().lock().unwrap().get(&address_key(address)) {
        return v;
    }
    std::env::var("JETKVM_SSH_AUDIO")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// Start JetKVM v2 SSH ALSA capture in a background thread.
/// Setting or dropping the returned `stop` flag kills the SSH child cleanly.
pub fn start_ssh_audio(host: &str) -> Result<(Receiver<Result<AudioPcm, String>>, Arc<AtomicBool>), String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel::<Result<AudioPcm, String>>(256);
    let key = address_key(host);
    let hostname = key.split(':').next().unwrap_or(&key).to_string();
    let stop_bg = stop.clone();

    thread::Builder::new()
        .name(format!("jetkvm-ssh-audio-{hostname}"))
        .spawn(move || {
            if let Err(e) = run_ssh_audio(&hostname, &tx, &stop_bg) {
                if !stop_bg.load(Ordering::Relaxed) {
                    let _ = tx.send(Err(e));
                }
            }
        })
        .map_err(|e| format!("spawn jetkvm ssh audio thread: {e}"))?;

    Ok((rx, stop))
}

const REMOTE_CMD: &str = "if [ -x /userdata/bin/jetkvm-alsa-cap ]; then \
    exec /userdata/bin/jetkvm-alsa-cap 86400; \
else \
    exec arecord -q -D hw:0,0 -f S16_LE -r 48000 -c 2 -t raw -; \
fi";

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

fn run_ssh_audio(hostname: &str, tx: &SyncSender<Result<AudioPcm, String>>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let target = if hostname.contains('@') { hostname.to_string() } else { format!("root@{hostname}") };
    let mut child = ssh()
        .args(["-o", "LogLevel=ERROR", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5"])
        // Notice a dead connection, or this waits for sound forever.
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
        // "--": an address is never an option.
        .args(["--", &target, REMOTE_CMD])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh {target}: {e}"))?;

    let mut stdout = child.stdout.take().ok_or("jetkvm ssh audio: no stdout")?;

    // 480 stereo frames = 10 ms @ 48 kHz = 1920 bytes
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
                        "JetKVM SSH ALSA audio stream closed".into()
                    } else {
                        format!("JetKVM SSH ALSA audio: {why}")
                    });
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("JetKVM SSH ALSA read: {e}"));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_audio_toggle_roundtrip() {
        set_ssh_audio("jetkvm://192.0.2.88", true);
        assert!(ssh_audio("192.0.2.88"));
        set_ssh_audio("192.0.2.88", false);
        assert!(!ssh_audio("192.0.2.88"));
    }
}
