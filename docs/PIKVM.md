# PiKVM

A PiKVM (v3 / v4 / DIY with TC358743 or CSI HDMI bridge) can be a MiSTer's video, USB keyboard/mouse, and HDMI audio source — directly or through `misterkvms-capture`.

A PiKVM is a capture device with the id `pikvm://<address>` (`capture/src/pikvm.rs`), or `pikvm-ssh://<address>` to force bit-exact SSH ALSA audio, and its USB keyboard/mouse is a session input (`MisterSession::with_pikvm`). Video and HID share one connection (`kvms_pikvm::shared`). Unlike single-session KVMs, PiKVM supports multiple concurrent viewers without kicking active sessions.

## Usage

- **Capture server:** in the setup page (`misterkvms-capture`), PiKVMs on the LAN are discovered automatically (or click **Add PiKVM** and enter its address). Or from the command line:
  ```bash
  PIKVM_USER=admin PIKVM_PASSWORD=... misterkvms-capture add MiSTer-PiKVM \
      --video pikvm://192.168.1.27 --audio auto --mister 192.168.1.50
  ```
  The server streams 1080p60 video + HDMI audio to every app (macOS, iOS, Android, Windows, Linux).
- **Direct, from the Linux app:** in the host editor, turn on **Use a PiKVM directly** and enter the PiKVM address, username (`admin`), and password (stored in the desktop keyring via `secret-tool`).
- **Mac, Windows, iPhone, Android:** through the capture server. They have nowhere to enter a PiKVM login yet; the Mac and Windows card lists only show PiKVMs that have none.
- **CLI & MCP:**
  - Discover PiKVMs on the LAN: `misterkvms-cli pikvms`
  - Direct probe / screenshot / HID test: `PIKVM_USER=admin PIKVM_PASSWORD=... misterkvms-cli pikvm 192.168.1.27 --save pikvm.png --key down`
  - Passive snapshot (no stream teardown): `misterkvms-cli --local pikvm://192.168.1.27 screenshot out.png --peek`
  - Video + HDMI audio recording with DSP verification stats: `misterkvms-cli --local pikvm://192.168.1.27 record 5s clip.mp4`

## HDMI Audio Modes

PiKVM supports two 48 kHz 16-bit stereo HDMI audio transports (`card:pikvm://<address>`):

1. **Janus WebRTC Opus (`janus`, default):** zero-SSH, cross-platform. Connects to `wss://<host>/janus/ws` (`janus.plugin.ustreamer`) using `str0m` and decodes 48 kHz stereo Opus in pure Rust (`mousiki`). Requires only the PiKVM web username/password.
2. **SSH ALSA LPCM (`ssh`, optional bit-exact):** opt in via `pikvm_audio: "ssh"`, `PIKVM_AUDIO=ssh`, `pikvm-ssh://<address>`, or the capture server / Linux editor toggle. Streams uncompressed 48 kHz `S16_LE` stereo directly from `hw:tc358743,0` over `ssh root@<host>` (requires key-based SSH to PiKVM and no other process holding `hw:tc358743,0`, such as an open PiKVM WebRTC audio tab).

Audio has its own connection: if it drops while the video carries on, it reconnects by itself every few seconds.

## Credentials

`kvms-core` keeps credentials in memory only (`set_pikvm_credentials`):

- **Linux app:** desktop keyring via `secret-tool` (`MiSTerKVMS PiKVM` / `MiSTerKVMS PiKVM User`).
- **Capture server:** `capture.json` (owner-only; the setup page never reads the password back). `misterkvms-capture add` reads `PIKVM_USER` (default `admin`) and `PIKVM_PASSWORD`.
- **CLI:** `pikvm_user`, `pikvm_password`, and `pikvm_audio` in `local.settings.json` (git-ignored), or env vars `PIKVM_USER`, `PIKVM_PASSWORD`, `PIKVM_AUDIO`.

PiKVM ships with a self-signed LAN TLS certificate; `kvms-pikvm` connects over HTTPS/WSS using `rustls` (no OpenSSL C dependency) and accepts whatever certificate the device presents. The connection is encrypted, but nothing proves it's your PiKVM: only use it on a network you trust.

## Recommended MiSTer.ini Settings

PiKVM V4 captures 1080p60 cleanly with standard CEA timing:

```ini
[MiSTer]
video_mode=8
vsync_adjust=0
hdr=0
vrr_mode=0
dvi_mode=0
hdmi_audio_96k=0
hdmi_limited=0
```

For relative mouse support on MiSTer computer cores (ao486, Minimig, MacPlus, Archimedes, etc.), ensure PiKVM's HID mouse is configured in relative mode (`mouse.absolute == false` in `GET /api/hid`).

## Protocol Notes

- **Discovery:** `GET https://<ip>/api/info` returns HTTP `200` (KVMD JSON) or HTTP `401` (`{"ok":false,"result":{"error":"UnauthorizedError",...}}`).
- **Control & USB HID:** `WSS https://<host>/api/ws` keeps `ustreamer` awake and carries low-latency JSON HID events (`key`, `mouse_relative`, `mouse_button`, `mouse_wheel`, `mouse_move`). USB HID usage IDs (page `0x07`) map 1:1 to Web `KeyboardEvent.code` names (`pikvm/src/hid.rs`).
- **Video:** `WSS https://<host>/api/media/ws` (`{"event_type":"start","event":{"type":"video","format":"h264"}}`) delivers binary packets `[1, is_keyframe, <Annex-B H.264...>]` decoded via `openh264` to BGRA on a dedicated thread (`opt-level = 3` even in dev builds).
- **Passive snapshot:** `GET https://<host>/api/streamer/snapshot` returns a single JPEG frame without opening or resetting a stream.
- **Audio:** `WSS https://<host>/janus/ws` (`janus-protocol`) attaches `janus.plugin.ustreamer` and negotiates an audio WebRTC stream decoded with `mousiki`, or optional SSH ALSA reads `hw:tc358743,0`.
