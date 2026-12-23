//! The setup page: `http://<pc>:5971`. Lists capture cards with live
//! previews, edits streams, shows who's watching. Reachable from the capture
//! PC only unless `allow_lan` is on; changing anything needs the setup
//! password when one is set (docs/CAPTURE-SERVER.md §5.4).

use std::io::{Cursor, Read};
use std::net::{IpAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use kvms_capture::{Output, PixelFormat, VideoCapture};
use kvms_codec::{convert, jpeg, scale, Bgra};
use mkvm::{Message, ViewerId};
use serde_json::json;
use tiny_http::{Header, Method, Request, Response, StatusCode};

use crate::config::{self, Settings, Streams};
use crate::stream::{AudioPacket, Encoded, Subscriber, Want, PREVIEW_IDS};
use crate::{log, service, update, Server};

const PAGE: &str = include_str!("setup.html");
/// Previews are for checking a card works, not for watching: keep them light.
const PREVIEW_MAX: (u32, u32) = (960, 540);

static NEXT_PREVIEW: AtomicU32 = AtomicU32::new(PREVIEW_IDS);

pub fn start(server: Arc<Server>, settings: &Settings) -> Result<(), String> {
    let http = tiny_http::Server::http(("0.0.0.0", settings.setup_port)).map_err(|e| e.to_string())?;
    log(&format!("setup page: http://localhost:{}", settings.setup_port));
    thread::Builder::new()
        .name("setup-http".into())
        .spawn(move || {
            for request in http.incoming_requests() {
                let server = server.clone();
                let _ = thread::Builder::new().name("setup-request".into()).spawn(move || handle(server, request));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn json_response(value: serde_json::Value) -> Response<Cursor<Vec<u8>>> {
    Response::from_data(serde_json::to_vec(&value).unwrap())
        .with_header(header("Content-Type", "application/json"))
        .with_header(header("Cache-Control", "no-store"))
}

fn error(code: u16, message: &str) -> Response<Cursor<Vec<u8>>> {
    json_response(json!({ "error": message })).with_status_code(StatusCode(code))
}

fn is_local(addr: Option<IpAddr>) -> bool {
    match addr {
        Some(IpAddr::V4(a)) => a.is_loopback(),
        Some(IpAddr::V6(a)) => a.is_loopback() || a.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
        None => false,
    }
}

fn handle(server: Arc<Server>, mut request: Request) {
    let settings = server.settings();
    let peer = request.remote_addr().map(|a| a.ip());
    if !settings.allow_lan && !is_local(peer) {
        let body = "This setup page only opens on the capture PC itself.\n\
                    To open it from other computers, open it on the capture PC and turn on \"Open this page from other computers\".";
        let _ = request.respond(Response::from_string(body).with_status_code(StatusCode(403)));
        return;
    }
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let path = path.to_string();
    let query = query.to_string();
    let authorised = settings.password.is_empty()
        || request.headers().iter().any(|h| h.field.equiv("X-Setup-Password") && h.value.as_str() == settings.password);

    let method = request.method().clone();
    let response = match (method, path.as_str()) {
        (Method::Get, "/") => Response::from_string(PAGE).with_header(header("Content-Type", "text/html; charset=utf-8")),
        (Method::Get, "/api/state") => json_response(state(&server)),
        (Method::Get, "/api/devices") => json_response(devices(&server)),
        (Method::Get, "/api/update") => match update::latest() {
            Ok(l) => json_response(json!(l)),
            Err(e) => error(502, &e),
        },
        (Method::Post, "/api/update") => {
            // From any computer that may open the page: an update can only
            // install the project's latest release, checked against GitHub's
            // SHA-256 (unlike stopping or removing the service).
            if !authorised {
                error(403, "wrong password")
            } else {
                match update::apply(server.dir()) {
                    Ok(v) => json_response(json!({ "ok": true, "version": v })),
                    Err(e) => {
                        log(&format!("update: {e}"));
                        error(500, &e)
                    }
                }
            }
        }
        (Method::Get, "/api/service") => json_response(json!({ "service": service::status(), "local": is_local(peer) })),
        (Method::Post, "/api/service") => {
            if !authorised {
                error(403, "wrong password")
            } else if !is_local(peer) {
                error(403, "the background service can only be changed on the capture PC itself")
            } else {
                match read_json::<serde_json::Value>(&mut request) {
                    Ok(v) => match v.get("action").and_then(|a| a.as_str()).and_then(service::Action::parse) {
                        Some(action) => service_action(&server, action, request),
                        None => {
                            let _ = request.respond(error(400, "unknown action"));
                        }
                    },
                    Err(e) => {
                        let _ = request.respond(error(400, &e));
                    }
                }
                return;
            }
        }
        (Method::Post, "/api/password") => {
            if authorised {
                json_response(json!({ "ok": true }))
            } else {
                error(403, "wrong password")
            }
        }
        // A JetKVM stream waiting on another viewer: take the JetKVM now.
        (Method::Post, "/api/take-back") => {
            if !authorised {
                error(403, "wrong password")
            } else {
                match read_json::<serde_json::Value>(&mut request) {
                    Ok(v) => {
                        let name = v["name"].as_str().unwrap_or_default().to_string();
                        match config::load_streams(server.dir()).streams.iter().find(|s| s.name == name).and_then(|s| s.jetkvm()) {
                            Some(address) => {
                                kvms_capture::jetkvm::take_back(&address);
                                crate::log(&format!("stream '{name}': taking the JetKVM back"));
                                json_response(json!({ "ok": true }))
                            }
                            None => error(400, "no JetKVM stream by that name"),
                        }
                    }
                    Err(e) => error(400, &e),
                }
            }
        }
        (Method::Post, "/api/streams") => {
            if !authorised {
                error(403, "wrong password")
            } else {
                match read_json::<Streams>(&mut request) {
                    Ok(streams) => match validate(&streams).and_then(|_| server.save(&keep_passwords(streams, &server)).map_err(|e| e.to_string())) {
                        Ok(()) => json_response(json!({ "ok": true })),
                        Err(e) => error(400, &e),
                    },
                    Err(e) => error(400, &e),
                }
            }
        }
        (Method::Post, "/api/settings") => {
            if !authorised {
                error(403, "wrong password")
            } else {
                match read_json::<serde_json::Value>(&mut request) {
                    Ok(v) if v.get("allowLan").is_some() && !is_local(peer) => error(403, "this can only be changed on the capture PC itself"),
                    Ok(v) => match save_settings(&server, &v) {
                        Ok(()) => json_response(json!({ "ok": true })),
                        Err(e) => error(500, &e),
                    },
                    Err(e) => error(400, &e),
                }
            }
        }
        (Method::Get, "/api/remote") => json_response(remote(&server, is_local(peer))),
        (Method::Post, "/api/remote") => {
            if !authorised {
                error(403, "wrong password")
            } else {
                match read_json::<serde_json::Value>(&mut request) {
                    Ok(v) if v.get("enabled").is_some() && !is_local(peer) => error(403, "this can only be changed on the capture PC itself"),
                    Ok(v) => match save_remote(&server, &v) {
                        Ok(()) => json_response(json!({ "ok": true })),
                        Err(e) => error(500, &e),
                    },
                    Err(e) => error(400, &e),
                }
            }
        }
        (Method::Post, "/api/remote/revoke") => {
            if !authorised {
                error(403, "wrong password")
            } else {
                match read_json::<serde_json::Value>(&mut request) {
                    Ok(v) => match v.get("keyId").and_then(|k| k.as_str()) {
                        Some(id) if server.devices.revoke(id) => json_response(json!({ "ok": true })),
                        _ => error(404, "no such device"),
                    },
                    Err(e) => error(400, &e),
                }
            }
        }
        (Method::Get, "/api/test-mister") => {
            let host = param(&query, "host").unwrap_or_default();
            let port: u16 = param(&query, "port").and_then(|p| p.parse().ok()).unwrap_or(8182);
            json_response(test_mister(&host, port))
        }
        (Method::Get, p) if p.starts_with("/preview/stream/") => {
            let name = percent_decode(&p["/preview/stream/".len()..]);
            match server.stream(&name) {
                Some(stream) => {
                    preview_stream(&server, stream, request);
                    return;
                }
                None => error(404, "no such stream"),
            }
        }
        (Method::Get, "/preview/device") => {
            let id = param(&query, "id").unwrap_or_default();
            if server.streams().iter().any(|s| s.config.video == id) {
                error(409, "this card belongs to a stream: its preview is on the stream")
            } else {
                preview_device(id, request);
                return;
            }
        }
        _ => error(404, "not found"),
    };
    let _ = request.respond(response);
}

/// The page never gets JetKVM/PiKVM passwords or tokens back, so a stream
/// saved without one keeps the one it had (same name, same device) unless it
/// explicitly asks to clear it.
fn keep_passwords(mut streams: Streams, server: &Server) -> Streams {
    let old = config::load_streams(server.dir());
    for s in &mut streams.streams {
        let prev = old.streams.iter().find(|o| o.name == s.name && o.video == s.video);
        if s.clear_jetkvm_password {
            s.jetkvm_password.clear();
        } else if s.jetkvm_password.is_empty() {
            if let Some(o) = prev {
                s.jetkvm_password = o.jetkvm_password.clone();
            }
        }
        s.clear_jetkvm_password = false;

        if s.clear_jetkvm_token {
            s.jetkvm_token.clear();
        } else if s.jetkvm_token.is_empty() {
            if let Some(o) = prev {
                s.jetkvm_token = o.jetkvm_token.clone();
            }
        }
        s.clear_jetkvm_token = false;

        if s.clear_pikvm_password {
            s.pikvm_password.clear();
        } else if s.pikvm_password.is_empty() {
            if let Some(o) = prev {
                s.pikvm_password = o.pikvm_password.clone();
            }
        }
        s.clear_pikvm_password = false;
    }
    streams
}

fn state(server: &Server) -> serde_json::Value {
    let settings = server.settings();
    // Every configured stream, in order; those turned off have no status.
    let running = server.streams();
    let streams: Vec<serde_json::Value> = config::load_streams(server.dir())
        .streams
        .into_iter()
        .filter(|c| !c.name.trim().is_empty())
        .map(|c| {
            let address = format!("mkvm://{}/{}", hostname_for_address(), encode_path(&c.name));
            // The page learns only whether credentials/tokens are set.
            let password_set = !c.jetkvm_password.is_empty();
            let token_set = !c.jetkvm_token.is_empty();
            let pikvm_password_set = !c.pikvm_password.is_empty();
            let mut config = running.iter().find(|s| s.config.name == c.name).map_or(c.clone(), |s| s.config.clone());
            config.jetkvm_password = String::new();
            config.jetkvm_token = String::new();
            config.pikvm_password = String::new();
            let status = running.iter().find(|s| s.config.name == c.name).map(|s| s.status());
            json!({
                "config": config,
                "status": status,
                "address": address,
                "jetkvmPasswordSet": password_set,
                "jetkvmTokenSet": token_set,
                "pikvmPasswordSet": pikvm_password_set,
            })
        })
        .collect();
    json!({
        "server": crate::server_name(),
        "host": hostname_for_address(),
        "port": settings.port,
        "allowLan": settings.allow_lan,
        "passwordSet": !settings.password.is_empty(),
        "testPattern": settings.test_pattern,
        "configDir": server.dir().display().to_string(),
        "streams": streams,
    })
}

fn devices(server: &Server) -> serde_json::Value {
    let video = kvms_capture::devices().unwrap_or_default();
    let audio = kvms_capture::audio_devices();
    let audio_names: Vec<String> = audio.iter().map(|a| a.name.clone()).collect();
    let video: Vec<serde_json::Value> = video
        .iter()
        .map(|d| {
            let mut formats = d.formats.clone();
            formats.sort_by(|a, b| (b.width * b.height, (b.fps * 100.0) as u32).cmp(&(a.width * a.height, (a.fps * 100.0) as u32)));
            json!({
                "id": d.id,
                "name": d.name,
                "formats": formats,
                "best": kvms_capture::best_format(&d.formats),
                "audio": kvms_capture::matching_audio(&d.name, &audio_names),
            })
        })
        .collect();
    // JetKVMs and PiKVMs on this PC's networks (a second's scan), and those
    // streams already use, which may be on another network.
    let mut video = video;
    let saved_streams = config::load_streams(server.dir()).streams;
    let (found_jetkvms, found_pikvms) = std::thread::scope(|s| {
        let pikvms = s.spawn(kvms_core::discover::find_pikvms);
        (kvms_core::discover::find_jetkvms(), pikvms.join().unwrap_or_default())
    });
    let mut jetkvms: Vec<(String, String)> = found_jetkvms.into_iter().map(|j| (j.id, j.name)).collect();
    for s in &saved_streams {
        if s.jetkvm().is_some() && !jetkvms.iter().any(|(id, _)| *id == s.video) {
            jetkvms.push((s.video.clone(), if s.video_name.is_empty() { s.video.clone() } else { s.video_name.clone() }));
        }
    }
    for (id, name) in jetkvms {
        video.push(json!({ "id": id, "name": name, "formats": [], "best": null, "audio": null }));
    }

    let mut pikvms: Vec<(String, String)> = found_pikvms.into_iter().map(|p| (p.id, p.name)).collect();
    for s in &saved_streams {
        if s.pikvm().is_some() && !pikvms.iter().any(|(id, _)| *id == s.video) {
            pikvms.push((s.video.clone(), if s.video_name.is_empty() { s.video.clone() } else { s.video_name.clone() }));
        }
    }
    for (id, name) in pikvms {
        video.push(json!({ "id": id, "name": name, "formats": [], "best": null, "audio": format!("card:{id}") }));
    }
    json!({ "video": video, "audio": audio })
}

fn validate(streams: &Streams) -> Result<(), String> {
    let mut names = std::collections::HashSet::new();
    let mut cards = std::collections::HashSet::new();
    for s in &streams.streams {
        let name = s.name.trim();
        if name.is_empty() {
            return Err("every stream needs a name".into());
        }
        if name.contains('/') {
            return Err(format!("'{name}': names can't contain '/'"));
        }
        if !names.insert(name.to_lowercase()) {
            return Err(format!("two streams are called '{name}'"));
        }
        if s.video.is_empty() {
            return Err(format!("'{name}': choose a capture card"));
        }
        if !cards.insert(s.video.clone()) {
            return Err(format!("'{name}': that capture card is already used by another stream"));
        }
    }
    Ok(())
}

fn save_settings(server: &Server, v: &serde_json::Value) -> Result<(), String> {
    let dir = server.dir();
    if let Some(allow) = v.get("allowLan").and_then(|a| a.as_bool()) {
        config::set_ini_value(dir, "setup", "allow_lan", if allow { "true" } else { "false" }).map_err(|e| e.to_string())?;
    }
    if let Some(on) = v.get("testPattern").and_then(|a| a.as_bool()) {
        config::set_ini_value(dir, "setup", "test_pattern", if on { "true" } else { "false" }).map_err(|e| e.to_string())?;
    }
    if let Some(pw) = v.get("password").and_then(|p| p.as_str()) {
        config::set_ini_value(dir, "setup", "password", pw.trim()).map_err(|e| e.to_string())?;
    }
    let mut settings = server.settings.lock().unwrap();
    let reloaded = config::load_settings(dir);
    // Ports change only on restart.
    *settings = Settings { port: settings.port, setup_port: settings.setup_port, ..reloaded };
    kvms_capture::set_test_pattern(settings.test_pattern);
    log(&format!("setup page: allow_lan {}, password {}", settings.allow_lan, if settings.password.is_empty() { "off" } else { "on" }));
    Ok(())
}

/// Internet access: the setting, this PC's home addresses (for the router's
/// port forward) and the paired devices.
fn remote(server: &Server, local: bool) -> serde_json::Value {
    let settings = server.settings();
    let home: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !virtual_adapter(&i.name))
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if v4.is_private() => Some(v4.to_string()),
            _ => None,
        })
        .collect();
    json!({
        "enabled": settings.remote_enabled,
        "address": settings.remote_address,
        "port": settings.port,
        "homeAddresses": home,
        "devices": server.devices.list(),
        "local": local,
    })
}

/// VM, container and VPN adapters: not where the router forwards to.
fn virtual_adapter(name: &str) -> bool {
    let n = name.to_lowercase();
    ["vethernet", "wsl", "hyper-v", "docker", "vmware", "vmnet", "vmenet", "virtualbox", "vboxnet", "virbr", "bridge", "br-", "veth", "utun", "zerotier", "tailscale"]
        .iter()
        .any(|v| n.contains(v))
}

fn save_remote(server: &Server, v: &serde_json::Value) -> Result<(), String> {
    let dir = server.dir();
    if let Some(on) = v.get("enabled").and_then(|a| a.as_bool()) {
        config::set_ini_value(dir, "remote", "enabled", if on { "true" } else { "false" }).map_err(|e| e.to_string())?;
    }
    if let Some(address) = v.get("address").and_then(|a| a.as_str()) {
        let address = address.trim();
        if address.contains(char::is_whitespace) || address.contains('/') {
            return Err("the address is a host name or IP, and optionally :port (e.g. myhome.duckdns.org:5970)".into());
        }
        config::set_ini_value(dir, "remote", "address", address).map_err(|e| e.to_string())?;
    }
    let mut settings = server.settings.lock().unwrap();
    let reloaded = config::load_settings(dir);
    *settings = Settings { port: settings.port, setup_port: settings.setup_port, ..reloaded };
    log(&format!(
        "setup page: internet access {}, address '{}'",
        if settings.remote_enabled { "on" } else { "off" },
        settings.remote_address
    ));
    Ok(())
}

/// Install, start, stop… the background service. When this window's copy
/// hands over to the service (install, start, restart), it answers and
/// then exits, so the service can take the ports; the page reconnects.
fn service_action(server: &Server, action: service::Action, request: Request) {
    use service::Action::*;
    let handover = !service::running_as_service() && matches!(action, Install | Start | Restart);
    log(&format!("setup page: service {}", action.arg()));
    match service::request(server.dir(), action) {
        Ok(()) => {
            let _ = request.respond(json_response(json!({ "ok": true, "handover": handover })));
            if handover {
                log("handing over to the service: this window closes");
                thread::spawn(|| {
                    thread::sleep(Duration::from_millis(300));
                    std::process::exit(0);
                });
            }
        }
        Err(e) => {
            log(&format!("setup page: service {}: {e}", action.arg()));
            let _ = request.respond(error(500, &e));
        }
    }
}

fn read_json<T: for<'de> serde::Deserialize<'de>>(request: &mut Request) -> Result<T, String> {
    let mut body = Vec::new();
    request.as_reader().take(1 << 20).read_to_end(&mut body).map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

fn param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let s = s.replace('+', " ");
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(b) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode_path(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn hostname_for_address() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .map(|h| h.trim().to_lowercase())
        .unwrap_or_else(|_| "localhost".into())
}

/// Can we reach mrext Remote there? (Just the TCP connect: quick and
/// enough to catch a wrong address.)
fn test_mister(host: &str, port: u16) -> serde_json::Value {
    use std::net::ToSocketAddrs;
    let host = host.trim();
    if host.is_empty() {
        return json!({ "ok": false, "error": "enter the MiSTer's address" });
    }
    let addr = match (host, port).to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(a)) => a,
        _ => return json!({ "ok": false, "error": format!("can't find '{host}'") }),
    };
    match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(_) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": format!("no mrext Remote at {addr}: {e}") }),
    }
}

