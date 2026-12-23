//! JetKVM and PiKVM credentials in the desktop's Secret Service (GNOME
//! Keyring, KWallet), through `secret-tool` (libsecret; Debian/Ubuntu:
//! `libsecret-tools`). The core never stores them: it gets them in memory
//! before opening a device (docs/JETKVM.md, docs/PIKVM.md).

use std::io::Write;
use std::process::{Command, Stdio};

use kvms_core::profiles::HostProfile;

const SERVICE_JETKVM: &str = "MiSTerKVMS JetKVM";
const SERVICE_JETKVM_TOKEN: &str = "MiSTerKVMS JetKVM Token";
const SERVICE_PIKVM: &str = "MiSTerKVMS PiKVM";
const SERVICE_PIKVM_USER: &str = "MiSTerKVMS PiKVM User";

/// The key a JetKVM is filed under: its address, as the core keys it.
pub fn key(address: &str) -> String {
    let a = address.trim();
    let a = a.strip_prefix("jetkvm://").or_else(|| a.strip_prefix("http://")).unwrap_or(a);
    a.trim_end_matches('/').to_ascii_lowercase()
}

/// The key a PiKVM is filed under: its address without scheme or trailing slash.
pub fn pikvm_key(address: &str) -> String {
    let a = address.trim();
    let a = a
        .strip_prefix("pikvm-ssh://")
        .or_else(|| a.strip_prefix("pikvm://"))
        .or_else(|| a.strip_prefix("https://"))
        .or_else(|| a.strip_prefix("http://"))
        .unwrap_or(a);
    a.trim_end_matches('/').to_ascii_lowercase()
}

fn secret_lookup(service: &str, address: &str) -> String {
    Command::new("secret-tool")
        .args(["lookup", "service", service, "address", address])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim_end_matches('\n').to_string())
        .unwrap_or_default()
}

fn secret_store(service: &str, label: &str, address: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        let _ = Command::new("secret-tool").args(["clear", "service", service, "address", address]).status();
        return Ok(());
    }
    let mut child = Command::new("secret-tool")
        .args(["store", "--label", label, "service", service, "address", address])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "secret-tool isn't installed (Debian/Ubuntu: sudo apt install libsecret-tools)".to_string())?;
    // Secrets go on stdin, never on the command line.
    child.stdin.take().ok_or("secret-tool: no stdin")?.write_all(value.as_bytes()).map_err(|e| e.to_string())?;
    match child.wait() {
        Ok(s) if s.success() => Ok(()),
        _ => Err("the desktop keyring didn't take it (is GNOME Keyring or KWallet running?)".into()),
    }
}

pub fn load(address: &str) -> String {
    secret_lookup(SERVICE_JETKVM, &key(address))
}

/// Save (or, empty, delete) the JetKVM password and hand it to the core.
pub fn save(address: &str, password: &str) -> Result<(), String> {
    let k = key(address);
    kvms_core::controller::set_jetkvm_password(k.clone(), password.to_string());
    secret_store(SERVICE_JETKVM, &format!("MiSTerKVMS: JetKVM {k}"), &k, password)
}

pub fn load_jetkvm_token(address: &str) -> String {
    secret_lookup(SERVICE_JETKVM_TOKEN, &key(address))
}

pub fn save_jetkvm_token(address: &str, token: &str) -> Result<(), String> {
    let k = key(address);
    kvms_core::controller::set_jetkvm_token(k.clone(), token.to_string());
    secret_store(SERVICE_JETKVM_TOKEN, &format!("MiSTerKVMS: JetKVM Token {k}"), &k, token)
}

pub fn load_pikvm_user(address: &str) -> String {
    let u = secret_lookup(SERVICE_PIKVM_USER, &pikvm_key(address));
    if u.is_empty() { "admin".into() } else { u }
}

pub fn load_pikvm_password(address: &str) -> String {
    secret_lookup(SERVICE_PIKVM, &pikvm_key(address))
}

pub fn save_pikvm(address: &str, user: &str, password: &str) -> Result<(), String> {
    let k = pikvm_key(address);
    let user = if user.trim().is_empty() { "admin" } else { user.trim() };
    kvms_core::controller::set_pikvm_credentials(k.clone(), user.to_string(), password.to_string());
    let _ = secret_store(SERVICE_PIKVM_USER, &format!("MiSTerKVMS: PiKVM User {k}"), &k, user);
    secret_store(SERVICE_PIKVM, &format!("MiSTerKVMS: PiKVM {k}"), &k, password)
}

/// The JetKVM a host's video comes from directly, if any.
pub fn jetkvm_of(profile: &HostProfile) -> Option<String> {
    profile.jetkvm_address().map(|a| key(&a))
}

/// The PiKVM a host's video comes from directly, if any.
pub fn pikvm_of(profile: &HostProfile) -> Option<String> {
    profile.pikvm_address().map(|a| pikvm_key(&a))
}

/// At start-up and when hosts change: the core gets every JetKVM/PiKVM
/// password, token, and audio preference the hosts need.
pub fn hand_to(profiles: &[HostProfile]) {
    let mut done_jet = std::collections::HashSet::new();
    for p in profiles {
        if let Some(address) = jetkvm_of(p) {
            if done_jet.insert(address.clone()) {
                kvms_core::controller::set_jetkvm_password(address.clone(), load(&address));
                kvms_core::controller::set_jetkvm_token(address.clone(), load_jetkvm_token(&address));
            }
            kvms_core::controller::set_jetkvm_ssh_audio(address, p.local_audio.starts_with("card:jetkvm://"));
        }
    }
    let mut done_pi = std::collections::HashSet::new();
    for p in profiles {
        if let Some(address) = pikvm_of(p) {
            if done_pi.insert(address.clone()) {
                kvms_core::controller::set_pikvm_credentials(
                    address.clone(),
                    load_pikvm_user(&address),
                    load_pikvm_password(&address),
                );
            }
            let mode = if p.local_video.starts_with("pikvm-ssh://") { "ssh" } else { "janus" };
            kvms_core::controller::set_pikvm_audio_mode(address, mode.into());
        }
    }
}
