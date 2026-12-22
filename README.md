<p align="center">
  <img src="assets/dried-mango.png" alt="Manguesechee" width="180" />
</p>

# Manguesechee

[![Rust](https://img.shields.io/badge/rust-1.92%2B-orange.svg)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-Linux%20(Wayland%20%2F%20X11)-blue.svg)](#requirements)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-green.svg)](#license)

**Manguesechee** is a software KVM for Linux. Use one keyboard and mouse across computers on your LAN. Each computer keeps its own display. Manguesechee shares input and clipboard data without streaming video.

- Arrange machines on a grid and switch by moving through a screen edge or pressing **Ctrl+Alt+Arrow**.
- Discover peers with mDNS or connect directly by hostname, IPv4, or IPv6. Control and file connections require TLS 1.3.
- Copy text, files, and folders between desktops. The CLI can wait for the receiving agent to confirm delivery.
- Manage connections from the Slint desktop app, a compatible system tray, or the CLI with JSON and Waybar output.

## Requirements

- Linux with Wayland or X11 and access to `/dev/input/event*` and `/dev/uinput`.
- A LAN connection between machines. The default ports are **TCP 24800** for control and files and **UDP 5353** for optional mDNS discovery.
- Rust 1.92 or newer and Cargo to build from source. The [installer](dist/install.sh) checks the toolchain and installs build dependencies.

## Quick Start

From the repository root on **each computer**, run the installer with `sudo` from your desktop account. It builds and installs a native package on Kali Rolling, Debian, Ubuntu, Pop!_OS, Fedora, and RHEL.

```sh
sudo ./dist/install.sh
```

The installer configures input device permissions, the systemd user service, desktop autostart, and firewall rules for firewalld or UFW. If the new group memberships have not taken effect, sign out and back in.

1. Open `manguesechee-ui` on both machines as your desktop user.
2. On the machine with your keyboard and mouse, open **Peers**. Select **Connect** next to the other machine or use **+ Connect Machine** and enter its address, such as `192.168.1.50:24800`.
3. Compare the six-digit codes. If they match, choose **Confirm & Pair** on both machines within two minutes. Reject unexpected requests or mismatched codes.
4. In **Screen Topology**, place the peer on the correct side. Flick the pointer through that edge away from the corners, or use **Ctrl+Alt+Arrow**.

**Press Ctrl+Alt+Escape to return control to the local machine.** Scroll Lock toggles edge switching.

### Upgrading paired devices

Update the source on both machines and rerun `sudo ./dist/install.sh` on each. The installer preserves saved layouts. Legacy pairings without a saved certificate fingerprint require approval again. See [installation and upgrades](docs/usage.md#installation-and-upgrades) for service checks.

### Manual build

```sh
cargo build --release --workspace --locked
```

The binaries are in `target/release/`. A Cargo build leaves device permissions and services unchanged. See [running from source](docs/usage.md#running-from-source) for setup and launch commands.

## Documentation

- [Usage guide](docs/usage.md) covers [headless pairing](docs/usage.md#pairing-from-the-terminal), [file transfers](docs/usage.md#clipboard-and-file-transfers), [configuration](docs/usage.md#configuration), desktop shortcuts, and [troubleshooting](docs/usage.md#troubleshooting).
- [Architecture](docs/architecture.md) describes discovery, session authentication, input routing, clipboard delivery, and local IPC.

## Workspace Crates

| Crate | Description |
|---|---|
| [`manguesechee-core`](crates/manguesechee-core) | Wire protocol (`bincode`), IPC schemas, 2D topology math, and config models. |
| [`manguesechee-agent`](crates/manguesechee-agent) | Headless daemon managing sessions, input dispatch, clipboard, and TLS sockets. |
| [`manguesechee-input`](crates/manguesechee-input) | Kernel `evdev` capture, `EVIOCGRAB`, virtual `uinput` injection, and DRM screen detection. |
| [`manguesechee-network`](crates/manguesechee-network) | Framed async TCP transport, TLS 1.3 handshakes, and mDNS discovery. |
| [`manguesechee-ui`](crates/manguesechee-ui) | Slint graphical interface and FreeDesktop `StatusNotifierItem` system tray (`ksni`). |
| [`manguesechee-cli`](crates/manguesechee-cli) | Terminal client (`clap v4`) with Waybar JSON formatting and daemon management. |

---

## License

Dual-licensed under either MIT or Apache-2.0 at your option.