/// A setup-page preview of a running stream, as a viewer that only wants
/// small pictures.
struct Preview {
    id: ViewerId,
    latest: Mutex<Option<Arc<Encoded>>>,
    wake: Condvar,
    closed: AtomicBool,
}

impl Subscriber for Preview {
    fn id(&self) -> ViewerId {
        self.id
    }
    fn name(&self) -> String {
        "setup page".into()
    }
    fn want(&self) -> Want {
        Want { video: true, audio: false, max_width: Some(PREVIEW_MAX.0), max_height: Some(PREVIEW_MAX.1), ..Default::default() }
    }
    fn video(&self, frame: Arc<Encoded>) {
        *self.latest.lock().unwrap() = Some(frame);
        self.wake.notify_all();
    }
    fn audio(&self, _: Arc<AudioPacket>) {}
    fn message(&self, _: Message) {}
    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.wake.notify_all();
    }
}

const BOUNDARY: &str = "mkvmframe";

fn multipart_part(jpeg: &[u8]) -> Vec<u8> {
    let mut part = format!("--{BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len()).into_bytes();
    part.extend_from_slice(jpeg);
    part.extend_from_slice(b"\r\n");
    part
}

/// A `Read` that yields multipart parts as `next` produces them, and ends
/// when it returns None.
struct PartReader<F: FnMut() -> Option<Vec<u8>>> {
    next: F,
    buf: Vec<u8>,
    pos: usize,
}

impl<F: FnMut() -> Option<Vec<u8>>> Read for PartReader<F> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.buf.len() {
            match (self.next)() {
                Some(part) => {
                    self.buf = part;
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn mjpeg_response<R: Read>(reader: R) -> Response<R> {
    Response::new(
        StatusCode(200),
        vec![
            header("Content-Type", &format!("multipart/x-mixed-replace; boundary={BOUNDARY}")),
            header("Cache-Control", "no-store"),
        ],
        reader,
        None,
        None,
    )
}

fn preview_stream(_server: &Server, stream: Arc<crate::stream::Stream>, request: Request) {
    let preview = Arc::new(Preview {
        id: NEXT_PREVIEW.fetch_add(1, Ordering::Relaxed),
        latest: Mutex::new(None),
        wake: Condvar::new(),
        closed: AtomicBool::new(false),
    });
    stream.add(preview.clone());
    let p = preview.clone();
    let reader = PartReader {
        next: move || {
            let mut latest = p.latest.lock().unwrap();
            loop {
                if p.closed.load(Ordering::Relaxed) {
                    return None;
                }
                if let Some(f) = latest.take() {
                    return Some(multipart_part(&f.data));
                }
                latest = p.wake.wait_timeout(latest, Duration::from_secs(1)).unwrap().0;
            }
        },
        buf: Vec::new(),
        pos: 0,
    };
    // Returns when the browser goes away (the write fails).
    let _ = request.respond(mjpeg_response(reader));
    stream.remove(preview.id);
}

/// Preview a card that isn't in a stream: open it just for this page.
fn preview_device(id: String, request: Request) {
    let mut cap = match VideoCapture::open(&id, None, Output::Native) {
        Ok(c) => c,
        Err(e) => {
            let _ = request.respond(error(409, &e.to_string()));
            return;
        }
    };
    // A card held by another app opens fine and fails on the first frame:
    // find out before answering, so the page can say so.
    let mut first = None;
    for _ in 0..6 {
        match cap.next_frame(Duration::from_millis(500)) {
            Ok(Some(f)) => {
                first = Some(f);
                break;
            }
            Ok(None) => {}
            Err(e) => {
                let _ = request.respond(error(409, &e.to_string()));
                return;
            }
        }
    }
    let mut bgra = Bgra::default();
    let mut scaled = Bgra::default();
    let mut idle = 0;
    let reader = PartReader {
        next: move || loop {
            let next = match first.take() {
                Some(f) => Ok(Some(f)),
                None => cap.next_frame(Duration::from_millis(500)),
            };
            match next {
                Ok(Some(f)) => {
                    idle = 0;
                    let target = scale::size_for(f.width, f.height, Some(PREVIEW_MAX.0), Some(PREVIEW_MAX.1));
                    if f.format == PixelFormat::Mjpeg && target == (f.width, f.height) {
                        return Some(multipart_part(&f.data));
                    }
                    let ok = match f.format {
                        PixelFormat::Mjpeg => jpeg::decode(&f.data, &mut bgra).is_ok(),
                        PixelFormat::Nv12 => {
                            convert::nv12_to_bgra(&f.data, f.width, f.height, f.stride, &mut bgra);
                            true
                        }
                        PixelFormat::Yuy2 => {
                            convert::yuy2_to_bgra(&f.data, f.width, f.height, f.stride, &mut bgra);
                            true
                        }
                        PixelFormat::Bgra => {
                            bgra = Bgra { width: f.width, height: f.height, stride: f.stride, data: f.data };
                            true
                        }
                    };
                    if !ok {
                        continue;
                    }
                    scale::scale(&bgra, target.0, target.1, &mut scaled);
                    let mut out = Vec::new();
                    if jpeg::encode(&scaled, 80, &mut out).is_ok() {
                        return Some(multipart_part(&out));
                    }
                }
                Ok(None) => {
                    // No signal for a long while: end; the page retries.
                    idle += 1;
                    if idle > 20 {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        },
        buf: Vec::new(),
        pos: 0,
    };
    let _ = request.respond(mjpeg_response(reader));
}
