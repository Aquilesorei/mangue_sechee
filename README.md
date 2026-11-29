<p align="center">
  <img src="assets/dried-mango.png" alt="Manguesechee" width="180" />
</p>

# Manguesechee

[![Rust](https://img.shields.io/badge/rust-1.92%2B-orange.svg)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-Linux%20(Wayland%20%2F%20X11)-blue.svg)](#requirements)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-green.svg)](#license)

**Manguesechee** is a modern, ultra-low latency software KVM for Linux. It allows you to control multiple computers seamlessly with a single keyboard and mouse over your local network.

Simply glide your mouse cursor past the edge of your screen to take control of an adjacent machine. No video capture or screen streaming is involved — only raw, encrypted hardware input events and clipboard data are transmitted.

---

## Features

- **2D Grid Topology & Edge Gliding**: Arrange screens on an arbitrary $(x, y)$ coordinate grid. Features proportional resolution normalization ($y/H$), customizable edge resistance dwell delay, and focus anti-fight protection.
- **TLS 1.3 Encryption & Secure Pairing**: Control and file connections require TLS 1.3. Compare the six-digit code on both devices and approve the pairing on each. The agents remember the approved certificates.
- **Seamless Text & File Clipboard**: Syncs clipboard text in real-time. Supports direct file and directory drag-and-drop transfers with automatic dual-path streaming (fast-path inline for files ≤ 15MB, dedicated background channel for large files).
- **Native Slint GUI**: Hardware-accelerated desktop interface featuring an interactive 2D monitor canvas, nudge controls, topology presets, and live journal logs.
- **System Tray & Minimize-to-Tray**: Native FreeDesktop/KDE `StatusNotifierItem` tray icon (compatible with **COSMIC**, **KDE Plasma**, **GNOME**, and **Sway/Waybar**). Closing the window hides it to tray while keeping input forwarding active.
- **Powerful CLI (`manguesechee-cli`)**: Full terminal management with `--waybar` JSON widget output, scriptable session controls, hotkey toggles, and daemon management.

---

## Documentation

Detailed documentation is available in the [`docs/`](docs/) directory:

- **[Architecture & Internal Design](docs/architecture.md)** — Explains the kernel `evdev`/`uinput` subsystem, network wire protocol, coordinate routing, and IPC architecture.
- **[Complete Usage Guide](docs/usage.md)** — Detailed walkthrough for the Slint GUI, CLI reference, Waybar/Polybar status bar integration, window manager hotkeys (Sway, Hyprland, i3), and `config.toml` options.

---

## Quick Start

### 1. Automated Installation (Recommended)

Run the automated installer on Kali Linux (Rolling), Debian, Ubuntu, Pop!_OS or Fedora/RHEL:

```sh
sudo ./dist/install.sh
```

On Kali Rolling, run this command from your desktop account using `sudo`. It builds a native Debian package and installs it through APT. To update an existing installation, pull the latest source and run the same command again.

This compiles optimized release binaries, sets up `/dev/uinput` udev rules, adds your user to the `input` and `uinput` groups, opens firewall ports (`24800/tcp`, `5353/udp`), and registers the systemd user service.

### 2. Manual Build

```sh
# Build all release binaries
cargo build --release --workspace

# Run the GUI
./target/release/manguesechee-ui

# Or inspect status via CLI
./target/release/manguesechee-cli status
```

---

### Upgrading paired devices

Upgrade both agents together. The first connection after upgrading asks you to pair again. Your saved screen layout stays in `config.toml`. Open the GUI on both devices to compare and approve the code. For a headless agent, run `manguesechee-cli pairings` and then `manguesechee-cli approve <request>` on each machine.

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

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
