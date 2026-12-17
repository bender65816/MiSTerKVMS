//! Where to find the MiSTer and its video: `local.settings.json` (searched
//! from the current directory upwards, or `--settings`/`KVMS_SETTINGS`),
//! overridden by `--mister` / `--stream` / `--local`.
//!
//! Several MiSTers can be named under `machines`; `--host <name>` picks one
//! (default: `default`). A machine's fields override the top-level ones.
//! Video comes from `stream` (a capture server stream), else `local` (a
//! capture card on this computer), else the stream that shows `mister_host`.
//!
//! ```json
//! { "default": "ss1",
//!   "machines": { "ss1": { "mister_host": "192.168.1.50", "stream": "mkvm://capture-pc/MiSTer-SS1" },
//!                 "pi":  { "mister_host": "192.168.1.51", "local": "UGREEN 25773" },
//!                 "jet": { "mister_host": "192.168.1.52", "local": "jetkvm://192.168.1.60" } } }
//! ```
//!
//! With `local` a JetKVM (`jetkvm://<address>`), keyboard and mouse go
//! through its USB unless `input` is "mrext"; its password, if it has one,
//! is `jetkvm_password` (or `JETKVM_PASSWORD`). This file is git-ignored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Per-machine values; anything left out comes from the top level.
#[derive(serde::Deserialize, Default, Clone)]
#[serde(default)]
pub struct Machine {
    pub mister_host: Option<String>,
    pub mister_port: Option<u16>,
    pub stream: Option<String>,
    pub local: Option<String>,
    pub local_audio: Option<String>,
    pub ssh_user: Option<String>,
    pub core_dest: Option<String>,
    pub type_delay_ms: Option<u64>,
    pub type_hold_ms: Option<u64>,
    pub input: Option<String>,
    pub jetkvm_password: Option<String>,
    pub jetkvm_token: Option<String>,
    pub jetkvm_ssh_audio: Option<bool>,
    pub pikvm_user: Option<String>,
    pub pikvm_password: Option<String>,
    pub pikvm_audio: Option<String>,
}

#[derive(serde::Deserialize, Default, Clone)]
#[serde(default)]
pub struct Settings {
    pub mister_host: String,
    pub mister_port: Option<u16>,
    /// Capture server stream, `mkvm://host/stream`.
    pub stream: String,
    /// Capture card on this computer (id or name).
    pub local: String,
    /// Its audio (id or name); empty: the card's own.
    pub local_audio: String,
    pub ssh_user: Option<String>,
    /// Where `load-core` copies cores on the MiSTer.
    pub core_dest: Option<String>,
    /// Typing speed for `type` (ms between keys / how long each is held).
    pub type_delay_ms: Option<u64>,
    pub type_hold_ms: Option<u64>,
    /// "auto" (default: KVM's USB when `local` is JetKVM/PiKVM), "mrext", "jetkvm", or "pikvm".
    pub input: Option<String>,
    /// The JetKVM's password, if it has one.
    pub jetkvm_password: Option<String>,
    /// Optional JetKVM v2 HTTP API Bearer token (overrides WebRTC for one-shot HID/peek).
    pub jetkvm_token: Option<String>,
    /// Enable optional JetKVM v2 SSH ALSA HDMI audio.
    pub jetkvm_ssh_audio: Option<bool>,
    /// PiKVM HTTP Basic username (default: "admin").
    pub pikvm_user: Option<String>,
    /// PiKVM HTTP Basic password.
    pub pikvm_password: Option<String>,
    /// PiKVM HDMI audio mode: "janus" (default, WebRTC Opus) or "ssh" (ALSA LPCM).
    pub pikvm_audio: Option<String>,
    /// Named MiSTers, chosen with `--host`.
    pub machines: BTreeMap<String, Machine>,
    /// Machine used when `--host` isn't given.
    pub default: Option<String>,
    #[serde(skip)]
    pub file: Option<PathBuf>,
    /// Which machine was applied, if any.
    #[serde(skip)]
    pub machine: Option<String>,
}

