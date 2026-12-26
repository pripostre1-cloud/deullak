<p align="center"><img src="installer/deullak-icon.png" width="128" alt="Deullak icon"></p>

<p align="center"><b>English</b> · <a href="README.ko.md">한국어</a></p>

Official site: https://deullak-site.vercel.app

# Deullak (들락)

A lightweight personal remote desktop tool for Windows — drop in on your own PC whenever you like.
*"Deullak" (들락) is Korean for popping in and out.*

- **Connect**: view and control another PC. Video is decoded on the GPU and drawn directly, so latency stays low (about 8–14 ms on home Wi-Fi).
- **Host this PC**: let other devices reach this PC — right away without installing, or installed so it starts with Windows. It can work on the lock screen and on administrator (UAC) prompts too.
- **Browser access**: phones and tablets connect with just a web browser — on the same network, over a VPN, or from outside through your own relay server (by address or QR code once enabled on the host). Direct connections can also use UDP (QUIC) transport.
- Audio, clipboard (text and file copy/paste), file transfer, multiple monitors (view all in one window or pick monitors), changing the remote resolution, remote cursor shapes, sending Ctrl+Alt+Del.
- **Wake a sleeping PC**: best for desktops on wired Ethernet. At home, directly; from outside, another PC that is on at home sends the wake-up signal for you ([what you need](docs/manual.md#2-4-waking-a-sleeping-pc)).
- **When no monitor is on**: the viewer and the host both tell you, and the screen appears by itself when you turn one on ([PCs without a monitor](docs/manual.md#a-pc-with-its-monitor-off-or-without-one)).
- Devices connect directly on the same network or a VPN such as Tailscale — or **over the internet through your own relay server**
  (by the host's ID, no router setup; the relay can't see what passes through).

The user interface is in English and Korean. It follows the Windows display language (the browser's language for the web viewer); change it under **Settings → Language** in the main window.

## Install

Download from [Releases](../../releases).

- **`Deullak.exe`** (no install needed): one file that does everything — connect, and host this PC (see below). Just download and run it.
- **`Deullak-Setup-<version>.exe`** (installer): installs `Deullak.exe` to `C:\Program Files\Deullak` and adds "Deullak" to the Start menu.
  To use this PC as a host all the time, choose **Host this PC** during setup — or install hosting later in the main window.
- **`deullak-relay-linux-x86_64` / `-arm64`, `deullak-relay-install.sh`**: the relay server for your own Linux server (see [Option B. Your own relay server](docs/manual.md#option-b-your-own-relay-server) in the user guide).

> The binaries are not code-signed yet, so **Smart App Control** (on by default on some new Windows 11 PCs) may block
> `Deullak.exe` and the installer. It judges each unsigned file separately, so whether a build runs there can change from
> release to release. From such a PC, connect with a **web browser** instead (same network, VPN, or your own relay server).
> See the [code signing policy](#code-signing-policy) below.

**Virtual machines**: 3D acceleration (or GPU passthrough) must be enabled for the main window to open (otherwise it fails with an OpenGL 2.0 error such as `egui_glow requires opengl 2.0+`).
Screen capture may not work with virtual graphics, and without a hardware encoder it falls back to slower CPU encoding.

## Usage

**→ [User guide](docs/manual.md)** — step by step: getting ready, choosing how to connect (at home, or from outside with
Tailscale or your own relay server), phones and tablets, and appendices on security, the remote screen window, the clipboard and files,
and troubleshooting.

In short:

1. **On the PC you want to reach**: Deullak → **Host this PC** tab → **Install (administrator approval)** (or **Start hosting** without installing),
   and set the connection password.
2. **On the other device**: **Connect** tab → **＋ Add computer** → enter the host's address (e.g. `x.x.x.x:8443`), or its ID if you use
   a relay server, in **Address or ID** (**Name** is optional) → **Connect**. The first time, check that the certificate fingerprint matches the one on the host's **Host this PC** tab.
   After the first connection, the computer's other ways to connect (same network, Tailscale, Deullak ID) are added to it automatically; before connecting, you can see live measured round-trip time and the recommended way in the right pane and pick any way there.
3. **Phones and tablets**: open `https://<host address>:8443` in a browser — or from outside through your own relay server, turn on browser access on the host tab and open the address or QR code shown there.

From outside your home network, use [Tailscale](https://tailscale.com/) or your own relay server — see
[Choosing how to connect](docs/manual.md#2-choosing-how-to-connect). Don't open the host's port to the internet.

## Security

- The connection password is stored only as a scrypt hash. Five wrong passwords within 10 minutes lock out that address. Only one device can be connected at a time.
- Traffic is encrypted with TLS (HTTPS/WSS). The Deullak app pins the host certificate's fingerprint and asks again if it changes.
  The host's **Host this PC** tab shows that fingerprint, so it can be compared on the first connection.
- A sign-in is remembered for 7 days. The host keeps only SHA-256 hashes of those sign-in tokens, tied to the current password,
  so they survive host restarts and all end when the password changes.
- Host data (`%ProgramData%\Deullak`: password hash, certificate private key) is readable only by SYSTEM and administrators.
  Hosting without installing keeps its data in `%LOCALAPPDATA%\Deullak\host` (normal rights) or `%ProgramData%\Deullak\portable` (temporary service);
  its password exists only for that session and is not saved.
- Changing host settings (password, port, on/off) requires an administrator account on that PC.
- The installed host and the temporary service run with SYSTEM rights, so **the connection password is as powerful as full control of the PC.**
  Use a long password, and reach it through your relay server or a VPN.
- Relay server: devices prove the relay key with an HMAC challenge (the key itself is never sent); without it the relay drops the
  connection, and repeated wrong keys are locked out. The relay passes the host's TLS through untouched, so it can't read screens,
  input or passwords, and it tells the host the connecting device's real IP (so the login lockout still works per device).

## Privacy

Deullak will not transfer any information to other networked systems unless specifically requested by the user:
it only connects to the hosts you add and to the relay server you set yourself. There is no telemetry, crash reporting or update check.
Logs stay on the PC (`%LOCALAPPDATA%\Deullak\logs`; the host's in `%ProgramData%\Deullak` or `%LOCALAPPDATA%\Deullak\host`).

## Code signing policy

- Release binaries (`Deullak.exe`, the installer and the Linux relay server) are built automatically by GitHub Actions from the source in this repository ([`.github/workflows/release.yml`](.github/workflows/release.yml)).
- Releases are not code-signed yet.
- Team roles:
  - Committers and reviewers: [pripostre1-cloud](https://github.com/pripostre1-cloud)
  - Approvers: [pripostre1-cloud](https://github.com/pripostre1-cloud)

## Building

Requirements: Windows 10/11 x64, [Rust](https://rustup.rs/) (`winget install Rustlang.Rustup`),
and the C++ tools of Visual Studio Build Tools (`winget install Microsoft.VisualStudio.2022.BuildTools`; includes CMake, used to build libopus for audio).

- **`build-rust.bat`** → `dist\Deullak.exe`
  (the build folder is `%LOCALAPPDATA%\RemoteBuild`, because CMake cannot handle non-ASCII paths)
- **`build-installer.bat`** → `dist\Deullak-Setup-<version>.exe` (needs [Inno Setup 6](https://jrsoftware.org/isinfo.php): `winget install JRSoftware.InnoSetup --scope user`)
- To change the icon, replace `installer\deullak-icon.png` (512×512) and run `py -3.15 installer\make_icon.py` (Python 3.15).
- Relay server for Linux (static, no extra tools — Rust's own `rust-lld` links it):
  `rustup target add x86_64-unknown-linux-musl`, then in `rust\` with `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld`:
  `cargo build --release -p relay --bin deullak-relay --target x86_64-unknown-linux-musl` (ARM: `aarch64-unknown-linux-musl`).

## Layout

```
rust/                       Rust workspace
  crates/app/     Deullak.exe (main.rs: main window mainwin.rs, remote screen window, hosting engine modes)
  crates/viewer/  Remote screen window: Media Foundation GPU decoder → Direct3D 11, audio (WASAPI), input, clipboard, settings (store.rs)
  crates/host/    Host engine: DXGI screen capture → NV12 on the GPU → NVENC (or a Media Foundation hardware encoder),
                  WASAPI audio (Opus/PCM), SendInput, HTTPS/WebSocket server, Windows service and control pipe, install
  crates/relay/   Relay server and its handshake (Windows and Linux): bin deullak-relay
relay-server/               install.sh — installs the relay server as a systemd service on a Linux server
web/                        Browser viewer (embedded in the host executable)
installer/                  Installer (deullak.iss), icon
release-notes/              Release page text for each version (program overview, which file to download, what's new)
```

## Limitations

- The host and the remote screen window are Windows only. Any device can connect from a browser.
- **Smart App Control** can block the unsigned `Deullak.exe` and installer until the builds are code-signed, so such a PC may not
  be able to host or run Deullak at all. It can still connect from a web browser (same network, VPN, or your own relay server).
- A direct connection (P2P) doesn't work through some networks (for example some carriers' or companies' NAT); those connections go through the relay server.
  Browser connections through a relay server also always go through the relay (no P2P).
- The browser viewer's UDP (QUIC) transport works only on direct connections (same network or VPN) and in browsers that support WebTransport (such as Chrome and Edge). Connections through a relay server use TCP.
- Hardware encoding: NVIDIA uses NVENC directly; AMD and Intel use their Media Foundation encoders (tested on an AMD integrated GPU).
  Without any hardware encoder (e.g. a virtual machine) the host falls back to Windows' built-in H.264 software encoder, which is slower.

## License

[MIT](LICENSE)
