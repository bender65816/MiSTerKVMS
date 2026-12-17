//! JetKVM v2 HTTP Bearer-token API client (`/api/rpc` and `/api/screenshot`).
//!
//! Unlike WebRTC signaling, the HTTP API is non-disruptive: taking a passive
//! screenshot or sending one-shot HID/status RPC calls never kicks an active
//! browser or `misterkvms-capture` WebRTC viewer (`other-session-connected`).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{address_key, http_base};

/// Video capture state from `getVideoState`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct VideoState {
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub fps: f32,
}

/// Emulated USB device flags from `getUsbDevices` / `setUsbDevices`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbDevices {
    #[serde(default)]
    pub keyboard: bool,
    #[serde(default)]
    pub absolute_mouse: bool,
    #[serde(default)]
    pub relative_mouse: bool,
    #[serde(default)]
    pub mass_storage: bool,
}

fn tokens() -> &'static Mutex<HashMap<String, String>> {
    static T: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Store an in-memory HTTP API Bearer token for the JetKVM at `address`.
/// An empty string removes the stored token (falling back to `JETKVM_TOKEN`).
pub fn set_token(address: &str, token: &str) {
    let mut t = tokens().lock().unwrap();
    let key = address_key(address);
    if token.trim().is_empty() {
        t.remove(&key);
    } else {
        t.insert(key, token.trim().to_string());
    }
}

