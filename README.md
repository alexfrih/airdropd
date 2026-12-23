<div align="center">

<img src="docs/icon.png" width="112" alt="airdropd icon">

# airdropd

**Native Apple AirDrop receiver for Linux (AWDL).** Receive photos, videos, and
files directly from iPhone and Mac over 5 GHz Wi-Fi — stock Linux kernel, no
kernel patches, native desktop tray.

[![Release](https://img.shields.io/github/v/release/alexfrih/airdropd?color=0a84ff)](https://github.com/alexfrih/airdropd/releases/latest)
[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-blue.svg)](LICENSE)

*Unofficial. Not made by, affiliated with, or endorsed by Apple Inc. AirDrop,
iPhone, Mac, macOS, and iOS are trademarks of Apple Inc.*

<br>

<img src="docs/window.png" width="380" alt="airdropd settings window showing 5 GHz channel 149, Off / Everyone / Ask First mode selector, device name, folder picker, and login toggle">
<img src="docs/tray.png" width="380" alt="airdropd system tray menu with radio mode selection and clickable desktop notification">

</div>

## Receive AirDrop on Linux from iPhone and Mac

Receiving Apple AirDrop on Linux usually meant compiling out-of-tree kernel
patches, stuck 2.4 GHz transfers, or broken uploads with Python OpenDrop / OWL
on modern iOS (stored `x-dvzip` blocks, missing HTTP `0`-chunk terminators,
IPv6 privacy addresses, and Intel LAR locking out 5 GHz channels).

**`airdropd`** is a modern Rust OpenDrop & OWL alternative that runs on a
**stock Linux kernel**:

- **Stock-kernel 5 GHz AWDL:** unlocks Intel LAR via an active scan, keeps the
  radio open across handoff, and joins an `HT40+` IBSS cell on AWDL's BSSID for
  hardware ACKs beside a monitor interface — no custom kernel modules.
- **iOS 18 / 26 / 27 ready:** decodes both compressed and stored
  `application/x-dvzip` blocks, tracks ODC CPIO `TRAILER!!!` incrementally so
  transfers finish immediately even without a trailing HTTP `0\r\n\r\n` chunk,
  learns iOS IPv6 privacy neighbors automatically, and uses `TCP_QUICKACK` for
  >1 MB/s transfers.
- **Instant desktop UX:** lightweight StatusNotifierItem tray (`Off` /
  `Everyone` / `Ask First`), GTK 4 settings window with instant-apply controls,
  light/dark `-symbolic` icons, and clickable desktop notifications (**Open** /
  **Folder**, or **Accept** / **Decline**).

## Install on Arch Linux, Ubuntu, and Fedora

Requires Linux (`systemd`, NetworkManager, `iw`, `iproute2`), a stable Rust
toolchain, GTK 4 development headers, and `pkg-config` (optional: `libnotify`
for clickable notifications and **Ask First** prompts):

```sh
# Ubuntu / Debian
sudo apt install libgtk-4-dev libpcap-dev pkg-config libnotify-bin

# Arch Linux / CachyOS
sudo pacman -S gtk4 libpcap pkgconf libnotify

# Fedora
sudo dnf install gtk4-devel libpcap-devel pkgconf-pkg-config libnotify
```

Build and install the daemon and tray:

```sh
git clone https://github.com/alexfrih/airdropd.git
cd airdropd
cargo build --release --workspace
sudo ./tools/install.sh "$USER"
./tools/install-tray.sh && airdropd-tray --tray &
```

`install.sh` installs `filin` and the daemon launcher under
`/usr/local/libexec/airdropd`, `luftlift` under `~/.local/lib/airdropd`,
enables `airdropd.service`, keeps NetworkManager off `awdl0`/`mon0`/`awdlibss0`,
opens TCP `8771` and UDP `5353` on **`awdl0` only** (`ufw` or `firewalld`), and
adds a Polkit rule so you can toggle AirDrop from the tray without a password.

On your iPhone or Mac, open **Share → AirDrop** and tap your Linux host under
**Other Devices**.

### Uninstall

```sh
sudo ./tools/uninstall.sh "$USER"
# Add --purge to also remove /etc/airdropd and ~/.config/airdropd:
sudo ./tools/uninstall.sh "$USER" --purge
```

## Architecture

```text
  Wi-Fi card (e.g. Intel AX201 on 5 GHz ch 149 / 44, HT40+)
    ├── awdlibss0  IBSS cell on AWDL BSSID (00:25:00:ff:94:73) → hardware ACKs
    └── mon0       monitor interface beside IBSS
           │
      ┌────┴────┐
      │  filin  │  AWDL link layer · election · TSFT sync · IPv6 privacy neigh
      └────┬────┘
        awdl0 (TAP, MTU 1450)
      ┌────┴────┐
      │luftlift │  mDNS · rustls HTTPS (:8771) · dvzip/CPIO · notifications
      └────┬────┘
      ┌────┴────┐
      │  tray   │  airdropd-tray (StatusNotifierItem + GTK 4 settings)
      └─────────┘
```

| Crate | Binary | Role |
|---|---|---|
| [`crates/filin-rs`](crates/filin-rs) | `filin` | AWDL link layer over raw 802.11 monitor frames (`awdl0` TAP). |
| [`crates/luftlift-rs`](crates/luftlift-rs) | `luftlift` | AirDrop mDNS + HTTPS `/Discover` `/Ask` `/Upload` + `dvzip`/CPIO + notifications. |
| [`crates/airdropd-tray`](crates/airdropd-tray) | `airdropd-tray` | Single-instance StatusNotifierItem tray + GTK 4 settings window (EN / auto FR). |

Deep-dive notes: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md),
[`docs/awdl-sync.md`](docs/awdl-sync.md),
[`docs/airdrop-protocol.md`](docs/airdrop-protocol.md).

