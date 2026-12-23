//! A PiKVM as a capture device: id `pikvm://<address>` (or
//! `pikvm-ssh://<address>` to force bit-exact SSH ALSA HDMI audio).
//! Video arrives over `/api/media/ws` (H.264 decoded to BGRA by `kvms-pikvm`),
//! and HDMI audio arrives via Janus WebRTC Opus (default, zero-SSH) or
//! optional SSH ALSA LPCM (`hw:tc358743,0`).

use std::sync::Arc;
use std::time::Duration;

pub use kvms_pikvm::{
    address_key, audio_mode, credentials, hid_status, info, no_picture_help, scan, set_audio_mode,
    set_credentials, shared, snapshot, streamer_status, type_text, AudioMode, Connection, Credentials,
    Found, HidStatus, InfoSummary, State, StreamerStatus, POINTER_MAX,
};

use crate::{clock, kvm_audio, AudioCapture, CaptureError, PixelFormat, VideoFormat, VideoFrame};

pub const PREFIX: &str = "pikvm://";
pub const SSH_PREFIX: &str = "pikvm-ssh://";

/// How long to wait for the first picture when opening.
const FIRST_PICTURE: Duration = Duration::from_secs(10);

pub fn is_pikvm_id(id: &str) -> bool {
    id.starts_with(PREFIX) || id.starts_with(SSH_PREFIX)
}

pub(crate) struct Reader {
    conn: Arc<Connection>,
    address: String,
    last: u64,
    first: Option<VideoFrame>,
}

fn to_frame(f: kvms_pikvm::Frame) -> VideoFrame {
    VideoFrame {
        format: PixelFormat::Bgra,
        width: f.width,
        height: f.height,
        stride: f.width * 4,
        data: f.bgra,
        timestamp: clock::now_100ns(),
    }
}

/// Start standalone PiKVM HDMI audio capture (48 kHz 16-bit stereo).
pub fn open_audio(address: &str, mode: Option<AudioMode>) -> Result<AudioCapture, CaptureError> {
    let key = address_key(address);
    if key.is_empty() {
        return Err(CaptureError::NotFound("pikvm:// needs an address".into()));
    }
    let chosen_mode = mode.unwrap_or_else(|| audio_mode(address));
    kvm_audio::open(
        format!("pikvm-audio-bridge-{key}"),
        // The credentials each time: they may have changed.
        move || kvms_pikvm::start_audio(&key, credentials(&key).map(|c| c.auth_header()), chosen_mode),
        |p| (p.channels, p.rate, p.samples),
    )
}

impl Reader {
    pub(crate) fn open(id: &str, with_audio: bool) -> Result<(Self, VideoFormat, Option<AudioCapture>), CaptureError> {
        let address = address_key(id);
        if address.is_empty() {
            return Err(CaptureError::NotFound("pikvm:// needs an address".into()));
        }
        let conn = shared(&address).map_err(|e| CaptureError::Other(format!("PiKVM {address}: {e}")))?;
        let first = conn.wait_frame(0, FIRST_PICTURE).map_err(CaptureError::Other)?;
        let number = first.number;
        let first = to_frame(first);
        let fps = conn.video_fps() as f64;
        let format = VideoFormat { pixel: PixelFormat::Bgra, width: first.width, height: first.height, fps };

        let audio = if with_audio {
            // Best-effort: if HDMI audio is muted/offline, keep video running.
            open_audio(id, None).ok()
        } else {
            None
        };

        Ok((Self { conn, address, last: number, first: Some(first) }, format, audio))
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
            Err(why) => Err(CaptureError::Other(format!("PiKVM {}: {why}", self.address))),
        }
    }
}