/// Return the stored HTTP API Bearer token for `address`, or `JETKVM_TOKEN`.
pub fn token(address: &str) -> Option<String> {
    tokens()
        .lock()
        .unwrap()
        .get(&address_key(address))
        .cloned()
        .or_else(|| std::env::var("JETKVM_TOKEN").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

/// Client for JetKVM's HTTP Bearer-token API (`/api/rpc` and `/api/screenshot`).
#[derive(Clone)]
pub struct HttpClient {
    base: String,
    token: String,
}

impl HttpClient {
    pub fn new(host: &str, token: impl Into<String>) -> Self {
        Self { base: http_base(host), token: token.into() }
    }

    /// Build a client if a Bearer token is configured for `address` (via `set_token` or `JETKVM_TOKEN`).
    pub fn for_address(address: &str) -> Option<Self> {
        let tok = token(address)?;
        Some(Self::new(&address_key(address), tok))
    }

    fn agent(&self, timeout: Duration) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build()
            .into()
    }

    /// Call a JSON-RPC method on `POST /api/rpc`.
    /// Automatically retries on JetKVM error `-32005` ("person has priority"
    /// 5-second cooldown when a human recently interacted with the web UI).
    pub fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let url = format!("{}/api/rpc", self.base);
        let auth = format!("Bearer {}", self.token);
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": 1
        });

        for attempt in 0..4 {
            let mut resp = self
                .agent(Duration::from_secs(10))
                .post(&url)
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .send_json(&payload)
                .map_err(|e| format!("JetKVM RPC {method}: {e}"))?;
            let status = resp.status();
            let raw = resp.body_mut().read_to_string().unwrap_or_default();
            let parsed: Result<Value, _> = serde_json::from_str(&raw);

            if let Ok(body) = parsed {
                if let Some(err) = body.get("error").filter(|v| !v.is_null()) {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                    if code == -32005 && attempt < 3 {
                        thread::sleep(Duration::from_millis(1800));
                        continue;
                    }
                    let msg = err.get("message").and_then(Value::as_str).unwrap_or("RPC error");
                    let detail = err.get("data").and_then(Value::as_str).filter(|s| !s.is_empty());
                    return Err(match detail {
                        Some(d) => format!("JetKVM RPC {method} failed [{code}]: {msg} ({d})"),
                        None => format!("JetKVM RPC {method} failed [{code}]: {msg}"),
                    });
                }
                if status == 200 {
                    return Ok(body.get("result").cloned().unwrap_or(Value::Null));
                }
            }
            if status == 401 || status == 403 {
                return Err("JetKVM API token rejected (HTTP 401/403)".into());
            }
            return Err(format!("JetKVM RPC {method}: HTTP {status} {}", raw.trim()));
        }
        Err(format!("JetKVM RPC {method}: timed out waiting for UI cooldown (-32005)"))
    }

    /// Passive JPEG screenshot via `GET /api/screenshot` (optional crop `region: (x, y, w, h)`).
    /// Never disrupts an active WebRTC viewer.
    pub fn screenshot(&self, region: Option<(u32, u32, u32, u32)>) -> Result<Vec<u8>, String> {
        let qs = match region {
            Some((x, y, w, h)) => format!("?region={x},{y},{w},{h}"),
            None => String::new(),
        };
        let url = format!("{}/api/screenshot{qs}", self.base);
        let auth = format!("Bearer {}", self.token);
        let mut resp = self
            .agent(Duration::from_secs(10))
            .get(&url)
            .header("Authorization", &auth)
            .call()
            .map_err(|e| format!("JetKVM screenshot: {e}"))?;
        let status = resp.status();
        if status == 401 || status == 403 {
            return Err("JetKVM API token rejected (HTTP 401/403)".into());
        }
        if status != 200 {
            return Err(format!("JetKVM screenshot: HTTP {status}"));
        }
        resp.body_mut().read_to_vec().map_err(|e| format!("JetKVM screenshot read: {e}"))
    }

    pub fn video_state(&self) -> Result<VideoState, String> {
        let v = self.rpc("getVideoState", json!({}))?;
        serde_json::from_value(v).map_err(|e| format!("parse VideoState: {e}"))
    }

    pub fn usb_devices(&self) -> Result<UsbDevices, String> {
        let v = self.rpc("getUsbDevices", json!({}))?;
        serde_json::from_value(v).map_err(|e| format!("parse UsbDevices: {e}"))
    }

    pub fn usb_emulation_state(&self) -> Result<bool, String> {
        Ok(self.rpc("getUsbEmulationState", json!({}))?.as_bool().unwrap_or(false))
    }

    pub fn jiggler_state(&self) -> Result<bool, String> {
        Ok(self.rpc("getJigglerState", json!({}))?.as_bool().unwrap_or(false))
    }

    pub fn stream_quality_factor(&self) -> Result<f64, String> {
        Ok(self.rpc("getStreamQualityFactor", json!({}))?.as_f64().unwrap_or(1.0))
    }

    pub fn video_sleep_mode(&self) -> Result<i64, String> {
        Ok(self.rpc("getVideoSleepMode", json!({}))?.as_i64().unwrap_or(0))
    }

    pub fn video_codec_preference(&self) -> Result<String, String> {
        Ok(self.rpc("getVideoCodecPreference", json!({}))?.as_str().unwrap_or("").to_string())
    }

    pub fn set_stream_quality_factor(&self, factor: f64) -> Result<(), String> {
        self.rpc("setStreamQualityFactor", json!({ "factor": factor }))?;
        Ok(())
    }

    pub fn set_video_codec_preference(&self, codec: &str) -> Result<(), String> {
        self.rpc("setVideoCodecPreference", json!({ "codec": codec }))?;
        Ok(())
    }

    pub fn set_video_sleep_mode(&self, seconds: i64) -> Result<(), String> {
        self.rpc("setVideoSleepMode", json!({ "duration": seconds }))?;
        Ok(())
    }

    pub fn set_usb_devices(&self, devices: &UsbDevices) -> Result<(), String> {
        self.rpc("setUsbDevices", json!({ "devices": devices }))?;
        Ok(())
    }

    /// Send a full USB HID 6KRO keyboard report via `/api/rpc`.
    pub fn keyboard_report(&self, modifier: u8, keys: &[u8]) -> Result<(), String> {
        self.rpc("keyboardReport", json!({ "modifier": modifier, "keys": keys }))?;
        Ok(())
    }

    /// Send a single USB HID key press or release via `/api/rpc`.
    pub fn keypress_report(&self, key: u8, press: bool) -> Result<(), String> {
        self.rpc("keypressReport", json!({ "key": key, "press": press }))?;
        Ok(())
    }

    /// Send relative mouse movement (auto-chunked into `-127..=127` steps) with `buttons` held.
    pub fn rel_mouse_report(&self, mut dx: i32, mut dy: i32, buttons: u8) -> Result<(), String> {
        if dx == 0 && dy == 0 {
            self.rpc("relMouseReport", json!({ "dx": 0, "dy": 0, "buttons": buttons }))?;
            return Ok(());
        }
        while dx != 0 || dy != 0 {
            let sx = dx.clamp(-127, 127);
            let sy = dy.clamp(-127, 127);
            self.rpc("relMouseReport", json!({ "dx": sx, "dy": sy, "buttons": buttons }))?;
            dx -= sx;
            dy -= sy;
            if dx != 0 || dy != 0 {
                thread::sleep(Duration::from_millis(12));
            }
        }
        Ok(())
    }

    /// Send mouse scroll wheel via `/api/rpc` (positive = up).
    pub fn wheel_report(&self, delta: i8) -> Result<(), String> {
        self.rpc("wheelReport", json!({ "wheelY": delta, "wheelX": 0 }))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_state_deserializes_v2_payload() {
        let v = json!({"ready": true, "error": "", "width": 1920, "height": 1080, "fps": 60.0});
        let st: VideoState = serde_json::from_value(v).unwrap();
        assert!(st.ready);
        assert_eq!(st.width, 1920);
        assert_eq!(st.height, 1080);
        assert!((st.fps - 60.0).abs() < 0.01);
    }

    #[test]
    fn usb_devices_deserializes() {
        let v = json!({"keyboard": true, "absolute_mouse": false, "relative_mouse": true, "mass_storage": false});
        let d: UsbDevices = serde_json::from_value(v).unwrap();
        assert!(d.keyboard && d.relative_mouse && !d.absolute_mouse);
    }

    #[test]
    fn token_store_roundtrip() {
        set_token("jetkvm://192.0.2.99/", "tok-123");
        assert_eq!(token("192.0.2.99").as_deref(), Some("tok-123"));
        set_token("192.0.2.99", "");
        assert_ne!(token("192.0.2.99").as_deref(), Some("tok-123"));
    }
}
