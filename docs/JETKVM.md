# JetKVM

A JetKVM can be a MiSTer's video and keyboard/mouse: its HDMI input takes the MiSTer's picture, and its USB cable is a real USB keyboard and mouse to the MiSTer.

A JetKVM is a capture device with the id `jetkvm://<address>` (`capture/src/jetkvm.rs`), and its keyboard and mouse are a session input (`MisterSession::with_jetkvm`), so both ways to use one share the same code. A JetKVM allows one session, so its video and its keyboard and mouse share one connection (`kvms_jetkvm::shared`).

- **Through the capture server:** in the setup page's card list (JetKVMs on the PC's networks are found in about a second; "Add JetKVM" takes one by address), or `misterkvms-capture add <name> --video jetkvm://<address> --audio none --mister <mister>`. The server serves it as a normal stream (up to 1080p60 on JetKVM v2, 1080p30 on JetKVM Mini). Every app works unchanged, including the phones, and several people can watch.
- **Direct, from the apps** (one viewer at a time, on the same network as the JetKVM):
  - Mac and Windows: "A capture card on this Mac/PC, or a JetKVM", then the JetKVM in the card list (or "JetKVM not listed?" with its address).
  - iPhone and Android: "Add a MiSTer" → "JetKVM, directly" lists the JetKVMs found on the network (or type its address); the MiSTer's address is optional. A JetKVM host's settings have its password and the keyboard/mouse choice.
  - Linux: in the host editor, "Use a JetKVM directly".
- **CLI:** `--local jetkvm://<address>` (or `local` in `local.settings.json`); `misterkvms-cli jetkvms` lists the JetKVMs on the network.

**Keyboard and mouse** go through the JetKVM's USB, a real USB keyboard and mouse to the MiSTer, unless the host or stream says "mrext". mrext is then optional: with a MiSTer address it still supplies the running core's name. Held keys stay down (the client sends the keepalive the JetKVM needs every 50 ms; without it a key is let go after 100 ms).

**Passwords** (a JetKVM set up with one). The core never stores secrets; it gets the password in memory (`set_jetkvm_password`) before it opens the JetKVM:

- Mac app: the login Keychain (service "MiSTerKVMS JetKVM", one item per address).
- iPhone app: its Keychain, this device only (not synced or backed up to another device).
- Android app: encrypted with an AES key that stays in the Android Keystore, in the app's private storage (excluded from backups), as its pairing keys are.
- Windows app: Credential Manager ("MiSTerKVMS JetKVM/<address>").
- Linux app: the desktop keyring (GNOME Keyring, KWallet) through `secret-tool` (Debian/Ubuntu: `libsecret-tools`).
- Capture server: in `capture.json` (owner-only on macOS and Linux), set in the setup page, which never gets it back, only whether one is set. `misterkvms-capture add` takes it from `JETKVM_PASSWORD`.
- CLI: `jetkvm_password` in `local.settings.json` (git-ignored), or `JETKVM_PASSWORD`.
- A phone watching through a capture server never sees it: the server has it.

The JetKVM's own login is plain HTTP on the LAN; that's the device (its web page does the same).

**Building:** the decoder (openh264) is C++, so the apps link the C++ runtime: `libc++` on Mac and iPhone (in `apple/Package.swift` and the Xcode projects), and on Android `scripts/build-android.sh` passes `--link-libcxx-shared` so `libc++_shared.so` ships next to `libkvms_core.so`. str0m's DTLS also builds aws-lc (C) on every platform.

