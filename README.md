<p align="center"><img src="installer/deullak-icon.png" width="128" alt="Deullak icon"></p>

<p align="center"><b>English</b> · <a href="README.ko.md">한국어</a></p>

# Deullak (들락)

A lightweight personal remote desktop tool for Windows — drop in on your own PC whenever you like.
*"Deullak" (들락) is Korean for popping in and out.*

- **Connect**: view and control another PC. Video is decoded on the GPU and drawn directly, so latency stays low (about 8–14 ms on home Wi-Fi).
- **Host this PC**: let other devices reach this PC — right away without installing, or installed so it starts with Windows. It can work on the lock screen and on administrator (UAC) prompts too.
- **Browser access**: phones and tablets connect with just a web browser.
- Audio, clipboard (text and file copy/paste), file transfer, multiple monitors, changing the remote resolution, remote cursor shapes.
- Devices connect directly on the same network or a VPN such as Tailscale — or **over the internet through your own relay server**
  (by the host's ID, no router setup; the relay can't see what passes through).

The user interface is in English and Korean. It follows the Windows display language (the browser's language for the web viewer); change it under **Settings → Language** in the main window.

## Install

Download from [Releases](../../releases).

- **`Deullak.exe`** (no install needed): one file that does everything — connect, and host this PC (see below). Just download and run it.
- **`Deullak-Setup-<version>.exe`** (installer): installs `Deullak.exe` to `C:\Program Files\Deullak` and adds "Deullak" to the Start menu.
  To use this PC as a host all the time, choose **Host this PC** during setup — or install hosting later in the main window.
- **`Deullak-Viewer.exe`** (connect only): the same app without the hosting engine — a fallback for PCs where **Smart App Control** blocks `Deullak.exe`.
- **`deullak-relay-linux-x86_64` / `-arm64`, `deullak-relay-install.sh`**: the relay server for your own Linux server (see [Connect over the internet](#connect-over-the-internet-relay-server)).

> The binaries are not code-signed yet, so Smart App Control (on by default on some new Windows 11 PCs) may block
> `Deullak.exe` and the installer — such a PC can't be a host until there is a signed build. Smart App Control judges each
> unsigned file separately: `Deullak-Viewer.exe` sometimes runs there, but it can be blocked too.
> See the [code signing policy](#code-signing-policy) below.

## Usage

### Host this PC (accept connections)

Open Deullak → **Host this PC** tab. There are two ways:

**Host now, without installing** — for a PC you only need for a while (it works from `Deullak.exe` anywhere, e.g. the Downloads folder).
1. Press **Start hosting**. A connection password is made for this session and shown on the tab (**New** or **Set my own** to change it).
2. Use the **address** shown on the tab (e.g. `192.168.0.2:8443`) and that password from your other device.
3. Hosting lasts while the window is open. **Stop hosting** or closing the window ends it.

- By default the host runs with normal rights: it can't see or control the lock screen or administrator (UAC) prompts.
  The first time, Windows Firewall asks whether to allow Deullak — choose **Allow** (a standard account needs an administrator password).
- Tick **Also handle the lock screen and UAC prompts** to approve administrator rights once: a temporary service
  (`DeullakHost`, SYSTEM rights) runs while the window is open, and is removed with its firewall rule when you stop.

**Install hosting** — for your own PC that you always want to reach.
1. Press **Install hosting** (asks for administrator approval) and set the **connection password** (8 characters or more).
2. Use the **address** shown on the tab from your other devices.

The installed host runs as the Windows service `DeullakHost`, which starts with Windows and starts the host engine with SYSTEM rights
in the session currently on screen — so the sign-in screen, the lock screen and UAC prompts are visible and controllable too.
The same tab turns hosting on/off, changes the password, toggles start-with-Windows, restarts the host and shows recent logs
(from an administrator account).

### Connect to another PC

1. Open Deullak → **Connect** tab → **Add host** → address (e.g. `192.168.0.2:8443`) and a name.
2. **Connect** → the first time, confirm the host's certificate (self-signed; its fingerprint is saved and only that certificate is accepted afterwards) and enter the password.
3. The remote screen window opens. After one sign-in you are not asked again for 7 days.

The **Settings** tab holds the remote screen defaults (FPS, quality, codec, audio, system keys, vsync, statistics) and the language.

### Phones and tablets (browser)

Open `https://<host address>:<port>` in a browser. The certificate is self-signed, so accept the warning once (**Advanced → Proceed**).
HTTPS is required for hardware decoding (WebCodecs) and audio.
Touch: tap = click, drag = drag, long press = right click, two fingers = scroll.

### Connect over the internet (relay server)

To reach PCs on other networks without router setup, run your own **relay server** — a small program on an always-on server
(for example a free Oracle Cloud VM or a cheap VPS). Hosts keep an outbound connection to it under their **ID**; a device that
connects by that ID is joined to the host through the relay. Inside, it is the same TLS connection as always (the host's certificate
is checked), so the relay only passes encrypted bytes. Nobody else's relay is built in — each person runs their own.

1. **Server** (Linux): download `deullak-relay-linux-x86_64` (or `-arm64` for ARM servers) and `deullak-relay-install.sh` from Releases, then
   ```sh
   mv deullak-relay-linux-x86_64 deullak-relay
   sudo sh deullak-relay-install.sh <server public IP or name>
   ```
   It installs a systemd service (port 8444) and prints the **connection string** `address:8444#key`.
   Also allow port 8444 (TCP and UDP) in the cloud provider's firewall (e.g. Oracle's security list).
   Or, on a Windows PC with installed hosting that is always on: **Settings → Use this PC as the relay server** (then forward the port on your router).
2. **Each device**: Deullak → **Settings → Connect over the internet** → paste the connection string → **Save** (**Test** checks it).
   The string contains the relay key — only put it on your own devices (you can make a new key at any time).
3. **Host**: the **Host this PC** tab now shows **ID `123 456 789`** (the same ID whether installed or not).
4. **Connect**: **Add host** → enter that ID instead of an address → **Connect**.

Through a relay, latency grows by the round trip to the server. Connecting directly when possible, and browsers over the internet,
are planned next. Without a relay you can still use a VPN such as [Tailscale](https://tailscale.com/) (connect to the host's `100.x.x.x` address).
Don't expose the host port itself to the internet.

## Remote screen window

- **Settings bar**: click **▾ Settings** at the top center. Monitor, FPS, quality, codec, special keys, system keys, mouse (desktop/game), audio, vsync, statistics, full screen, disconnect.
- **Shortcuts** (all with **Ctrl+Alt+Shift** +)

  | Key | Action |
  |---|---|
  | K | System keys: remote ↔ this device (Win, Alt+Tab, Alt+F4, …) |
  | S | Show/hide statistics |
  | F | Full screen |
  | M | Game mouse (locks the mouse and sends relative movement) |
  | V | Vsync (off by default = lowest latency) |
  | C | Switch codec (H.264 → H.265 → AV1) |
  | ↑ / ↓ | Raise/lower quality |
  | 1–9 | Pick a monitor |
  | L | Lock the remote PC |
  | Q | Quit |

- **Clipboard** is synced automatically. Copy files or folders in Explorer (Ctrl+C) and they are sent ahead to the other PC and put on its clipboard → paste in that PC's Explorer (Ctrl+V). Up to 2 GB / 5000 files in total.
- **Codecs**: H.264 is built into Windows. H.265 and AV1 need *HEVC Video Extensions* / *AV1 Video Extension* from the Microsoft Store on the connecting device.
- Ctrl+Alt+Del cannot be sent (a Windows restriction). Use Task Manager from the special keys menu.

## Security

- The connection password is stored only as a scrypt hash. Five wrong passwords within 10 minutes lock out that address. Only one device can be connected at a time.
- Traffic is encrypted with TLS (HTTPS/WSS). The Deullak app pins the host certificate's fingerprint and asks again if it changes.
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

- Release binaries (`Deullak.exe`, `Deullak-Viewer.exe`, the installer and the Linux relay server) are built automatically by GitHub Actions from the source in this repository ([`.github/workflows/release.yml`](.github/workflows/release.yml)).
- Releases are not code-signed yet.
- Team roles:
  - Committers and reviewers: [pripostre1-cloud](https://github.com/pripostre1-cloud)
  - Approvers: [pripostre1-cloud](https://github.com/pripostre1-cloud)

## Building

Requirements: Windows 10/11 x64, [Rust](https://rustup.rs/) (`winget install Rustlang.Rustup`),
and the C++ tools of Visual Studio Build Tools (`winget install Microsoft.VisualStudio.2022.BuildTools`; includes CMake, used to build libopus for audio).

- **`build-rust.bat`** → `dist\Deullak.exe`, `dist\Deullak-Viewer.exe`
  (the build folder is `%LOCALAPPDATA%\RemoteBuild`, because CMake cannot handle non-ASCII paths)
- **`build-installer.bat`** → `dist\Deullak-Setup-<version>.exe` (needs [Inno Setup 6](https://jrsoftware.org/isinfo.php): `winget install JRSoftware.InnoSetup --scope user`)
- To change the icon, replace `installer\deullak-icon.png` (512×512) and run `python installer\make_icon.py`.
- Relay server for Linux (static, no extra tools — Rust's own `rust-lld` links it):
  `rustup target add x86_64-unknown-linux-musl`, then in `rust\` with `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld`:
  `cargo build --release -p relay --bin deullak-relay --target x86_64-unknown-linux-musl` (ARM: `aarch64-unknown-linux-musl`).

## Layout

```
rust/                       Rust workspace
  crates/app/     Deullak.exe (main.rs: main window mainwin.rs, remote screen window, hosting engine modes),
                  Deullak-Viewer.exe (viewer_main.rs: the same without the hosting engine)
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
- **A PC with Smart App Control turned on can't be a host** (with or without installing) until the builds are code-signed:
  it blocks `Deullak.exe` and the installer. `Deullak-Viewer.exe` may run there to connect to other PCs, but it can be blocked too.
- Over the internet, connections always go through the relay server for now (direct connection is planned), and browsers can't
  connect over the internet yet (same network or VPN only).
- The browser viewer's UDP (WebTransport) transport is not supported by the new host yet (it falls back to TCP).
- Hardware encoding: NVIDIA uses NVENC directly; AMD and Intel use their Media Foundation encoders (tested on an AMD integrated GPU).
  Without any hardware encoder (e.g. a virtual machine) the host falls back to Windows' built-in H.264 software encoder, which is slower.

## License

[MIT](LICENSE)
