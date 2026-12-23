# MiSTerKVMS

A KVM-style desktop app for [MiSTer FPGA](https://github.com/MiSTer-devel/Main_MiSTer/wiki): keyboard and mouse go to MiSTer through [mrext Remote](https://github.com/wizzomafizzo/mrext), and video/audio come from **MiSTerKVMS Capture**, our capture server on the PC with the capture card(s), or from a card plugged into this computer.

Status: 1.0. Keyboard/mouse via mrext, video and audio from capture server streams or a local capture card, scaling/zoom/auto-crop, recording to MP4, screenshots (copied or saved as PNG, with the core and time under the picture), a host list with a picture of each MiSTer and the core it's running, hosts connect for watching and capture keyboard and mouse when you click the picture or press Capture (or as soon as they connect: Settings, or `--auto-capture`), an experimental predictive cursor that hides the capture lag, an iPhone app (TestFlight; see [docs/IPHONE.md](docs/IPHONE.md)) and an Android app (Google Play internal testing; see [docs/ANDROID.md](docs/ANDROID.md)). See [docs/CAPTURE-SERVER.md](docs/CAPTURE-SERVER.md), [docs/PLANNING.md](docs/PLANNING.md), and the Windows/Linux port plans in [docs/PORTING.md](docs/PORTING.md).

## Install

From [Releases](https://github.com/danifunker/MiSTerKVMS/releases):

- **macOS:** open the DMG and drag **MiSTerKVMS** to **Applications**. Universal app (Apple Silicon + Intel), macOS 14 or later.
- **Linux:** unpack `MiSTerKVMS-<version>-linux-x86_64.tar.gz` and run `./install.sh` (adds it to the app menu) or `./misterkvms` in place. Needs GTK 4.14+ and libadwaita 1.5+ (Ubuntu 24.04, Fedora 40 or newer).
- **Windows:** unzip `MiSTerKVMS-<version>-win-x64.zip` anywhere and run **MiSTerKVMS.exe**. 64-bit Windows 10 or 11; nothing else to install for the app itself. It isn't code-signed yet, so SmartScreen may warn the first time (More info → Run anyway).
- **iPhone:** TestFlight for now ([docs/IPHONE.md](docs/IPHONE.md)).
- **Android:** Google Play's internal testing track for now (Android 10 or later; [docs/ANDROID.md](docs/ANDROID.md)). Both phone apps watch and control MiSTers through MiSTerKVMS Capture, at home or, paired, from anywhere.

You also need:

- [mrext Remote](https://github.com/wizzomafizzo/mrext) running on each MiSTer.
- Video, one of:
  - **MiSTerKVMS Capture** (`misterkvms-capture`) on the PC with the capture card(s). It streams each card as `mkvm://<pc>/<stream>`, found on the network automatically. Set it up at `http://<pc>:5971`. On Windows, `MiSTerKVMS-Capture-Setup-<version>-win-x64.exe` installs it as a service that starts with the PC (or the setup page does, from the plain `misterkvms-capture.exe`), and it updates itself from GitHub releases. On Linux (x86_64) it's in the tarball: run `./misterkvms-capture` from a terminal, or `sudo ./misterkvms-capture service install` to run it as a service at boot; on Debian/Ubuntu `sudo apt install ./misterkvms-capture-<version>-linux-amd64.deb` does that too. See [docs/CAPTURE-SERVER.md](docs/CAPTURE-SERVER.md).
  - A capture card plugged into this computer (the Windows and macOS apps; on Linux, the capture server and `misterkvms-cli --local` use it, the app not yet).

No NDI runtime, OBS or DistroAV is needed. Saved hosts from older versions that used NDI become capture hosts: when you open one, the app finds the capture stream that shows the same MiSTer address and saves it.

On first use macOS asks for **Accessibility** (to send ⌘Tab and other system shortcuts to MiSTer) and, if you enable raw mouse input, **Input Monitoring**; a capture card on the Mac itself needs **Camera** and **Microphone**. On Windows, a local card needs camera access for desktop apps turned on in privacy settings. Recording on Windows needs [ffmpeg](https://ffmpeg.org) on the PATH (`winget install ffmpeg`).

## Layout

- `core/`: Rust core, shared by every platform: the `Controller` (hosts, the live session, stats, recording), mrext WebSocket client, keymaps, video sources (capture server streams and local cards), the wgpu renderer, audio, and Windows input capture. Hosts are saved in `profiles.json` in `~/Library/Application Support/MiSTerKVMS` or `%APPDATA%\MiSTerKVMS`.
- `apple/`: macOS shell (SwiftUI + AppKit), using the core through UniFFI bindings.
- `windows/`: Windows shell (WinUI 3, C#/.NET 10), using the core through its small C interface (`core/src/capi.rs`).
- `linux/`: Linux shell (GTK 4 + libadwaita, Rust), calling the core directly. Settings in `~/.config/misterkvms`.
- `uniffi-bindgen/`: generates the Swift bindings.

## Build (macOS)

Requires Rust and Xcode 16+.

```bash
scripts/build-mac.sh --run
```

The app is written to `build/MiSTerKVMS.app`. It's signed with your "Apple Development" certificate so macOS remembers the Accessibility permission between builds. Set `SIGN_IDENTITY=-` for ad-hoc signing.

For a universal build (needs rustup with `aarch64-apple-darwin` and `x86_64-apple-darwin`): `UNIVERSAL=1 scripts/build-mac.sh`. Package a drag-to-install DMG with `scripts/package-dmg.sh build/MiSTerKVMS.dmg`.

## Build (Linux)

Requires Rust and, on Ubuntu/Debian, `sudo apt install build-essential pkg-config libgtk-4-dev libadwaita-1-dev libasound2-dev`.

```bash
scripts/build-linux.sh --run
```

It also writes `build/MiSTerKVMS-<version>-linux-<arch>.tar.gz`.

## Build (Windows)

Requires Rust (MSVC toolchain) and the .NET 10 SDK.

```powershell
scripts\build-windows.ps1 -Run
```

`-Package` publishes a self-contained build and zips it to `build\MiSTerKVMS-<version>-win-x64.zip`. The app logs to `%LOCALAPPDATA%\MiSTerKVMS\MiSTerKVMS.log`.

Core tests: `cargo test -p kvms-core`.

The connection probe in `core/examples` reads your MiSTer address from `local.settings.json` in the repo root. Copy `local.settings.example.json` to start; the real file is git-ignored so your network details stay out of the repo. Arguments on the command line override it. For example, `cargo run -p kvms-core --example probe` connects and prints status without sending any input.

## Using it

- **Capture** starts when a host connects and whenever you click the screen.
- **Release**: press **Right ⌘ + Right ⌥** together and let go (Windows: **Right Win + Right Alt**; Linux: **Right Super + Right Alt**). Keyboards without those keys can pick **Left ⌘/Win/Super + Left ⌥/Alt** or **Left Ctrl + Left Alt** (QEMU-style) in the settings. Switching to another window also releases.
- **F12** opens the MiSTer menu.
- **⌥-click** (Windows: **Alt-click**) sends a middle click (configurable per host).
- Windows never lets an app capture **Ctrl+Alt+Del** or **Win+L**: use **Send Ctrl+Alt+Del** in the toolbar's **…** menu.

## Command-line tool (`misterkvms-cli`)

`misterkvms-cli` (formerly `kvms`, which still works for this release) drives a MiSTer from scripts, for testing and debugging cores: screenshots, recordings, typing, key combos, mouse, and loading a freshly built core. It ships inside the app (on Windows, `misterkvms-cli.exe` next to `MiSTerKVMS.exe`); on macOS, to put it on your PATH:

```bash
sudo ln -sf /Applications/MiSTerKVMS.app/Contents/MacOS/misterkvms-cli /usr/local/bin/misterkvms-cli
```

It reads the MiSTer address and video source from `local.settings.json` (searched from the current folder upwards; or `--settings`, `--mister`, and `--stream mkvm://host/stream` or `--local <card id or name>` with `--local-audio`; `--local test:pattern` works without a card). Every command prints one line of JSON.

| Command | What it does |
|---|---|
| `misterkvms-cli status` | Core/game running, mrext reachable, video source found (stream on the network / card present) |
| `misterkvms-cli screenshot out.png` | Current picture from the capture, borders cropped (`--full` keeps them) |
| `misterkvms-cli screenshot --native out.png` | MiSTer's own screenshot: the core's native resolution, pixel-exact (also saved on the MiSTer) |
| `misterkvms-cli record 10s out.mp4` | Video + audio with the apps' recorder; `.mov`/`.mkv` through ffmpeg directly, `out.wav` for audio only (needs `ffmpeg`) |
| `misterkvms-cli frames 5s dir/` | Every changed frame as PNG (`--all` keeps repeats) |
| `misterkvms-cli type 'LOAD "*",8,1\n'` | Type text (US layout); `--delay` / `--hold` in ms for slow machines |
| `misterkvms-cli key ctrl+alt+del` | Key or combo; `misterkvms-cli key menu` opens the MiSTer menu (F12) |
| `misterkvms-cli mouse move 10 -5` / `misterkvms-cli mouse click right` | Mouse |
| `misterkvms-cli wait-for-change --timeout 30s` | Block until the screen changes; `--until-still 2s` waits until it settles |
| `misterkvms-cli load-core build/MyCore.rbf` | Copy over SSH to `/media/fat/_Development` and load it |
| `misterkvms-cli streams` | List capture server streams on the network |
| `misterkvms-cli stream mkvm://capture-pc/MiSTer-SS1` | Watch a stream like a viewer: fps, size, bandwidth, latency |

A typical test loop: `misterkvms-cli load-core out.rbf && misterkvms-cli wait-for-change --until-still 3s --timeout 60s && misterkvms-cli type 'dir\n' && misterkvms-cli screenshot --native result.png`.

A JetKVM (Mini or v2) or PiKVM (v3/v4) can be a MiSTer's video, USB keyboard/mouse, and HDMI audio source — through the capture server or CLI/MCP, or straight from the apps (a PiKVM: the Linux app only so far; the others watch it through the capture server). See [docs/JETKVM.md](docs/JETKVM.md) and [docs/PIKVM.md](docs/PIKVM.md).

AI agents can drive it too: `misterkvms-cli mcp` is an MCP server with a tool per command (screenshots come back as images); see [docs/MCP.md](docs/MCP.md).

Several MiSTers can be named under `machines` and picked with `--host` (or `-H`); `default` is used when you don't pass one, and `misterkvms-cli machines` lists them:

```json
{
  "default": "ss1",
  "machines": {
    "ss1": { "mister_host": "192.168.1.50", "stream": "mkvm://capture-pc/MiSTer-SS1" },
    "pi":  { "mister_host": "192.168.1.51", "local": "UGREEN 25773" }
  }
}
```

`misterkvms-cli --host pi screenshot shot.png`. A machine's entries override the top-level ones. `stream` is a capture server stream and `local` a card on this computer (`local_audio` picks its audio); with neither, video comes from the capture stream that shows `mister_host`. Other optional settings (top level or per machine): `ssh_user` (default `root`), `core_dest`, `type_delay_ms`, `type_hold_ms`. See `local.settings.example.json`.

## Releases

Every push to `main` builds a universal DMG, a Windows zip and a Linux tarball and publishes a GitHub release (`.github/workflows/release.yml`); a push that only changes `docs/` or `.md` files publishes nothing. The version is MAJOR.MINOR from `Cargo.toml` plus an auto-incremented patch (1.0.0, 1.0.1, …); bump `Cargo.toml` to start a new series. Signing and notarization use these repository secrets when present:

| Secret | What |
|---|---|
| `MACOS_CERT_P12` | Developer ID Application certificate + private key, exported as .p12, base64 |
| `MACOS_CERT_PASSWORD` | Password of that .p12 |
| `APPLE_API_KEY_P8` | App Store Connect API key (.p8), base64 |
| `APPLE_API_KEY_ID` | Its key ID |
| `APPLE_API_ISSUER_ID` | Its issuer ID |
| `APPLE_TEAM_ID` | Apple Team ID; with the API key (Admin role), the iPhone app goes to TestFlight |
| `APPLE_DEV_CERT` | base64 Apple Development certificate (`.cer`) issued from the same CSR as the Developer ID one, so it pairs with `MACOS_CERT_P12`'s key: App Store archives are signed with it instead of a new certificate per run (`scripts/ci-app-store-keychain.sh`) |
| `ANDROID_UPLOAD_KEYSTORE` | The Android app's upload key (PKCS12 `.jks`), base64 |
| `ANDROID_KEYSTORE_PASSWORD` | Its password (the store's and the key's) |
| `ANDROID_KEY_ALIAS` | The key's alias (`upload`) |
| `PLAY_SERVICE_ACCOUNT_JSON` | Google Cloud service account key (JSON) allowed to release this app to Play's testing tracks |

Without them the release is ad-hoc signed and not notarized. The iPhone app isn't in the GitHub release: on pushes to `main` that change it, it's uploaded to TestFlight (setup: [docs/IPHONE.md](docs/IPHONE.md) §6.1); without the secrets CI only checks that it builds. The Mac App Store build (sandboxed, client only, the iPhone app's listing) uploads the same way once the repository variable `MAC_APP_STORE_UPLOAD` is `true`: see [apple/AppStore/README.md](apple/AppStore/README.md). The Android app goes to Google Play's internal testing track the same way once the repository variable `PLAY_UPLOAD` is `true` (setup: [docs/ANDROID.md](docs/ANDROID.md) §4).

## Credits

- **MiSTer-Kun** mascot (in the app icon and the iPhone app's demo): original design by HeWhoisRed, a gift to the MiSTer community; remastered artwork from [baxysquare/mister_kun](https://github.com/baxysquare/mister_kun). See [apple/Icon/CREDITS.md](apple/Icon/CREDITS.md).
- [MiSTer FPGA](https://github.com/MiSTer-devel/Main_MiSTer/wiki) and [mrext](https://github.com/wizzomafizzo/mrext).

## License

MIT.