**Sound:**
- **JetKVM Mini:** has no HDMI audio capture. Take the MiSTer's analog out to a line-in on the capture PC or this computer and choose that as the host's or stream's audio.
- **JetKVM v2 (optional SSH ALSA):** JetKVM v2 includes HDMI I2S capture (`/dev/snd/pcmC0D0c`, 48 kHz 16-bit stereo `S16_LE`) when Developer Mode SSH is enabled (requires JetKVM v2 kernel I2S capture support). Enable **HDMI audio over SSH ALSA** in the capture server / Linux editor, set `jetkvm_ssh_audio: true` in `local.settings.json`, or set `JETKVM_SSH_AUDIO=1` (with `audio: "card:jetkvm://<address>"`). It streams via `/userdata/bin/jetkvm-alsa-cap` if present on the device, falling back to `arecord -q -D hw:0,0 -f S16_LE -r 48000 -c 2 -t raw -`.

## JetKVM v2 HTTP API Token (Non-Disruptive CLI & `--peek`)

JetKVM v2 exposes an authenticated HTTP API (`POST /api/rpc` and `GET /api/screenshot`, `Authorization: Bearer <token>`). Configure the token via `jetkvm_token` in `local.settings.json`, `JETKVM_TOKEN`, the capture server setup page, or the Linux host editor:

- **Passive screenshots (`--peek`):** `misterkvms-cli screenshot out.png --peek` calls `GET /api/screenshot` without opening a WebRTC session — it never kicks an active browser or `misterkvms-capture` viewer (`other-session-connected` / `4001`).
- **Non-disruptive HID & status:** `misterkvms-cli key`, `type`, `mouse`, and `status` use `/api/rpc` (`keyboardReport`, `relMouseReport`, `getVideoState`, `getUsbDevices`, `getStreamQualityFactor`, `getVideoSleepMode`) automatically when a token is configured, with automatic retry on JetKVM's `-32005` 5-second web-UI cooldown.
- **True 1080p60 FPS & fast first frame:** `kvms-jetkvm` queries `getVideoState` over the `rpc` DataChannel on connect to report real capture FPS (60 fps on v2, 30 fps on Mini) and nudges an immediate PLI keyframe.

## Setting up

1. Connect the MiSTer's HDMI out to the JetKVM's HDMI in, and the JetKVM's USB cable to one of the MiSTer's USB ports.
2. Open the JetKVM's address (shown on its screen) in a browser and finish its setup wizard. Until then it refuses every connection. "No password" is simplest on a home network.
3. Set the MiSTer's video mode (below), then restart the MiSTer.
4. Check: `misterkvms-cli jetkvm <address> --save jetkvm.png --key down` saves a picture and moves the MiSTer menu down one row.

## Troubleshooting

**"No HDMI signal detected" on the JetKVM's page, or "connected but gets no picture" from MiSTerKVMS.** Almost always the MiSTer's video mode. A PC picks a mode the JetKVM supports; MiSTer sends the `video_mode` in `MiSTer.ini` (on the SD card) regardless, so the JetKVM's EDID setting doesn't help.

- **JetKVM Mini:** it only takes **1080p at 30 Hz**, and MiSTer has no numbered mode for that. Use the custom mode (standard 1080p30 timing):

  ```ini
  video_mode=1920,88,44,148,1080,4,5,36,74250,+hsync,+vsync
  vsync_adjust=0
  ```

  Put it under `[MiSTer]` **and** in every core section that sets its own `video_mode` (or `video_mode_ntsc` / `video_mode_pal`), or those cores still send 60 Hz and show nothing. `vsync_adjust=1` or `2` changes the refresh rate to match the core, which the Mini can't follow, so turn it off in those sections too. Motion is less smooth at 30 Hz (every other frame of a 60 Hz core).
- **JetKVM v2:** supports **1080p at 60 Hz** with standard CEA timing:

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

  For MiSTer computer cores (ao486, Minimig, MacPlus, etc.), configure JetKVM USB emulation for relative mouse (`relative_mouse=true`, `absolute_mouse=false`) so cores receive clean relative deltas.