## Security & Confirmation Mode

- **Scoped to `awdl0`:** HTTPS `:8771` binds only to `awdl0`'s link-local IPv6
  address, and firewall rules are restricted to `awdl0`.
- **Safe writes:** archive paths are stripped to their final filename, existing
  files are never overwritten (`name (1).ext`), files are written mode `0600`,
  headers are capped at 64 KiB and uploads at 256 MiB.
- **Ask First (`--confirm`):** switch to **Ask First** in the tray or Settings
  (or `CONFIRM_INCOMING=1` / `luftlift receive --confirm`) to prompt via
  `notify-send` (**Accept** / **Decline**) before every transfer. Declining,
  dismissing, or timing out after 30 s fails closed with `HTTP/1.1 406`.
- **Caveat:** like OpenDrop, `airdropd` uses an ephemeral self-signed TLS
  certificate without an Apple-signed identity record — it is **not**
  equivalent to Apple's cryptographic *Contacts Only* mode.

## Compatibility

### Wi-Fi hardware

Probe monitor capability without root: `./target/release/filin -i <iface> --check`

| Adapter / Driver | Status | Notes |
|---|---|---|
| **Intel AX201** (`iwlwifi` / `iwlmvm`) | Verified | Stock kernel 5 GHz ch 149 / 44 (`HT40+`) via IBSS + monitor |
| **Atheros `carl9170` USB** | Verified | Standalone plain monitor mode on ch 44 |
| **Realtek `rtw88`** (e.g. 8822bu) | Unsupported | Firmware drops injected 802.11 data frames |

Apple Silicon Macs whose `brcmfmac` kernel exposes native AWDL use the
firmware-native `awdl0` backend when the `brcmfmac-awdl-dkms` helper package
from [`omdrop-awdl`](https://github.com/netmojo-systems/omdrop-awdl) is
installed. This path requires the connected Wi-Fi channel to be represented in
the AWDL schedule: channels 1, 6, 11, 36, 40, 44, 48, 149, 153, 157, or 161.
It refuses DFS channel 52 because the radio schedule would otherwise leave the
infrastructure channel and drop the Wi-Fi connection.

### Desktop environments

`airdropd-tray` ships freedesktop `-symbolic` status icons (auto-tinted on both
light and dark panels), flat `dbusmenu` radio items, GTK 4 CSD, and XDG Desktop
Portal file pickers:

- **KDE Plasma 6** (Wayland & X11), **Ubuntu** (`ubuntu-appindicators`),
  **Hyprland / Sway / Niri + Waybar**, **XFCE / Cinnamon / COSMIC**: works out
  of the box.
- **Vanilla GNOME** (without AppIndicator extension): launch **airdropd**
  directly from the app launcher to toggle receiving and adjust settings.
- **Localization:** English by default; switches automatically to French when
  `LC_ALL`, `LC_MESSAGES`, or `LANG` begins with `fr`.

## Known limitations

- **Receive-only for idle Apple devices:** waking an idle iPhone requires a BLE
  advertisement not yet implemented (`luftlift send` works only while the
  target's AirDrop share sheet is open).
- **Dedicated Wi-Fi card while active:** `airdropd.service` holds `WIFI_IFACE`
  for AWDL and returns it to NetworkManager when turned off (ideal for desktops
  on Ethernet or a secondary USB Wi-Fi adapter).
- **Generic iOS avatar:** modern iOS shows third-party receivers under *Other
  Devices* with a generic person icon.
- **Safari web links:** iOS withholds link payloads from unauthenticated
  receivers; photos, videos, PDFs, notes, and files transfer normally.

## CLI & Development

```sh
# Standalone CLI
sudo ./target/release/filin -i <wifi_iface> -c 149 -h awdl0
./target/release/luftlift -i awdl0 receive -o ~/Downloads -n "$(hostname)" --confirm
./target/release/luftlift -i awdl0 find -d 5

# Checks
bash -n tools/*.sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## Credits & License

Built upon [`ayourtch-llm/opendrop-rs`](https://github.com/ayourtch-llm/opendrop-rs)
and the AWDL/AirDrop reverse-engineering work of the **SEEMOO Lab**
([`owl`](https://github.com/seemoo-lab/owl) and
[`opendrop`](https://github.com/seemoo-lab/opendrop)).

Licensed under the **GNU General Public License v3.0 only** (`GPL-3.0-only`) —
see [`LICENSE`](LICENSE).

## How we fix

**Root-cause fix, never a band-aid or a hack.** Before proposing a fix, and again before calling it done: name the
cause in one sentence, check that the fix holds for every user, machine and vendor (no special-casing, nothing
hardcoded for one case), and add the test that fails without it. A stopgap is allowed only when production is down:
say it is one, and replace it in the same piece of work.
