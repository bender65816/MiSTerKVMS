//! What the host editor offers as sources: capture server streams found on
//! the network (mDNS), and capture cards on this computer.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::Serialize;

/// A stream a capture server announces.
#[derive(Debug, Clone, PartialEq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct FoundStream {
    /// The stream's name, e.g. "MiSTer-SS1".
    pub name: String,
    /// `mkvm://host:port/stream`, what a host profile stores.
    pub address: String,
    /// The MiSTer the stream shows, if the server knows it.
    pub mister: String,
    /// The capture server's computer.
    pub server: String,
}

/// Capture server streams on the network. Blocks up to `wait_ms`; call it
/// off the main thread.
#[uniffi::export]
pub fn find_streams(wait_ms: u32) -> Vec<FoundStream> {
    let Ok(daemon) = ServiceDaemon::new() else { return Vec::new() };
    let Ok(rx) = daemon.browse(mkvm::SERVICE_TYPE) else { return Vec::new() };
    let until = Instant::now() + Duration::from_millis(wait_ms as u64);
    // A server answers on every network adapter it has (VPNs and VMs too):
    // gather each stream's addresses, then pick one this computer can reach.
    let mut seen: Vec<(FoundStream, u16, Vec<Ipv4Addr>)> = Vec::new();
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        let Ok(event) = rx.recv_timeout(left) else { break };
        let ServiceEvent::ServiceResolved(info) = event else { continue };
        let name = info.get_property_val_str("stream").map(str::to_string).unwrap_or_else(|| {
            info.get_fullname().trim_end_matches(mkvm::SERVICE_TYPE).trim_end_matches('.').to_string()
        });
        let server = info.get_property_val_str("server").unwrap_or_default().to_string();
        let ips: Vec<Ipv4Addr> = info.get_addresses_v4().into_iter().copied().collect();
        match seen.iter_mut().find(|(f, _, _)| f.name == name && f.server == server) {
            Some((_, _, known)) => {
                for ip in ips {
                    if !known.contains(&ip) {
                        known.push(ip);
                    }
                }
            }
            None => {
                let stream = FoundStream {
                    name,
                    address: String::new(),
                    mister: info.get_property_val_str("mister").unwrap_or_default().to_string(),
                    server,
                };
                seen.push((stream, info.get_port(), ips));
            }
        }
    }
    let _ = daemon.shutdown();
    let local = local_networks();
    let mut found: Vec<FoundStream> = seen
        .into_iter()
        .filter_map(|(mut f, port, ips)| {
            let ip = best_address(&ips, &local)?;
            f.address = mkvm::StreamAddress { host: ip.to_string(), port, stream: f.name.clone() }.to_string();
            Some(f)
        })
        .collect();
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    found
}

/// One of this computer's IPv4 networks.
struct LocalNet {
    ip: Ipv4Addr,
    mask: Ipv4Addr,
    /// WSL, Hyper-V, Docker, VMware, VirtualBox...: networks that exist on
    /// many machines with the same numbers but don't connect them.
    is_virtual: bool,
}

fn local_networks() -> Vec<LocalNet> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() => {
                Some(LocalNet { ip: v4.ip, mask: v4.netmask, is_virtual: virtual_adapter(&i.name) })
            }
            _ => None,
        })
        .collect()
}

fn virtual_adapter(name: &str) -> bool {
    let n = name.to_lowercase();
    ["vethernet", "wsl", "hyper-v", "docker", "vmware", "vmnet", "virtualbox", "vboxnet", "virbr", "br-", "veth", "utun", "zerotier"]
        .iter()
        .any(|v| n.contains(v))
}

/// Which of a server's addresses to use: the server itself (this computer)
/// over loopback; else one on a real network we share; else a shared
/// virtual network; else a private address; else any.
fn best_address(ips: &[Ipv4Addr], local: &[LocalNet]) -> Option<Ipv4Addr> {
    // Virtual adapters reuse the same addresses on every machine (Docker's
    // 172.17.0.1), so only a real one proves the server is this computer.
    if ips.iter().any(|ip| local.iter().any(|n| !n.is_virtual && n.ip == *ip)) {
        return Some(Ipv4Addr::LOCALHOST);
    }
    let shared = |ip: &Ipv4Addr, want_virtual: bool| {
        local.iter().any(|n| n.is_virtual == want_virtual && u32::from(*ip) & u32::from(n.mask) == u32::from(n.ip) & u32::from(n.mask))
    };
    ips.iter()
        .find(|ip| shared(ip, false))
        .or_else(|| ips.iter().find(|ip| shared(ip, true)))
        .or_else(|| ips.iter().find(|ip| ip.is_private()))
        .or_else(|| ips.first())
        .copied()
}