- **Other JetKVMs:** try `video_mode=0` (720p60) to see whether the mode is the problem.
- Still nothing: try the HDMI cable that works with another device (the DE10-Nano's HDMI is weak with long cables), and restart the MiSTer while the JetKVM is already on.

**The picture stops after about 90 seconds, then comes back.** Fixed: the JetKVM closes a signaling connection that sends it nothing for 90 s, and the session with it. The client now sends "ping" every 20 s (as the JetKVM's web page does), and ends its session as soon as the JetKVM closes the connection, so the capture server or app reconnects at once.

**Another viewer took over / "in use by another viewer".** A JetKVM has one session: opening its web page, or another app connecting directly, disconnects the current one (the JetKVM says so: an `other-session-connected` message, then close code 4001). After that, nothing grabs it back on its own: the capture server, an app's reconnects and previews check the JetKVM's `/webrtc/stats` first and wait while another viewer has a session, looking again every 5 s (server) or 2 s (apps), and connect once it's free. To take it anyway: **Take back** on the stream in the setup page, or open the host in an app (opening a host counts as asking for it). **Turn off** on the stream lets go of the JetKVM completely.

**Previews.** The setup page never opens a JetKVM just to show a picture: a running stream shows its own picture, and a JetKVM's card and the stream editor have a **Show picture** button, which only connects if nobody's using the JetKVM. The apps' host-list pictures of capture server streams come from the stream, not the JetKVM; a JetKVM host opened directly keeps the picture from when it was last open.

**Keys repeat or stick.** The client sends one press and one release per key (hidrpc type `0x05`). On the Mini, a full keyboard report with no keys did not release them.

**"JetKVM isn't set up yet" / "JetKVM needs a password" / "wrong password".** Finish the setup wizard; enter its password in the host editor (apps) or the stream editor (setup page).

## Protocol notes

The JetKVM Mini's firmware (0.5.20, github.com/jetkvm/mini) is built on Espressif's WebRTC stack, not the Go/pion code in github.com/jetkvm/kvm, though it speaks the same signaling. Where they differ, `jetkvm/src/lib.rs` follows the device:

- `GET /device/status` (no login): `{isSetup, sku}`; `sku` names the model (`jetkvm-mini-ethernet`), good for finding JetKVMs on the network.
- Login: `POST /auth/login-local {password}` → `authToken` cookie. Not needed in no-password mode.
- Signaling: WebSocket `/webrtc/signaling/client`, which needs an `Origin` header of the device's own address (403 otherwise). Offer `{"type":"offer","data":{"sd": base64(JSON {type, sdp})}}`; answer `{"type":"answer","data": base64(JSON)}`; trickled `new-ice-candidate`.
- The Mini answers with mids `0`, `1`, … whatever the offer said (and leaves out the data channel section unless the offer's mids are numbered that way), so the offer is sent with numbered mids and the answer mapped back. Its answer puts `c=` after the `a=` lines; the client moves it up before parsing.
- Video: H.264 at 1080p30, ~0.5-0.7 Mbit/s on a desktop, decoded with openh264 on its own thread. Unoptimised openh264 (a plain debug build) can't keep up: the socket backs up and you see ~5 fps of ever-older pictures, which looks like frozen video. The workspace builds openh264 and kvms-jetkvm (its BGRA conversion) optimised even in dev for this reason.
- The Mini's firmware is public: github.com/jetkvm/mini (esp_peer under `third_party/esp_peer`). `GET /webrtc/stats` (no login in no-password mode) shows what the device thinks it sends: fps, bitrate target, REMB received, RTP packets sent.
- Input: data channel `hidrpc`, binary, first byte the type: `0x01` handshake (send version 1, it answers), `0x05` key press/release (usage, 0/1), `0x03` absolute pointer (x, y big-endian i32 0..32767, buttons), `0x06` relative mouse (dx, dy, buttons), `0x04` wheel.
- No mDNS service to browse: the device only answers lookups of its own hostname.
- `JETKVM_DEBUG=1` makes the client print the offer, the answer and every message the device sends on the `rpc` channel. `Connection::rpc("getVideoLogStatus")` asks the device for its video diagnostics.
