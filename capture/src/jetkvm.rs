//! A JetKVM as a capture device: id `jetkvm://<address>` (e.g.
//! `jetkvm://192.168.1.50`). Its video arrives over WebRTC and is decoded to
//! BGRA by `kvms-jetkvm`, so the capture server and the apps' local source
//! use it like a card. Its password, if it has one, is set beforehand with
//! `set_password` (by the server and the apps, from their settings).
//!
//! JetKVM v2 additionally reports true capture FPS (up to 1080p60), supports
//! the non-disruptive HTTP Bearer-token API (`set_token` / `HttpClient`), and
//! optional HDMI I2S audio over SSH ALSA (`set_ssh_audio`).

use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

pub use kvms_jetkvm::{
    address_key, is_in_use, is_v2_sku, no_picture_help, scan, set_password, set_ssh_audio,
    set_token, shared, ssh_audio, take_back, token, Connection, Found, HttpClient, State,
    UsbDevices, VideoState, IN_USE, POINTER_MAX,
};

use crate::{clock, AudioCapture, AudioChunk, CaptureError, PixelFormat, VideoFormat, VideoFrame};

pub const PREFIX: &str = "jetkvm://";

/// How long to wait for the first picture when opening.
const FIRST_PICTURE: Duration = Duration::from_secs(10);

pub(crate) struct Reader {
    /// Shared with the JetKVM's keyboard and mouse, if a session uses them.
    conn: Arc<Connection>,
    address: String,
    last: u64,
    /// The first picture, read while opening to learn the size.
    first: Option<VideoFrame>,
}

fn to_frame(f: kvms_jetkvm::Frame) -> VideoFrame {
    VideoFrame {
        format: PixelFormat::Bgra,
        width: f.width,
        height: f.height,
        stride: f.width * 4,
        data: f.bgra,
        timestamp: clock::now_100ns(),
    }
}

/// Start standalone JetKVM v2 SSH ALSA HDMI audio capture (48 kHz 16-bit stereo).
pub fn open_audio(address: &str) -> Result<AudioCapture, CaptureError> {
    let key = address_key(address);
    if key.is_empty() {
        return Err(CaptureError::NotFound("jetkvm:// needs an address".into()));
    }
    let (pcm_rx, inner_stop) =
        kvms_jetkvm::start_ssh_audio(&key).map_err(|e| CaptureError::Other(format!("JetKVM {key} audio: {e}")))?;

    let (tx, rx) = mpsc::sync_channel::<Result<AudioChunk, CaptureError>>(256);
    let stop = inner_stop.clone();
    thread::Builder::new()
        .name(format!("jetkvm-audio-bridge-{key}"))
        .spawn(move || {
            for msg in pcm_rx {
                if inner_stop.load(Ordering::Relaxed) {
                    break;
                }
                let out = match msg {
                    Ok(pcm) => {
                        let frames = pcm.samples.len() as i64 / pcm.channels.max(1) as i64;
                        let timestamp = clock::now_100ns() - frames * 10_000_000 / pcm.rate.max(1) as i64;
                        Ok(AudioChunk {
                            channels: pcm.channels,
                            rate: pcm.rate,
                            samples: pcm.samples,
                            timestamp,
                        })
                    }
                    Err(e) => Err(CaptureError::Lost(e)),
                };
                match tx.try_send(out) {
                    Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        inner_stop.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        })
        .map_err(|e| CaptureError::Other(format!("spawn jetkvm audio bridge: {e}")))?;

    Ok(AudioCapture::from_channel(rx, stop, 2, 48000))
}

impl Reader {
    pub(crate) fn open(id: &str, with_audio: bool) -> Result<(Self, VideoFormat, Option<AudioCapture>), CaptureError> {
        let address = id.strip_prefix(PREFIX).unwrap_or(id).trim_end_matches('/');
        if address.is_empty() {
            return Err(CaptureError::NotFound("jetkvm:// needs an address".into()));
        }
        // Its own message (not "capture card not found"): no answer, wrong
        // password, not set up...
        let conn = shared(address).map_err(|e| CaptureError::Other(format!("JetKVM {address}: {e}")))?;
        // The size comes with the first picture. No picture at all: the
        // JetKVM has no HDMI signal, and wait_frame says what to check.
        let first = conn.wait_frame(0, FIRST_PICTURE).map_err(CaptureError::Other)?;
        let number = first.number;
        let first = to_frame(first);
        let fps = conn.video_fps() as f64;
        let format = VideoFormat { pixel: PixelFormat::Bgra, width: first.width, height: first.height, fps };

        let audio = if with_audio {
            open_audio(address).ok()
        } else {
            None
        };

        Ok((Self { conn, address: address.to_string(), last: number, first: Some(first) }, format, audio))
    }

    pub(crate) fn next_frame(&mut self, timeout: Duration) -> Result<Option<VideoFrame>, CaptureError> {
        if let Some(f) = self.first.take() {
            return Ok(Some(f));
        }
        match self.conn.take_frame(self.last, timeout) {
            Ok(Some(f)) => {
                self.last = f.number;
                Ok(Some(to_frame(f)))
            }
            Ok(None) => Ok(None),
            // Its own words (`is_in_use` finds "in use by another viewer").
            Err(why) => Err(CaptureError::Other(format!("JetKVM {}: {why}", self.address))),
        }
    }
}
