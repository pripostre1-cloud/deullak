<p align="center"><img src="../installer/deullak-icon.png" width="96" alt="Deullak icon"></p>

<p align="center"><b>English</b> · <a href="manual.ko.md">한국어</a></p>

# Deullak user guide

Deullak is a remote control program for seeing and using your own computer from somewhere else (Windows).
This guide has two parts: **the basics, to follow in order (chapters 1–3)**, and **appendices to look things up in when you need them (A–D)**.

> [!WARNING]
> **Deullak opens your whole PC to remote control.** Before you start, read the
> **five rules** in [Appendix A. Security and privacy](#appendix-a-security-and-privacy).

## Contents

**The basics** — follow them in order

1. [Getting ready](#1-getting-ready) — get Deullak, turn on hosting on the PC you'll reach
2. [Choosing how to connect](#2-choosing-how-to-connect) — one of two cases
   - [2-1. At home](#2-1-at-home) — the same router, nothing to set up
   - [2-2. Away from home](#2-2-away-from-home) — [Option A. Tailscale](#option-a-tailscale) (recommended) or [Option B. Your own relay server](#option-b-your-own-relay-server)
   - [2-3. The connection list and choosing how to connect](#2-3-the-connection-list-and-choosing-how-to-connect) — a one-line-per-computer list, automatic ways, recommendations
   - [2-4. Waking a sleeping PC](#2-4-waking-a-sleeping-pc) — a desktop on wired Ethernet, at home or from outside through another PC (optional)
3. [Phones and tablets](#3-phones-and-tablets) — with just a browser, no app (optional)

**Appendices** — look things up when you need them

- [**A. Security and privacy (please read)**](#appendix-a-security-and-privacy)
- [B. The remote screen window](#appendix-b-the-remote-screen-window) — settings bar, shortcuts, multiple monitors, PCs without a monitor, quality, statistics
- [C. Clipboard and files](#appendix-c-clipboard-and-files)
- [D. Troubleshooting](#appendix-d-troubleshooting)

---

# The basics

## 1. Getting ready

### Two words first

| Word | Meaning | Example |
|---|---|---|
| **Host** | The PC you **reach** remotely. It sends its screen | The desktop at home |
| **Connecting device** | The device you **see and control** the host from | A laptop you use outside, a phone |

One program (`Deullak.exe`) is both the host and the connecting device.
The interface is in English or Korean, following the Windows display language. To change it, use **Language / 언어** on the **Settings** tab.

### Step 1. Get Deullak

Download the latest version from the [GitHub Releases](https://github.com/pripostre1-cloud/deullak/releases) page.
**Don't use files from anywhere else.**

| File | Use it for |
|---|---|
| `Deullak-Setup-<version>.exe` (installer) | **Your own PC (the host)** that you always want to reach. Adds "Deullak" to the Start menu |
| `Deullak.exe` (no install needed) | **A laptop you only connect from**, or a PC you use for a while. Download and run it |

> [!NOTE]
> Deullak isn't code-signed yet, so **Smart App Control**, which is on in some new Windows 11 PCs, may block it.
> Deullak can't run on such a PC — **connect from a web browser** instead, as in [chapter 3](#3-phones-and-tablets).

### Step 2. Turn on hosting on the host

On the PC you want to reach, open Deullak and go to the **Host this PC** tab. Pick one of two ways.

| | **Install to stay on** | **Right now (without installing)** |
|---|---|---|
| For | **Your own PC** that you always want to reach | A PC you only open for a while (helping family, for example) |
| When the PC starts | Starts by itself | Only while the Deullak window is open |
| Lock screen and administrator (UAC) prompts | Can be controlled remotely | Your choice (see below) |
| Connection password | You set it (8 characters or more) | Made for you, for this session only |

**Install to stay on** (for your own PC)
1. Press **Install (administrator approval)** and choose **Yes** in the Windows prompt.
2. Set the **connection password** (the input is already open in the tab's **Security** group). This password is the key to the whole PC — make it **long** ([Appendix A](#appendix-a-security-and-privacy)).
3. Done. Hosting now starts by itself every time the PC starts.

If you chose **Host this PC** in the installer, step 1 is already done. Open Deullak and just set the connection password on the
**Host this PC** tab (nobody can connect until you do).

**Right now (without installing)**
1. Press **Start hosting**. The connection password appears in large type at the top of the tab (you can change it with ↻ **New** or **Set my own**).
2. If Windows Firewall asks whether to allow it, choose **Allow**.
3. Closing the Deullak window or pressing **Stop hosting** ends it.

> [!TIP]
> Hosting without installing can't see the lock screen or administrator (UAC) prompts by default.
> Turn on **Also handle lock screen & UAC** before starting to approve administrator rights once; everything is removed when you close the window.

> [!NOTE]
> Deullak sends **the screen of a monitor that is on**. If this PC will be used without a monitor, read [A PC with its monitor off or without one](#a-pc-with-its-monitor-off-or-without-one) first.

Next, in [chapter 2](#2-choosing-how-to-connect), you choose **how to connect**.

---

## 2. Choosing how to connect

It depends on **where the connecting device is**.

| The connecting device is… | Read |
|---|---|
| On the **same router** as the host (at home) | [2-1. At home](#2-1-at-home) — nothing to set up |
| **Away from home** (a café, work, mobile data, another home) | [2-2. Away from home](#2-2-away-from-home) — set up one of two options once |

### 2-1. At home

The simplest way, when the host and the connecting device are on **the same router**. There's nothing to set up.

1. On the host's **Host this PC** tab → **Ways to connect**, find the **Same network** address (e.g. `x.x.x.x:8443` — the numbers differ for every PC; there's a copy button next to it).
2. On the connecting device: **Connect** tab → **＋ Add computer** → enter that address in **Address or ID** (**Name** is optional) → save
3. **Connect** → (the first time) confirm the certificate: check that its fingerprint matches the one on the host's **Host this PC** tab, then **Connect** → the connection password

After the first connection, that computer's other ways to connect (such as Tailscale or its Deullak ID) are added automatically ([2-3](#2-3-the-connection-list-and-choosing-how-to-connect)).

> [!NOTE]
> If the host is **on Wi-Fi, such as a laptop**, Windows may treat that Wi-Fi as a **public network**, which blocks connections even at home.
> See [Blocked on the same network](#blocked-on-the-same-network-public-network) in 2-3 for how to fix it.

> [!CAUTION]
> **Don't open port 8443 on your router (port forwarding)** to get in from outside. Anyone on the internet could then try passwords.
> From outside, use the options in [2-2](#2-2-away-from-home).
> (If you still connect directly via router port forwarding and want browser UDP (QUIC) transport, forward **UDP 8443** as well.)

### 2-2. Away from home

Two devices in different places don't know each other's internet address, and routers block connections that start from outside.
So **something has to introduce the two devices**. After that, the picture mostly travels **straight** between them.

There are two options. **If you're not sure, use option A.**

| | **Option A. Tailscale** (recommended) | **Option B. Your own relay server** |
|---|---|---|
| What introduces them | Tailscale (a VPN service, free for personal use) | A relay server you set up yourself |
| Setup | Install an app on both devices and sign in to the same account (a few minutes) | Sign up with a cloud provider, install on a Linux server (once, 30 minutes or more) |
| You connect with | A `100.x.x.x` address | A 9-digit ID |
| Phone browser from outside | Works (Tailscale app on the phone too) | Works (turn on browser access on the host and use that address, see [3-1](#3-1-which-address-to-use)) |
| Restricted networks, such as at work | Usually works (falls back to ordinary HTTPS) | Doesn't work if the server port (8444) is blocked |
| Another company's account | Needed (sign in with a Google, Microsoft or similar account) | Not needed (only your cloud account) |

Both are about as fast. In tests over mobile data, both had a latency of around 30 ms (option A about 30 ms, option B about 34 ms).
On networks where the two devices can't reach each other directly, both go through a relay and get slower (about 90–100 ms in tests).

#### Option A. Tailscale

1. Get Tailscale from [tailscale.com](https://tailscale.com/download) and install it on **both the host and the connecting device**.
2. Sign in on both with **the same account**.
3. On the host's **Host this PC** tab → **Ways to connect**, find the `100.x.x.x:8443` marked **Tailscale (from outside too)** (copy button next to it).
4. On the connecting device: **Connect** tab → **＋ Add computer** → enter that address in **Address or ID** (**Name** is optional) → save → **Connect** → (the first time) confirm the certificate → the connection password

- After the first connection, other ways to reach that computer (such as its local network address or Deullak ID) are added to it automatically ([2-3](#2-3-the-connection-list-and-choosing-how-to-connect)).
- Tailscale has to be **on, on both devices**.
- To get in after the host restarts but before anyone signs in (the sign-in screen), turn on **Run unattended**
  in the host's Tailscale settings.
- Install the Tailscale app on your phone too, with the same account, to use the browser access in [chapter 3](#3-phones-and-tablets) from outside.

#### Option B. Your own relay server

Instead of another company's service like Tailscale, **a relay server you run** introduces the two devices. You connect to the host by its 9-digit ID.

```
 Connecting ──────▶ Relay server ◀────── Host
  device  │     (helps them find each other)   ▲
          └──── then, if possible, directly ───┘
```

- The **relay server** is a small, always-on server program. It helps the host and the connecting device find each other,
  and passes data between them when they can't connect directly.
- Deullak has **no public relay server.** Everyone sets up their own, once (it can be free).
- The relay server **can't see** what passes through (screen, input, passwords) — it only forwards encrypted data.

**Step 1. Set up the relay server (once)**

Install it on **a Linux server that is always on**. For example, a free Oracle Cloud server (Always Free) or a VPS for a few dollars a month.
Pick **a region close to you** if you can. The farther away, the slower connections through the relay.

1. Download two files from [Releases](https://github.com/pripostre1-cloud/deullak/releases) and copy them to the server.
   - `deullak-relay-linux-x86_64` (`deullak-relay-linux-arm64` for an ARM server)
   - `deullak-relay-install.sh`
2. Run on the server (`<server address>` is the server's public IP or domain name):
   ```sh
   mv deullak-relay-linux-x86_64 deullak-relay
   sudo sh deullak-relay-install.sh <server address>
   ```
3. Copy the **connection string** it prints at the end (it looks like `address:8444#key`).
4. In the cloud provider's firewall (e.g. Oracle's security list), open **port 8444 for both TCP and UDP**.

> [!IMPORTANT]
> The part of the connection string after `#` is the **relay key**. Treat it like a password — put it only on your own devices, and don't send it to others by chat or email.

<details>
<summary>No Linux server? Use an always-on Windows PC as the relay server</summary>

On a Windows PC with installed hosting, turn on **Settings → Use this PC as the relay server → Turn on the relay server**, enter the port and
the **Public address** (e.g. your router's DDNS name), then press **Apply** to get the connection string.

This needs **port forwarding** on your router (TCP and UDP 8444 → that PC), and nobody can connect while that PC is off.
It may not work in homes behind two routers (double NAT). That's why a Linux server is recommended.
</details>

**Step 2. Put the connection string on both devices**

Do the same on **both the host and the connecting device**.

1. Deullak → **Settings** tab → **Connect over the internet**
2. Paste the connection string into **Relay server** and press **Save**
3. Press **Test**. "Reached the relay server and the key matches" means it worked

If you can already connect to the host another way (same network or Tailscale), you can put it on the connecting device only and [hand it over to the host remotely](#handing-over-the-relay-server-setting).

**Step 3. Find the host's ID**

The host's **Host this PC** tab shows its **ID** (e.g. `123 456 789`) and **Connected to the relay server**.
The ID never changes for that PC (installed or not, and after reinstalling Deullak).

**Step 4. Connect**

On the connecting device:

1. **Connect** tab → **＋ Add computer**
2. Enter the host's **ID** in **Address or ID** (**Name** is optional, e.g. Home PC), and save
3. **Connect** → the first time, a **certificate** prompt appears → check that the fingerprint matches the host's **Host this PC** tab, then **Connect**
   (see [Appendix A](#appendix-a-security-and-privacy))
4. The host's **connection password** → the remote screen window opens

After the first connection, other ways to reach that computer (such as its local network address or Tailscale) are added to it automatically ([2-3](#2-3-the-connection-list-and-choosing-how-to-connect)).

**Direct connection or relay — chosen for you**

When you connect by ID, Deullak first tries **a path straight between the two devices (a direct connection)**. It skips the relay server, so it's faster.

| | Direct connection | Relay |
|---|---|---|
| The picture travels | Host → connecting device | Host → relay server → connecting device |
| Latency (example over mobile data) | about 34 ms | about 84 ms (via a server in Japan) |
| When | Most of the time | When routers, carriers or company networks block it (automatically after about 3 seconds) |

The remote screen window's statistics (**Ctrl+Alt+Shift+S**) show which path is in use: **direct (P2P)** or **via relay**.
To always use the relay, pick that computer's **Deullak ID · relay** in the **Connect** tab ([2-3](#2-3-the-connection-list-and-choosing-how-to-connect)).

### 2-3. The connection list and choosing how to connect

The left side of the **Connect** tab lists saved computers **one line each**, so even a long list fits at a glance.
Select one and the right side shows its **ways to connect** and the **Connect** button.

```text
My computers 3                     ＋
● Home desktop
  3 min ago · Tailscale
● Office PC
  2 days ago · Deullak ID · direct
● Laptop
  never connected · Same network
```

```text
Home desktop ✎                                   [Edit] 🗑
HOME-PC · Last connected 3 min ago · 12 connections

How to connect                                         ↻
  ○ Same network              x.x.x.x:8443     ● RTT 3 ms (±1)
  ◉ Tailscale  [Recommended]  100.x.x.x:8443   ● RTT 28 ms (±3)
  ○ Deullak ID · direct       ID 123 456 789   ● RTT 34 ms (±3)
  ○ Deullak ID · relay                         ● RTT 84 ms (±5)

  [             Connect via Tailscale             ]
```

- **The list**: each line shows a status dot, the name, when you last connected and the recommended (or chosen) way, with the most recently used computers on top.
  A green dot means you can connect now, orange means something needs a look (such as no response or direct P2P unavailable), and gray means not checked yet.
  With four or more computers, a **Search by name or address** box appears above the list.
  - **Double-click** a line to connect right away using the currently chosen way (or the recommended way). You can also pick with **↑ ↓** and connect with **Enter**.
  - **Right-click** a line for **Connect · Rename · Edit… · Delete…**.
- **Name and adding**: in **＋** (Add computer) above the list, enter **Address or ID** and leave **Name** empty if you like (when empty, Deullak uses the computer's Windows name). You can rename it anytime with **✎** next to its name on the right (**Enter** saves, **Esc** cancels).
- **Five ways to connect**: **Same network** (private address), **Tailscale** (`100.x.x.x`), **Address (internet)** (public address or domain), **Deullak ID · direct** (tries direct first, falls back to the relay), and **Deullak ID · relay** (always through the relay). Select a circle and press the big button below (e.g. **Connect via Tailscale**), or **double-click** a way to connect right away. Hover over a way to see the measured round-trip time (median, margin, and full range) and how often it succeeded or failed.
- **Live round-trip measurement (right pane)**: when you select a computer, Deullak opens one connection per way and sends multiple small probes to measure the **round-trip time** (always shown as median and error margin, e.g. `RTT 34 ms (±3)`) in advance — without signing in or touching active sessions. Because this measures round-trip time, it corresponds to **RTT** in remote screen window statistics ([Appendix B](#appendix-b-the-remote-screen-window)). Statistics **latency** is the time from the host capturing the screen until this device draws it, so it can differ from this value.
  - Re-selecting the same computer within 2 minutes reuses that measurement; switching networks (changes to your local addresses or Tailscale) or pressing **↻ (Measure again)** measures again. Deullak IDs are never polled periodically on a timer.
  - Selection follows **Recommended** until you click one yourself; once you pick, it stays put, and if your **network changes**, the manual choice resets back to the new recommendation.
- **Automatic ways and merging**: after you connect once by any way (address or ID), the host tells Deullak its other ways (same network address, Tailscale address, and ID if registered with a relay server) and they are added to that computer automatically (the host needs the new version too; with an older host, add them in **Edit**).
  - If the host's addresses change or it gets a new way while you're connected (you switch Wi-Fi, turn on Tailscale, or it registers with a relay server), the list is updated right away.
  - If an older version saved the same PC separately for each method, opening the new version **merges entries with the same certificate fingerprint into one** (keeping the most recently used name, which you can rename anytime).
  - When you connect with a newly added address and its certificate matches a computer already in the list, Deullak merges it into that computer without asking about the certificate again (and shows a notice).
- **Availability and Recommended**:
  - Ways that can't be used right now are dimmed and can't be selected, with the reason (**needs a relay server**, **Tailscale is off**, **not on the same network**). Orange **no response** and **direct unavailable (uses relay)** (when Deullak ID · direct couldn't hole-punch) mean you can still pick it, though it falls back or isn't answering directly right now. Orange **another PC answers (different certificate)** means a different PC answers at that address (for example when home and office use the same private address) — pick another way. For orange **may be blocked (public network)**, see [below](#blocked-on-the-same-network-public-network).
  - As long as at least one way works, the ones that don't are folded into one line, such as **2 ways not working right now**. Press that line to open it and see the reasons.
  - **Recommended** looks at live measured round-trip time (including spread) first, using past connection history and response time only when not measured yet. **Deullak ID · relay** can have narrower bandwidth, so it is only recommended when faster direct ways are much slower or unavailable. Notes such as `RTT 28 ms (±3)` or `failed last time` appear next to each way.
- **Edit and remove**: use **Edit** at the top right to manage the name and the list of ways to connect (addresses and IDs — 🗑 removes one, the input and **Add** add one). Ways reported by the host are marked `reported by the host` and may reappear on the next connection even if removed. To remove the computer from the list, press 🗑 (**Remove from the list**) next to **Edit**.

#### Ways that no longer exist are removed automatically

Deullak removes only ways that **no longer exist**. Ways that **just don't work from here right now** are folded, not removed, so your home address isn't lost because the host is asleep, turned off or away from home.
Clean-up only happens when you sign in to the host and it reports its current addresses, and Deullak checks once more that a way really doesn't answer before removing it.

| Way | When it's removed |
|---|---|
| Addresses and IDs reported by the host (including ones you typed, once the host reports the same address) | When the address on the same network changed to another one, or the ID was replaced by a new one. If it simply stopped being reported: after more than 30 days and at least three sign-ins without it |
| Private addresses you typed | When it hasn't worked once for more than 30 days and failed at least three times in that time |
| Tailscale addresses and IDs you typed | Same as private addresses. If it never worked: also when it failed at least three times and the host reports a different Tailscale address or ID |
| Public addresses, domains, computer names | Never |

- The way you're connected through is never removed, and at least one way always stays.
- After a clean-up, the remote screen window briefly shows what was removed. If you still need it, add it again in **Edit**; a way you add again starts with a clean record.

#### Blocked on the same network (public network)

Windows usually makes a newly joined Wi-Fi a **public network**. So that it isn't open in places like cafés, Deullak's firewall rule opens **private networks only**.
If the host treats your home Wi-Fi as public, you can't connect over the same network (Tailscale and the Deullak ID still work).

**Fixing it in Deullak** (either one; the host needs installed hosting, or **Also handle lock screen & UAC** turned on)
- When you connect another way, **You can also connect over the same network** appears at the top of the remote screen window. Press **Allow** and the host changes that one network to private;
  Deullak then checks that it really answers and tells you. Press **Not now** and it won't ask about that network again.
- On the host's **Host this PC** tab → **Ways to connect**, press **Allow** next to the address.

**Changing it yourself in Windows** (on the host, Windows 11)
1. **Settings → Network & internet → Wi-Fi** → the connected network's **properties** (for a cable, **Ethernet**)
2. Under **Network profile type**, choose **Private network**.

> [!WARNING]
> Do this only on a network where you **trust the people and devices on it**, such as your home or office. A private network can also open other features that are limited to private networks,
> such as file and printer sharing, not just Deullak. To go back, choose **Public network** in the same place.

Deullak never changes a network on its own. It doesn't change a company domain network even if you press Allow.

#### Handing over the relay server setting

If this device has your relay server set and the host you're connected to has none, you can put it on the host remotely instead of going there.

1. When you connect to the host, a notice appears once at the top of the remote screen window. Press **Hand over…**. (If you pressed **Not now**, use **Hand over relay** in the **▾ Settings** bar.)
2. Check which PC it goes to and press **Hand over**. Nothing is sent until you press both.
3. Once the host registers with the relay server, its **Deullak ID** appears in the ways to connect. The screen you're viewing isn't interrupted.
   If it was saved but isn't registered yet, the reason is shown and the host keeps trying.

> [!CAUTION]
> The relay server setting is **the key to your relay server**. Hand it over **only to your own PCs**, never to someone else's PC or a shared PC at work.
> If you handed it over by mistake, follow [If you gave the relay key to the wrong PC](#if-you-gave-the-relay-key-to-the-wrong-pc) in Appendix A right away.

- If the host already has a relay server, it isn't overwritten (the item doesn't appear).
- It's only sent over an encrypted connection that matches the saved certificate fingerprint. It can't be sent if you connected with an `http://` address.
- Both devices need the new version, and the browser page doesn't have this feature.
- On the PC that received it, Deullak → **Settings** → **Connect over the internet** shows the address of the relay server it was given. To stop using it, press **Remove from the host** there.

### 2-4. Waking a sleeping PC

> [!NOTE]
> **This feature is meant for desktops on wired Ethernet.** Many recent laptops can't be woken over Wi-Fi while asleep. For a laptop, see [Laptops: turn off only the screen, not the laptop](#laptops-turn-off-only-the-screen-not-the-laptop).

When a PC is asleep or turned off, you can send a Wake-on-LAN signal from the Deullak app on another Windows PC to turn it on.
At home, this device sends the signal itself. **Away from home**, **another PC that is on** at the same home as the sleeping PC sends it for you.
At home too, if there is no answer after about 10 seconds and there is a PC that can send the signal for you, that PC is asked as well.

**When it works**
- It only works from the Windows **Deullak app**. The **browser** page, such as on a phone or tablet, doesn't have this button.
- **The connecting device and the PC to wake both need the new version**, and you must have **connected (signed in) at least once** with this version while the target PC was on before the button appears.
- Install **Host this PC** on the target PC so Deullak answers automatically after it wakes ([chapter 1](#1-getting-ready)).

**To wake it from outside — a PC to send the signal for you**
- One more PC must be on, connected to **the same router** as the PC to wake, and hosting with Deullak.
- That PC also needs the **new version**, and you must have **connected (signed in) to it at least once** with this version from this device.
- This device must be able to reach that PC by its **Deullak ID** or by an **`https` address** with a saved certificate fingerprint (such as its Tailscale address). The fingerprint is saved when you check it on the first connection. To use a Deullak ID, a relay server must be set on this device ([option B](#option-b-your-own-relay-server)).
- Someone viewing that PC's screen **isn't disconnected.**
- If the network you're on uses the **same address range** as your home (for example, both `192.168.1.x`), Deullak can't tell whether you're at home. So this device sends the signal first, and if there is no answer after about 10 seconds, the PC that can send the signal for you is asked too.

**How to use it**
1. On the connecting device's **Connect** tab, select the computer you want to wake.
2. When that computer isn't answering, press **Wake PC** below the Connect button.
   Away from home, the PC that will send the signal is shown below the button (for example, `‘Living room PC’ will send the wake-up signal for you.`). If there are several, they take turns.
   At home, or on a network with the same address range as your home, it says `Sends a wake-up signal over this network.` If a PC that can be asked is saved, `If there is no answer, another PC that is on is asked to send it too.` follows.
3. **Waking up… (up to 60s)** appears while Deullak waits for a response (you can press **Cancel** at any time).
   When another PC sends the signal, the PCs that sent it are named, as in `Signal sent by: this PC, Living room PC`.
4. Once it answers, the status changes to **PC is awake**. The remote screen window doesn't open automatically — press **Connect** above to open it.

If the PC falls asleep while you are viewing it, **Wake PC** also appears in the remote screen window, below the reconnecting message. Press it to send the signal; the screen comes back by itself once the PC is on.

**What to turn on ahead of time on the PC to wake**
Exact names and locations vary by Windows version and motherboard or network adapter manufacturer.
1. **Device Manager — network adapter settings**: right-click the Start button → **Device Manager** → **Network adapters** → right-click your adapter → **Properties**
   - **Power Management** tab: keep **Allow the computer to turn off this device to save power** checked, then check **Allow this device to wake the computer** and **Only allow a magic packet to wake the computer** (restricting to magic packets keeps routine network traffic from waking the PC unexpectedly).
   - **Advanced** tab: set **Wake on Magic Packet** (names vary by driver) to **Enabled** (to wake from shutdown, some drivers also have a separate setting such as **Shutdown Wake-On-LAN**).
2. **BIOS (UEFI) settings**: open BIOS setup when starting the PC, enable network wake options such as **Wake on LAN**, **Power On By PCI-E**, **Resume by PCI-E Device**, or **PME Event Wake**, and disable **ErP** or **EuP** if present.
3. **To also wake a fully shut-down PC — turn off Fast Startup**: Windows' default shutdown (Fast Startup) prevents network adapters from waking the PC. Open **Control Panel** → **Power Options** → **Choose what the power buttons do** → **Change settings that are currently unavailable** → uncheck **Turn on fast startup (recommended)** → **Save changes**.

**Good to know**
- **Sleep** works most reliably. **Full shutdown** may still not work depending on the motherboard, network adapter and power delivery, even with Fast Startup off and BIOS enabled.
- **Wired Ethernet works more reliably than Wi-Fi.** Wi-Fi waking depends on the wireless adapter, driver and router even from sleep, and rarely works from a full shutdown.
- **If you put a PC to sleep while a remote screen window or the Deullak window is still open**, the connection attempts can wake it again. Close the window, or turn on the **Only allow a magic packet to wake the computer** setting above.

#### Laptops: turn off only the screen, not the laptop

Many recent laptops use **Modern Standby**. When such a laptop is on Wi-Fi, **it can't be woken while asleep, and the Wake PC button doesn't appear.**
Run `powercfg /a` in Command Prompt: if `S0` is listed among the sleep states that **are available**, it is one of these laptops. On wired Ethernet the button does appear, but waking it that way hasn't been tested yet.

For a laptop you leave at home and connect to from outside, **keep the charger plugged in** and let only the screen turn off.
1. Open **Settings** → **System** → **Power & battery** → **Screen, sleep, & hibernate timeouts** (the name varies a little by Windows version). For when it is plugged in, set **Make my device sleep after** to **Never** and **Turn my screen off after** to whatever you like.
2. To keep the lid closed, open **Control Panel** → **Power Options** → **Choose what closing the lid does**, set **When I close the lid** under **Plugged in** to **Do nothing**, and press **Save changes**. Leave the **On battery** column as it is.

Connecting with the lid closed hasn't been tested yet. If no screen appears, leave the lid open or see [A PC with its monitor off or without one](#a-pc-with-its-monitor-off-or-without-one).
If you choose Sleep yourself, you can't connect until someone wakes the laptop with its power button or a key.

> [!WARNING]
> **Always put the laptop to sleep before it goes in a bag** (**Start** → **Power** → **Sleep**). A laptop set to stay awake with its lid closed can keep running in the bag, get hot and drain its battery.

That's it. For how to use the remote screen window, see [Appendix B](#appendix-b-the-remote-screen-window).

---

## 3. Phones and tablets

Phones and tablets (or a PC that can't run Deullak) connect **with just a web browser, no app**.
Getting the host ready is the same as in [chapter 1](#1-getting-ready).

### 3-1. Which address to use

It depends on where the phone is, and which option you chose in [chapter 2](#2-choosing-how-to-connect).

| The phone is… | With option A (Tailscale) | With option B (your own relay server) |
|---|---|---|
| On the **same Wi-Fi** as the host | The host's address (e.g. `x.x.x.x:8443`) | The same — the host's address |
| **Away from home** (mobile data, other Wi-Fi) | The **Tailscale** address (`100.x.x.x:8443`). Tailscale app on the phone (below) | The browser address shown on the host's **Host this PC** tab (below) |

**Setting up Tailscale on the phone (option A, once)**

1. Install **Tailscale** from the Play Store or the App Store.
2. Sign in with **the same account** as the host PC. If it asks whether to add a VPN, **allow** it.
3. Tailscale has to be **on** on the phone when you connect, and on the host PC too ([option A](#option-a-tailscale)).

**Turning on phone access through your own relay server (option B, 0.8.0 and later)**

1. On the host's **Host this PC** tab → **Ways to connect**, turn on **Also allow phone browsers (relay server)** (off by default).
2. A browser address (shaped like `https://<9-digit ID>-<6-char tag>.<base>:<relay port>`), a copy button, and a **QR code** appear right below (click the QR code to enlarge it).
   Scan the QR code with your phone's camera (click it to enlarge), or copy the address to your phone and open it in the browser.
3. **Own domain (optional)**: leave the collapsed box empty to use an automatic `sslip.io` address built from the relay server's IP.
   To use your own domain, point `*.yourdomain` at the relay server's IP (for example, DuckDNS), enter the domain, and press **Apply**.
   If the relay server's address is not an IPv4 address (a domain name or IPv6), you must set your own domain.
4. **The relay server also needs the new version (0.8.0 or later).** On Linux, download the new `deullak-relay` binary and `deullak-relay-install.sh` and repeat steps 1–2 of option B's step 1 with the same server address
   (the relay key is kept, and the script restarts the relay);
   on Windows (**Use this PC as the relay server**), update Deullak. With an older relay server, a red message appears on the host tab:
   `"The relay server is an older version that can't pass browser connections — update the relay server"`.

- Browsers don't have direct (P2P) connections, so they always go through the relay server — latency grows by the distance to the relay server (the same as **via relay** in the remote screen window).

### 3-2. Connecting

1. In the browser (a recent Chrome, Safari or similar), open `https://` + the address above in the address bar.
   - Same Wi-Fi or Tailscale: `https://x.x.x.x:8443` (with your host's address in place of `x.x.x.x`) — **always include `https://`**.
   - Your own relay server: copy the address from the host tab or scan its QR code (shaped like `https://x-x.x-x-x-x.sslip.io:8444` — not a real address; the actual address appears on the host tab).
2. A **warning** such as "Your connection is not private" appears (the same steps below apply when opening a relay address). Press **Advanced**, then the link below it
   that reads like **Proceed to x.x.x.x (unsafe)**, with the address you typed. In Safari it's **Show Details** → **visit this website**.
   - The warning appears because Deullak uses **a certificate the host made itself** instead of one from an internet certificate authority. Only proceed **if it's your host's address**.
   - If the browser shows the certificate's details, check that its **SHA-256 fingerprint** matches the **Certificate fingerprint** on the host's **Host this PC** tab.
     Comparing the first few characters is enough (spaces instead of `:` are fine). If it differs, don't proceed.
   - Depending on the browser, the warning may come back later. Check again that it's your host's address before proceeding.
3. Enter the connection password and press **Connect**. With **Remember this device (7 days)** on, you aren't asked again for a week
   (it lasts across host restarts, and ends when the host's password changes).

> [!TIP]
> If you use it often, make a shortcut with **Add to Home screen** in the browser menu.

### 3-3. Using it

**Touch**

| Gesture | On the remote PC |
|---|---|
| Tap | Click |
| Drag | Drag |
| Long press | Right click |
| Two-finger swipe | Scroll (when viewing one monitor) |
| Two-finger pinch / drag | Zoom in or out and pan around when viewing multiple monitors (tap **Reset zoom (100%)** at the bottom right to reset) |

**Menu**: tap the small **▾** button at the top center of the screen. Often used on a phone:

| Menu | What it does |
|---|---|
| **Monitor** | When the remote PC has several monitors, pick one, choose **All monitors**, or with three or more choose **Pick monitors…** (then press **Pick ▾** to check which ones to show) |
| **Resolution → Fit this device** | Changes the remote PC's actual resolution to fit this screen (bigger text). It goes back when you disconnect (shows **Single monitor only** and is unavailable while viewing multiple monitors; switch to one monitor first) |
| **Type text** | Type with the phone's keyboard (handy for other languages and input methods). Also has ⌫, ↵ and Esc buttons |
| **Keys** | Task Manager, Alt+Tab, Windows key, Korean/English, lock screen, Ctrl+Alt+Del and more |
| **Files** | Download files from the remote PC to this device, or send files from this device to the remote PC |
| **Quality**, **Scale** | Lower them on mobile data to use less data (see [Quality in Appendix B](#quality)) |
| **Transport** | `TCP` (default) or `UDP (QUIC)`. UDP carries only video and sound over UDP, causing fewer stutters when packets get lost, as on Wi-Fi (2–3 ms slower). Works only on **direct connections** (same network, VPN, or port forwarding) in browsers that support WebTransport (such as Chrome and Edge); through a relay server or when UDP is blocked it stays on TCP (if UDP stalls for over a second, it switches to TCP and retries after 10 seconds). The certificate warning still appears only once at the start |
| **Sound** | Turn the remote PC's sound on or off |
| **Disconnect** | End the session |

- **Sound**: if you got in by pressing **Connect**, you hear it right away. If a remembered sign-in let you in automatically, **tap the screen once**
  to hear it (a browser rule; a message tells you).
- **UDP (QUIC) port**: the host port (8443 by default) is also used for UDP. The Windows Firewall rule created during installation already allows both TCP and UDP so nothing extra is needed; only if you use router port forwarding do you need to forward UDP 8443 as well.

---

# Appendices

## Appendix A. Security and privacy

> [!WARNING]
> ### Five rules
> 1. **Use a long connection password.** Installed hosting runs with SYSTEM rights, so the connection password is **the key to the whole PC**.
>    Don't reuse a password from anywhere else.
> 2. **Don't expose the host (8443) to the internet with port forwarding on your router.** From outside, use a relay server or a VPN.
> 3. **Keep the relay key (connection string) on your own devices.** If you think it leaked, change it right away (below).
> 4. **Check the certificate fingerprint the first time you connect, and stop if you see "The certificate has changed".**
>    Unless it's one of the "normal reasons" below, don't connect.
> 5. **Only download Deullak from the official [Releases](https://github.com/pripostre1-cloud/deullak/releases) page.**

### How you're protected

- **Encryption**: every connection is encrypted with TLS — through the relay server or directly, the same.
- **Certificate check**: the first time you connect, the host's certificate fingerprint is saved; afterwards it connects without asking only if the certificate is the same.
  If it differs, it asks again with "The certificate has changed" — this stops someone from intercepting the connection in between.
  - **Check it the first time**: see whether the **Certificate fingerprint** in the prompt (e.g. `13:13:28:1A:AD:DF:69:82…`) matches the
    **Certificate fingerprint** on the host's **Host this PC** tab. If it matches, it's your host. If not, press **Cancel**.
    (If the host is at home and you can't see it now, write the fingerprint down or take a photo while you're at home.)
  - You can check it the same way when connecting from a browser ([3-2](#3-2-connecting)).
  - Normal reasons for a change: you switched how you host (installed ↔ without installing), you uninstalled Deullak including its settings and installed it again,
    or you reinstalled Windows.
- **Password**: the host stores only a hash of the password that can't be reversed, never the password itself. Five wrong tries within 10 minutes from the same place lock it.
- **Remembered sign-ins**: a device that signed in once isn't asked for the password again for 7 days. Changing the host's password
  ends every remembered sign-in, so every device has to sign in again with the new password.
- **One device at a time**: when another device connects, the one already connected is disconnected.
  If you see "Another device connected, so this connection was closed" and it wasn't you, **change the password right away.**
- **Only administrators change settings**: the host's password, port and on/off can only be changed from an administrator account on that PC.

### Relay server and relay key

- The relay server only forwards encrypted data, so it **can't see screens, input or passwords.**
- What the relay server can know: which device (IP address) connected to which host ID and when, and how much data passed.
  It's your own server, so that stays on your server.
- The relay key is never sent, only proved (watching the traffic doesn't reveal it). A device with the wrong key is cut off at once, and repeated tries are blocked for a while.
- Even with the key, nobody gets in without the host's connection password. Still, if the key leaks, others could use your server, so change it.
- **Phone browser access through the relay**: the relay server never decrypts the browser's HTTPS (TLS) — it only reads the hostname sent at the start of the handshake (SNI) and passes the connection straight to the host, so it can't see screens, input or passwords here either.
- **The tag in the browser address**: if the 6-character tag in the address is wrong, the relay server drops the connection at once, and blocks that IP for a while after repeated wrong tries. The tag is not a password — because it's part of the hostname, networks along the way (such as your carrier) can see it; the real protection is still the host's TLS certificate and connection password.
- **Automatic `sslip.io` addresses**: without your own domain, `sslip.io`'s DNS servers see only which hostname your phone is looking up (host ID, tag and relay IP), never what passes through. If you'd rather avoid that too, use **Own domain (optional)**.

**Making a new relay key**
- Linux server: run the following, then build a connection string (`address:8444#new key`) with the key it prints and put it on each device again.
  ```sh
  sudo rm /var/lib/deullak-relay/relay.key
  sudo systemctl restart deullak-relay
  sudo cat /var/lib/deullak-relay/relay.key
  ```
- Windows PC relay server: **Settings → Use this PC as the relay server → New key**.

#### If you gave the relay key to the wrong PC

If you put the connection string on someone else's PC or handed over the relay setting by mistake, deleting the setting there (**Remove from the host**) isn't enough (it may already have been copied).
**Make a new key** so the old one stops working.

1. If any of your PCs can only be reached through the relay server, first arrange another way in (the same network, Tailscale, or going there). After the key changes, you can't reach them by Deullak ID until you enter the new string.
2. Follow **Making a new relay key** above. From then on, the old key can't use the relay server.
3. On **each of your own devices and hosts**, open Deullak → **Settings** → **Connect over the internet**, enter the new connection string and press **Save**. (**Hand over** doesn't work on a PC that already has a relay server, so enter it there yourself.)

All that PC could do with the old key was use your relay server. It couldn't get into your hosts without their connection passwords.

### Privacy

- Deullak only connects to **the hosts you add and the relay server you set.**
- There is **nothing sent elsewhere** — no usage statistics, crash reports or update checks.
- If you use Tailscale ([option A](#option-a-tailscale)), the Tailscale company can know your list of devices and which devices connected when.
  Tailscale and Deullak each encrypt what passes, so it can't see the content.
- With a direct connection, the two devices learn each other's internet address (public IP). They're your own devices, so that's fine, but good to know.
- Logs stay on that PC: the connecting device's in `%LOCALAPPDATA%\Deullak\logs`, the host's in `%ProgramData%\Deullak`
  (`%LOCALAPPDATA%\Deullak\host` when hosting without installing).
- To wake a sleeping PC, the host shares its network adapter addresses (MAC) and local network subnet info **only with a signed-in device** (up to 4 adapters, without adapter names); it is saved only in that device's local settings file and is not written to logs. When another PC is asked to send the signal, these addresses of the PC to wake are sent only to **the PC that sends the signal for you**, over an encrypted connection.

---

## Appendix B. The remote screen window

### Settings bar

Press **▾ Settings** at the top center of the window to open it.

| Item | What it does |
|---|---|
| Monitor | Pick one monitor, **All in one window**, or **Pick monitors** (with three or more) when the remote PC has several |
| FPS | Frames per second (default: this device's screen refresh rate) |
| Quality | The **upper limit** of quality (Mbps). See "Quality" below |
| Codec | H.264 / H.265 / AV1 |
| Keys | Send Task Manager, Alt+Tab, the Windows key, Korean/English, lock screen, Ctrl+Alt+Del and more |
| Sys keys | Whether keys like Win and Alt+Tab go to the remote PC or stay on this device |
| Mouse | Desktop / game (game: keeps the mouse inside the window and sends how far it moved) |
| Sound, Vsync, Stats, Full screen, Disconnect | |
| Hand over relay | Puts this device's relay server setting on the connected PC. Only shown when that PC has no relay server ([2-3](#handing-over-the-relay-server-setting)) |

### Shortcuts (all with **Ctrl + Alt + Shift** +)

| Key | Action |
|---|---|
| S | Show/hide statistics |
| F | Full screen |
| K | System keys: remote ↔ this device |
| M | Game mouse |
| V | Vsync |
| C | Switch codec |
| ↑ / ↓ | Raise/lower quality |
| 1–9 | Pick a monitor |
| 0 | Switch between all monitors in one window and the last single monitor |
| L | Lock the remote PC |
| Q | Quit |

**Sending Ctrl+Alt+Del**
- In the remote screen window or a browser, use **Keys → Send Ctrl+Alt+Del** (or press **Ctrl+Alt+End**).
- It only works on a remote PC where hosting is **installed** (not when hosting without installing). On the remote PC, open Deullak → **Host this PC** → **Security** and turn on **Allow remote Ctrl+Alt+Del** (off by default).
- It may not work on **Windows Home** even when turned on. If it doesn't, use **Keys → Task Manager**.
- This setting (`SoftwareSASGeneration`) applies to **all services on that PC**, not just Deullak.
- Turning it off or uninstalling restores the previous value. However, if **another program wrote the same setting** in the meantime, turning this switch off or uninstalling hosting may also remove or revert that program's setting. Just closing Deullak doesn't change it.

### Viewing multiple monitors at once

When the remote PC has more than one monitor, you can view and control them side by side in one window.

- **Windows remote screen window**: open the settings bar and choose **Monitor** → **All in one window (Ctrl+Alt+Shift+0)**. With three or more monitors, use **Pick monitors** in the same menu to check only the ones you want.
- **Browser**: open the top menu and choose **Monitor** → **All monitors**. With three or more monitors, choose **Pick monitors…** and press **Pick ▾** next to it to check which monitors to show.
- **Shortcut**: in both the remote screen window and a browser, press **Ctrl+Alt+Shift+0** to switch back and forth between multiple monitors and the last single monitor you viewed.
- **Phones and tablets**: when viewing multiple monitors, pinch with two fingers to zoom in or out and drag with two fingers to pan. Tap **Reset zoom (100%)** at the bottom right to return to the original size.
- **First connection and saved choice**: the first time you connect, only the primary monitor is shown. Whatever view you pick is remembered per computer for future connections.
- **Version requirement**: both the host and the viewer app (or the browser page served by a new host) need the new version. If either side is older, only one monitor is shown at a time, as before.
- **Changing the remote resolution (browser)**: while viewing multiple monitors in a browser, **Resolution** shows **Single monitor only** and can't be used. Switch to a single monitor first to change the resolution.
- Rotated (portrait) monitors are shown the right way up.

### A PC with its monitor off or without one

Deullak sends **the screen of a monitor that is on**. If the remote PC has no monitor turned on, there is no screen to send.

- **On the viewing side**: **The remote PC has no monitor turned on** appears in the middle of the remote screen window or the browser. The connection stays open and waits; when you turn on a monitor or plug in its cable, the screen appears by itself.
- **On the remote PC**: **This PC has no monitor turned on** appears on the **Host this PC** tab. It goes away when you turn on a monitor, without restarting the host.
- **Version requirement**: both the host and the viewer app (or the browser page served by a new host) need the new version.

**If the screen is only turned off**, just connect. When you start viewing, the remote PC's monitor turns on, and while you watch it won't turn off and the PC won't go to sleep on its own. When you disconnect, its normal power settings apply again. Choosing Sleep on that PC still puts it to sleep. A monitor switched off with its own power button can't be turned on this way.
**Because the monitor turns on, anyone near that PC can see the screen too.**

**If you use a PC without a monitor**
- The simplest way is a **dummy plug** (HDMI/DP dummy plug): a small part you leave plugged into one of the PC's display ports so that Windows treats it as a connected monitor.
- Another way is to separately install **Virtual Display Driver**, an open-source driver that creates a virtual monitor. **It isn't included in Deullak and wasn't made by Deullak.** Installing it may require you to register its certificate as trusted, so read that project's instructions and decide for yourself.
- Neither has been tested together with Deullak yet.

### Quality

- The quality you set is an **upper limit**. When the line can't keep up, Deullak lowers it by itself, and raises it again when the line clears.
  It doesn't lower it for the short stalls mobile networks sometimes have.
- When the screen is still, it uses far less than the limit. It only gets close to the limit when the screen changes a lot (video, scrolling).
- **On mobile data**: at 20 Mbps with the screen changing a lot all the time, it uses **up to about 9 GB per hour**.
  If data is a concern, lower the quality to 10 Mbps or less.
- **When viewing multiple monitors**: the quality limit (Mbps) is shared across all monitors, and screens that are changing get more of it while still screens leave room. On a slow line, viewing one monitor at a time works better.
- If the connecting device's screen is smaller than the host's, the host scales the picture down to fit (faster, and sharper at the same Mbps).
- **H.265** sends the same quality with less data. The connecting device needs *HEVC Video Extensions* from the Microsoft Store.
  **AV1** needs a host graphics card that can encode AV1, and *AV1 Video Extension* on the connecting device.

### Reading the statistics (Ctrl+Alt+Shift+S)

| Item | Meaning |
|---|---|
| `1920×1080 (source 2560×1440)` | The size of the picture received (and the original size when the host scales it down) |
| display N Hz | How many times per second this device's screen actually updates. Shown fps can't be higher than this (for example, if a laptop drops to 60 Hz on power saving or dynamic refresh rate, shown fps stays around 60) |
| Path | How the picture gets here. **address · same network / Tailscale / internet**: connected by address. **direct (P2P)**, **via relay**: connected by ID (see [option B](#option-b-your-own-relay-server)) |
| `TCP (WebSocket)` / `UDP (QUIC)` (browser) | Transport on the first line of browser statistics. If you picked UDP but it can't be used, a reason (`· UDP failed` / `· UDP only on direct connections` / `· no UDP in this browser`) appears and it stays on TCP. While UDP is active, audio shows as `opus (UDP)` |
| shown / received fps | Frames drawn on screen / received per second |
| latency | Time from a change on the host's screen until it shows on this device |
| RTT | Round-trip time between the two devices |
| Host … bitrate N Mbps | The quality it is adjusting to right now |
| Host … (slow line → max N fps) | The line is very slow, so the host is sending fewer frames per second to keep each frame clear. It goes back up by itself when the line improves (the same text appears in browser statistics) |
| Sound … buffer N ms (target M) | How much sound is buffered ahead (the remote screen window and the browser use the same method). The target adjusts automatically between 40 and 120 ms for network jitter, and stays at 80 ms or above for the first 10 seconds after connecting. When the buffer drifts from the target, playback speeds up or slows down by 2% to match (barely audible), and any gap fades quickly out and back in to prevent clicks. `latency fix N ms` is the total time trimmed by faster playback |
| sound delay N ms (M ms behind video) | Time from the sound on the remote PC until you hear it here, and how far it is from the picture |

---

## Appendix C. Clipboard and files

- **Text**: copy (Ctrl+C) on one side and paste (Ctrl+V) on the other right away. It's exchanged automatically.
- **Files and folders (remote screen window)**: copy files or folders in Explorer (Ctrl+C) and they are sent ahead to the other PC;
  paste (Ctrl+V) in that PC's Explorer and they appear there. It works both ways, up to 2 GB / 5000 files in total at a time.
- **Files (browser)**: use **Files** in the menu to download files from the remote PC to this device, or send files from this device.

---

## Appendix D. Troubleshooting

**Deullak won't run (a window says Smart App Control blocked it)**
Smart App Control blocked an unsigned file. Deullak can't be used on that PC — [connect from a browser](#3-phones-and-tablets) instead.

**I can't connect at home**
- Check on the host's **Host this PC** tab that hosting is on.
- Check the address and port (8443 by default), and that both devices are on the same router (the same Wi-Fi).
- When hosting without installing, check that you chose **Allow** in the firewall prompt.
- If a way shows **may be blocked (public network)**, or there's orange text below an address on the host's **Host this PC** tab, see [Blocked on the same network](#blocked-on-the-same-network-public-network). This is common on laptops using Wi-Fi.
- If it still doesn't work after changing to a private network, check whether a device is on the router's **guest Wi-Fi** or the router blocks connections between devices.

**A way to connect disappeared from the list**
Deullak removed an address that no longer exists. The conditions are in [Ways that no longer exist are removed automatically](#ways-that-no-longer-exist-are-removed-automatically). If you still need it, add it again in **Edit**. If the list has a line such as **2 ways not working right now**, the way wasn't removed; it's folded inside.

**"Hand over relay" doesn't appear, or it says it can't be handed over**
- It doesn't appear if the connected PC already has a relay server, this device has none set, or the connected PC runs an older version of Deullak.
- If you connected with an `http://` address, connect again with an `https://` address.
- If this device's relay server address is `127.0.0.1`, other PCs can't use it, so it can't be handed over. Change it to a connection string with an address that can be reached from outside.

**I can't connect with the Tailscale address**
- Check that Tailscale is on on both devices and signed in to **the same account**.
- If the host PC has just restarted, check that **Run unattended** is on in the host's Tailscale settings.

**A phone browser can't connect from outside**
- Check that the Tailscale app on the phone is on and that the address is `100.x.x.x:8443` (the Tailscale address). `192.168.x.x` only works on the same Wi-Fi.
- Check that the address starts with `https://`.

**The relay address won't open on my phone**
- On the host's **Host this PC** tab → **Ways to connect**, check that **Also allow phone browsers (relay server)** is turned on.
- Look for a red message on the host tab. If it says `"The relay server is an older version that can't pass browser connections — update the relay server"`, update the relay server to the new version (0.8.0 or later).
- Check that you copied the full address including the tag and port (and `https://`), or open it with the QR code. Repeated wrong tags block that IP for a while.
- If you set **Own domain (optional)**, check that DNS for `*.yourdomain` points to the relay server's IP.
- Check that both the host PC and the relay server are running, and that the host tab shows **Connected to the relay server**.

**The browser says it runs in "slow JPEG mode"**
That browser can't use hardware video decoding (WebCodecs). Switch to a recent Chrome or Safari, and check that the address starts with `https://`.

**I picked UDP (QUIC), but statistics still show TCP**
Check the reason right after `TCP (WebSocket)` on the first line of statistics.
- **Connected through a relay server address** (`· UDP only on direct connections`): UDP (QUIC) works only on direct connections to the host (same Wi-Fi, a VPN such as Tailscale, or port forwarding). The relay server only forwards encrypted TCP.
- **The browser doesn't support WebTransport** (`· no UDP in this browser`): use a browser that supports WebTransport, such as a recent Chrome or Edge.
- **UDP is blocked** (`· UDP failed`, or it switched to TCP after stalling for over a second): a firewall or company network may block UDP, or if you use router port forwarding, UDP 8443 may not be forwarded (the Windows Firewall rule created during installation already allows both TCP and UDP).
- In any of these cases, Deullak still works fine over TCP.

**"Can't reach the relay server"**
- Check that you pasted the whole connection string (`address:port#key`).
- Check that port 8444 is open for **both TCP and UDP** in the cloud firewall.
- On the server, check with `sudo systemctl status deullak-relay` that the relay server is running.

**The statistics always say "via relay"**
Some carrier and company networks block direct connections. It still works, just a little slower. Also check that UDP 8444 is open on the server.

**I typed the right password but can't get in**
It may be locked after five wrong tries within 10 minutes. Try again after 10 minutes.

**"The host stopped responding — reconnecting" or "Disconnected — reconnecting"**
This appears when the network switches (such as Wi-Fi ↔ mobile data) or nothing arrives from the host for more than 5 seconds.
(When you're connected directly by ID and the network switches, Deullak notices right away, shows "Disconnected" and reconnects at once.)
Deullak reconnects by itself, so wait a few seconds. If it keeps repeating, check this device's internet connection.

**The picture stutters or gets blurry**
On a slow line, Deullak lowers the quality by itself. Check **latency** and **bitrate** in the statistics (Ctrl+Alt+Shift+S).
If latency stays high, lower FPS to 60 or switch the codec to H.265.

**There's no sound**
Check that **Sound** is on in the settings bar. In a browser, after an automatic sign-in, tap the screen once to hear sound.

**The sound cuts out once or twice at first**
For a while after connecting, Deullak is working out how much sound to receive ahead for your line. On a shaky line such as mobile data
it may cut out once or twice meanwhile, but each cut makes it keep more in reserve, so it soon stops. In the statistics (Ctrl+Alt+Shift+S),
the sound line's **target** goes up. If it keeps cutting out, lower the quality to leave the line some room.

**I can't see the lock screen or administrator prompts**
Hosting without installing, with normal rights, can't show them remotely. Install hosting, or turn on **Also handle lock screen & UAC**.

**"There is a problem with the settings file" or "The settings file is damaged" appears**
The host's `config.json` is damaged. Set the connection password again on the **Host this PC** tab; Deullak keeps the damaged file in the same folder as `config.json.broken-<timestamp>` and starts with a new one. Check the connection password, port, relay server and remote Ctrl+Alt+Del settings again.

**"Couldn't read the settings file" or "Couldn't save the settings" appears**
Another program has this device's settings open (`%LOCALAPPDATA%\Deullak\config.json`: your computers, saved sign-ins and relay server), a Deullak window is frozen, or the disk is full. The existing settings are left as they are, so nothing is lost. Close that program or window and try again. If the file is damaged, Deullak keeps it in the same folder as `config.json.broken-<timestamp>` and saves a new one. That file contains saved sign-ins and the key to your relay server, so don't send it to anyone.

**Uninstalling says "the original value of a Windows security policy is unknown and it was left as it is"**
Removal finished, but `config.json` was damaged so Deullak could not tell what the policy was before **Allow remote Ctrl+Alt+Del** was turned on, and left it untouched to avoid breaking another program's setting. If you turned on **Allow remote Ctrl+Alt+Del** in Deullak and no other program needs it, an administrator can delete `SoftwareSASGeneration` under `HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`.

**Uninstalling says "Could not finish removing the hosting service or restoring the remote Ctrl+Alt+Del security policy"**
The service was still closing or restoring the security policy failed. Deullak leaves `%ProgramData%\Deullak` in place so the saved policy record is not lost. Try again in this order: **restart the PC → install Deullak again → uninstall it again**. Details are in `%TEMP%\Deullak-install.log`.

**Ctrl+Alt+End doesn't work on a laptop**
If `End` on your laptop keyboard requires `Fn`, press **Ctrl+Alt+Fn+(the key labeled End)**, or use **Keys → Send Ctrl+Alt+Del** from the settings bar (or browser toolbar).

**"Not receiving video for this monitor" appears when viewing multiple monitors**
This shows up when that monitor is turned off or unplugged, during a lock screen or administrator (UAC) prompt, or when the remote PC's graphics driver can't send that monitor's picture. If the host reports a reason, that message appears in that monitor's box. Check the monitor's power and cable, and if it happens on a lock screen, install hosting or turn on **Also handle lock screen & UAC**. If it stays blank, switch to a single monitor from the **Monitor** menu or restart the remote PC.

**"The remote PC has no monitor turned on" appears**
All of the remote PC's monitors are off or unplugged. Turn one on or check the cable, and the screen appears by itself. If you use that PC without a monitor, see [A PC with its monitor off or without one](#a-pc-with-its-monitor-off-or-without-one).

**"Wake PC" button doesn't appear**
- It stays hidden while that computer is already answering, or while status checks or latency measurements are still running.
- The browser page doesn't have this button. Use the Windows Deullak app.
- Check that the connecting device and the PC to wake are both on the new version and that you have **signed in to that PC at least once with this version** while it was on (the wake address isn't saved before that).
- **Recent laptops on Wi-Fi** (Modern Standby) can't be woken while asleep, so the button doesn't appear. If it used to appear, it goes away after you connect once with the new version. See [Laptops: turn off only the screen, not the laptop](#laptops-turn-off-only-the-screen-not-the-laptop) instead.

**"Wake PC" button is dimmed**
This device is on a different network from the PC to wake (being connected to it only through a VPN counts too), and Deullak hasn't found a PC that can send the signal for you. Check the text below the button.
- `Looking for a PC that can wake it for you…`: wait a moment.
- `Sign in to ‘Living room PC’ once so it can send the wake-up signal for you.`: connect to that PC once. A remembered sign-in ends after 7 days, or when that PC's password changes.
- `Update Deullak on ‘Living room PC’ and connect to it once so it can send the wake-up signal for you.`: update Deullak on that PC, then connect to it once.
- `It can't be woken right now. To wake it from outside, another PC you have connected to with Deullak must be on at the same home.`: check the conditions under **a PC to send the signal for you** in [2-4](#2-4-waking-a-sleeping-pc). If you just turned that PC on, press **↻** at the top right of the ways to connect to look again.

**"No response within 60 seconds" after pressing "Wake PC"**
- Check the three settings in [2-4. Waking a sleeping PC](#2-4-waking-a-sleeping-pc): Device Manager **Power Management** and **Advanced** tabs, BIOS Wake-on-LAN on and ErP off, and **Fast Startup** off if the PC was shut down completely.
- If a reason why another PC couldn't be asked is shown below it, such as `Sign in to ‘Living room PC’ once so it can send the wake-up signal for you.`, do that first.
- If you were away from home and `Signal sent by` never appeared below **Waking up…**, no other PC was able to send the signal. Check the conditions under **a PC to send the signal for you** in [2-4](#2-4-waking-a-sleeping-pc).
- If the PC is on Wi-Fi, try wired Ethernet first. Some motherboards don't support waking from a full shutdown.
- If the PC actually turned on but didn't answer in time, check that **Host this PC** is installed to start automatically, then wait a moment and check again or press **Wake PC** again.

**Worth sending when you ask for help**
The Deullak version (**Settings → About**) and the logs (**Settings → Open remote screen log folder**). Open the logs before sending them; you can delete
anything you'd rather not share (addresses, for example).