/// A capture card on this computer, with the audio input that goes with it.
#[derive(Debug, Clone, PartialEq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct CaptureCard {
    pub id: String,
    pub name: String,
    /// The card's own audio input, if one matches by name.
    pub audio: String,
    /// What the card can send, largest and fastest first (empty for a
    /// JetKVM, which sends what it sends). A host keeps its pick's `spec`
    /// in `local_format`.
    pub formats: Vec<CardFormat>,
}

/// One size and rate a card offers, in the pixel format best for it.
#[derive(Debug, Clone, PartialEq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct CardFormat {
    /// What `HostProfile::local_format` stores, e.g. "1920x1080@60.00 mjpeg".
    pub spec: String,
    /// For a picker, e.g. "1920 × 1080 at 60 fps (MJPEG)".
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// A card's formats for a picker: one per size and rate, in its best pixel
/// format (MJPEG first: raw formats run slower over USB), largest and
/// fastest first.
fn card_formats(formats: &[kvms_capture::VideoFormat]) -> Vec<CardFormat> {
    use kvms_capture::PixelFormat;
    let rank = |p: PixelFormat| match p {
        PixelFormat::Mjpeg => 0,
        PixelFormat::Nv12 => 1,
        PixelFormat::Yuy2 => 2,
        PixelFormat::Bgra => 3,
    };
    let mut best: Vec<kvms_capture::VideoFormat> = Vec::new();
    for f in formats {
        match best.iter_mut().find(|b| b.width == f.width && b.height == f.height && (b.fps - f.fps).abs() < 0.01) {
            Some(b) if rank(f.pixel) < rank(b.pixel) => *b = *f,
            Some(_) => {}
            None => best.push(*f),
        }
    }
    best.sort_by(|a, b| (b.width * b.height).cmp(&(a.width * a.height)).then(b.fps.total_cmp(&a.fps)));
    best.into_iter()
        .map(|f| {
            let rate = if (f.fps - f.fps.round()).abs() < 0.01 { format!("{}", f.fps.round() as u32) } else { format!("{:.2}", f.fps) };
            let pixel = match f.pixel {
                PixelFormat::Mjpeg => "MJPEG",
                PixelFormat::Nv12 => "NV12",
                PixelFormat::Yuy2 => "YUY2",
                PixelFormat::Bgra => "RGB",
            };
            CardFormat { spec: f.to_string(), label: format!("{} × {} at {rate} fps ({pixel})", f.width, f.height), width: f.width, height: f.height, fps: f.fps }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct AudioInput {
    pub id: String,
    pub name: String,
}

/// Capture cards on this computer (for "Capture card on this computer"),
/// then JetKVMs on this computer's networks (id `jetkvm://<address>`).
/// Takes about a second for the network scan; call it off the main thread.
#[uniffi::export]
pub fn capture_cards() -> Vec<CaptureCard> {
    let inputs = audio_inputs();
    let names: Vec<String> = inputs.iter().map(|a| a.name.clone()).collect();
    let mut cards: Vec<CaptureCard> = kvms_capture::devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| {
            let audio = kvms_capture::matching_audio(&d.name, &names)
                .and_then(|name| inputs.iter().find(|a| a.name == name).map(|a| a.id.clone()))
                .unwrap_or_default();
            CaptureCard { audio, formats: card_formats(&d.formats), id: d.id, name: d.name }
        })
        .collect();
    let (jetkvms, pikvms) = std::thread::scope(|s| {
        let pikvms = s.spawn(find_pikvms);
        (find_jetkvms(), pikvms.join().unwrap_or_default())
    });
    cards.extend(jetkvms.into_iter().map(|j| CaptureCard { id: j.id, name: j.name, audio: String::new(), formats: Vec::new() }));
    // Only PiKVMs without a login: the pickers that show this list (Mac,
    // Windows) have nowhere to enter one yet. Linux has a PiKVM section.
    cards.extend(pikvms.into_iter().filter(|p| !p.auth_required).map(|p| CaptureCard {
        audio: format!("card:pikvm://{}", p.address),
        id: p.id,
        name: p.name,
        formats: Vec::new(),
    }));
    cards
}

/// A JetKVM on the network.
#[derive(Debug, Clone, PartialEq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct FoundJetKvm {
    /// `jetkvm://<address>`, the device id to use as a host's local video.
    pub id: String,
    pub address: String,
    /// e.g. "JetKVM Mini (192.168.1.50)".
    pub name: String,
    /// False: its setup wizard isn't done, so it refuses connections.
    pub is_setup: bool,
}

/// The /24 around each of this computer's real (not virtual) IPv4 networks.
fn scan_addresses() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for net in local_networks().into_iter().filter(|n| !n.is_virtual) {
        let [a, b, c, own] = net.ip.octets();
        if [a, b, c] == [169, 254, 0] || a == 169 && b == 254 {
            continue;
        }
        out.extend((1..=254u8).filter(|d| *d != own).map(|d| Ipv4Addr::new(a, b, c, d)));
    }
    out.sort();
    out.dedup();
    out
}