impl Settings {
    pub fn load(explicit: Option<&Path>) -> Result<Self, String> {
        let path = explicit
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("KVMS_SETTINGS").map(PathBuf::from))
            .or_else(find_upwards);
        let Some(path) = path else { return Ok(Settings::default()) };
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut s: Settings = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        s.file = Some(path);
        Ok(s)
    }

    /// Apply a named machine (`--host`), or the default one.
    pub fn select(&mut self, host: Option<&str>) -> Result<(), String> {
        let Some(name) = host.map(str::to_string).or_else(|| self.default.clone()) else {
            return Ok(());
        };
        let m = self.machines.get(&name).cloned().ok_or_else(|| {
            let known: Vec<&str> = self.machines.keys().map(String::as_str).collect();
            format!("no machine '{name}' in settings (known: {})", known.join(", "))
        })?;
        if let Some(v) = m.mister_host { self.mister_host = v; }
        if let Some(v) = m.stream { self.stream = v; }
        if let Some(v) = m.local { self.local = v; }
        if let Some(v) = m.local_audio { self.local_audio = v; }
        self.mister_port = m.mister_port.or(self.mister_port);
        self.ssh_user = m.ssh_user.or(self.ssh_user.take());
        self.core_dest = m.core_dest.or(self.core_dest.take());
        self.type_delay_ms = m.type_delay_ms.or(self.type_delay_ms);
        self.type_hold_ms = m.type_hold_ms.or(self.type_hold_ms);
        self.input = m.input.or(self.input.take());
        self.jetkvm_password = m.jetkvm_password.or(self.jetkvm_password.take());
        self.jetkvm_token = m.jetkvm_token.or(self.jetkvm_token.take());
        self.jetkvm_ssh_audio = m.jetkvm_ssh_audio.or(self.jetkvm_ssh_audio);
        self.pikvm_user = m.pikvm_user.or(self.pikvm_user.take());
        self.pikvm_password = m.pikvm_password.or(self.pikvm_password.take());
        self.pikvm_audio = m.pikvm_audio.or(self.pikvm_audio.take());
        self.machine = Some(name);
        Ok(())
    }

    pub fn mister(&self) -> Result<String, String> {
        if self.mister_host.is_empty() {
            return Err(missing("mister_host", "--mister"));
        }
        Ok(self.mister_host.clone())
    }

    pub fn port(&self) -> u16 {
        self.mister_port.unwrap_or(8182)
    }

    /// The JetKVM `local` names, if any (`jetkvm://<address>`).
    pub fn jetkvm(&self) -> Option<String> {
        self.local.strip_prefix("jetkvm://").map(|a| a.trim_end_matches('/').to_string()).filter(|a| !a.is_empty())
    }

    /// The JetKVM whose USB gets keyboard and mouse, if any.
    pub fn jetkvm_input(&self) -> Option<String> {
        (!matches!(self.input.as_deref(), Some("mrext" | "pikvm"))).then(|| self.jetkvm()).flatten()
    }

    /// The PiKVM `local` names, if any (`pikvm://<address>` or `pikvm-ssh://<address>`).
    pub fn pikvm(&self) -> Option<String> {
        self.local
            .strip_prefix("pikvm-ssh://")
            .or_else(|| self.local.strip_prefix("pikvm://"))
            .map(|a| a.trim_end_matches('/').to_string())
            .filter(|a| !a.is_empty())
    }

    /// The PiKVM whose USB gets keyboard and mouse, if any.
    pub fn pikvm_input(&self) -> Option<String> {
        (!matches!(self.input.as_deref(), Some("mrext" | "jetkvm"))).then(|| self.pikvm()).flatten()
    }

    /// Hand JetKVM and PiKVM credentials/settings to the core before anything opens them.
    pub fn apply_kvm_credentials(&self) {
        if let Some(address) = self.jetkvm() {
            if let Some(password) = self.jetkvm_password.as_deref() {
                kvms_core::controller::set_jetkvm_password(address.clone(), password.to_string());
            }
            if let Some(token) = self.jetkvm_token.as_deref() {
                kvms_core::controller::set_jetkvm_token(address.clone(), token.to_string());
            }
            if let Some(enabled) = self.jetkvm_ssh_audio {
                kvms_core::controller::set_jetkvm_ssh_audio(address, enabled);
            }
        }
        if let Some(address) = self.pikvm() {
            if let Some(password) = self.pikvm_password.as_deref() {
                let user = self.pikvm_user.as_deref().unwrap_or("admin");
                kvms_core::controller::set_pikvm_credentials(address.clone(), user.to_string(), password.to_string());
            }
            if let Some(mode) = self.pikvm_audio.as_deref() {
                kvms_core::controller::set_pikvm_audio_mode(address, mode.to_string());
            }
        }
    }
}

fn find_upwards() -> Option<PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    loop {
        let candidate = dir.join("local.settings.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        if !dir.pop() {
            return None;
        }
    }
}

pub fn missing(field: &str, flag: &str) -> String {
    format!("no {field}: pass {flag} or set it in local.settings.json (see local.settings.example.json)")
}