/// JetKVMs on this computer's networks (each /24 it's on), about a second.
#[uniffi::export]
pub fn find_jetkvms() -> Vec<FoundJetKvm> {
    kvms_capture::jetkvm::scan(scan_addresses(), std::time::Duration::from_millis(400))
        .into_iter()
        .map(|f| {
            let model = if f.sku.to_ascii_lowercase().contains("mini") {
                "JetKVM Mini"
            } else if kvms_capture::jetkvm::is_v2_sku(&f.sku) {
                "JetKVM v2"
            } else {
                "JetKVM"
            };
            let note = if f.is_setup { "" } else { ", not set up" };
            FoundJetKvm { id: format!("jetkvm://{}", f.address), address: f.address.to_string(), name: format!("{model} ({}{note})", f.address), is_setup: f.is_setup }
        })
        .collect()
}

/// A PiKVM on the network.
#[derive(Debug, Clone, PartialEq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct FoundPiKvm {
    /// `pikvm://<address>`, the device id to use as a host's local video.
    pub id: String,
    pub address: String,
    /// e.g. "PiKVM (192.168.1.27)".
    pub name: String,
    /// True if `/api/info` requires login credentials (the PiKVM default).
    pub auth_required: bool,
}

/// PiKVMs on this computer's networks (each /24 it's on), about a second.
#[uniffi::export]
pub fn find_pikvms() -> Vec<FoundPiKvm> {
    kvms_capture::pikvm::scan(scan_addresses(), std::time::Duration::from_millis(450))
        .into_iter()
        .map(|f| FoundPiKvm {
            id: format!("pikvm://{}", f.address),
            address: f.address.to_string(),
            name: format!("{} ({})", f.model, f.address),
            auth_required: f.auth_required,
        })
        .collect()
}

/// Audio inputs on this computer.
#[uniffi::export]
pub fn audio_inputs() -> Vec<AudioInput> {
    // Card audio keeps its id (it names the card); system inputs go by name,
    // which survives reboots and driver updates better than WASAPI ids.
    kvms_capture::audio_devices()
        .into_iter()
        .map(|a| AudioInput { id: if kvms_capture::is_card_audio(&a.id) { a.id } else { a.name.clone() }, name: a.name })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_formats_one_per_size_and_rate_best_pixel_first() {
        use kvms_capture::{PixelFormat, VideoFormat};
        let f = |pixel, width, height, fps| VideoFormat { pixel, width, height, fps };
        let list = card_formats(&[
            f(PixelFormat::Yuy2, 1920, 1080, 60.0),
            f(PixelFormat::Mjpeg, 1920, 1080, 60.0),
            f(PixelFormat::Mjpeg, 1280, 720, 60.0),
            f(PixelFormat::Nv12, 1920, 1080, 30.0),
        ]);
        let specs: Vec<&str> = list.iter().map(|c| c.spec.as_str()).collect();
        assert_eq!(specs, ["1920x1080@60.00 mjpeg", "1920x1080@30.00 nv12", "1280x720@60.00 mjpeg"]);
        assert_eq!(list[0].label, "1920 × 1080 at 60 fps (MJPEG)");
        assert_eq!(VideoFormat::parse(&list[1].spec), Some(f(PixelFormat::Nv12, 1920, 1080, 30.0)));
    }

    #[test]
    fn picks_a_reachable_address() {
        let net = |ip: [u8; 4], mask: [u8; 4], is_virtual| LocalNet { ip: ip.into(), mask: mask.into(), is_virtual };
        let local = [net([192, 168, 1, 20], [255, 255, 255, 0], false), net([172, 17, 0, 1], [255, 255, 0, 0], true)];
        let docker: Ipv4Addr = [172, 17, 0, 1].into();
        let lan: Ipv4Addr = [192, 168, 1, 7].into();
        let other: Ipv4Addr = [10, 9, 0, 3].into();
        // The LAN beats a Docker network both machines happen to have.
        assert_eq!(best_address(&[docker, other, lan], &local), Some(lan));
        assert_eq!(best_address(&[other], &local), Some(other));
        // This computer's own address: loopback.
        assert_eq!(best_address(&[[192, 168, 1, 20].into()], &local), Some(Ipv4Addr::LOCALHOST));
        assert_eq!(best_address(&[], &local), None);
        assert!(virtual_adapter("vEthernet (WSL (Hyper-V firewall))"));
        assert!(!virtual_adapter("Ethernet 2"));
    }
}
