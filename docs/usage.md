# Manguesechee Usage Guide

Start with [installation](#installation-and-upgrades) and [pairing](#connecting-two-machines). For an existing setup, jump to [shortcuts](#screen-layout-and-shortcuts), [CLI commands](#command-line-reference), [file transfers](#clipboard-and-file-transfers), [desktop integration](#desktop-integration), [configuration](#configuration), or [troubleshooting](#troubleshooting).

## Installation and upgrades

Run the following command from the repository root on each machine. Use `sudo` from the desktop account that will run Manguesechee so the installer can identify the build user and configure the correct user service.

```sh
sudo ./dist/install.sh
```

The [installer](../dist/install.sh) checks for Cargo and Rust 1.92 or newer, installs prerequisites, and runs the locked release build as the invoking user. It detects the package format from the distribution. You can also supply `--deb` or `--rpm`.

| Distribution | What the installer does |
|---|---|
| Kali Rolling, Debian, Ubuntu, Pop!_OS | Builds a DEB for the native architecture and installs or reinstalls it through APT. |
| Fedora, RHEL | Builds an RPM and installs that exact file through DNF. If the same build identifier is already installed, DNF reinstalls it. |

The [package hook](../dist/post-install.sh) configures the account that requested the installation (`sudo` or `pkexec`): it adds it to the `input` and `uinput` groups, applies the packaged udev rules, and loads the `uinput` kernel module. This gives the account access to physical input events and virtual input devices. Sign out and back in if permissions have not taken effect. When no requesting user is known, the hook configures no account and prints the two commands each desktop user should run.

The hook also sets up the desktop launcher, tray autostart, and the `manguesechee-agent.service` systemd user unit. On the first installation it enables the unit and user lingering. Upgrades restart a running agent but never re-enable one you disabled, and keep your edits to the autostart entry. It opens TCP 24800 and UDP 5353 with firewalld or UFW, and lists any step that failed.

From a terminal in your desktop session, check the agent and open the app without `sudo`.

```sh
manguesechee-cli daemon status
manguesechee-ui
```

### Upgrading an existing installation

Update the source on **both machines** and rerun `sudo ./dist/install.sh`. This also works for a rebuild with the same package version. The installer preserves your saved peers and layout. Restart the desktop app to pick up UI changes.

- `./dist/update.sh` is a shortcut for the same package installation on both package families.
- The package hook migrates the old standalone service command from the desktop user's `~/.local/bin/manguesechee-agent` to `/usr/bin/manguesechee-agent`. It reloads systemd, restarts the service, and checks the running executable. If verification fails, follow the [service checks](#checking-the-running-agent).

An existing pairing with a matching device ID and certificate on both sides reconnects without a prompt. If either side has only a legacy pairing without a certificate fingerprint, approve the new request on both machines.

### Running from source

Use Rust 1.92 or newer, Cargo, a C toolchain, `pkg-config`, and the Fontconfig and xkbcommon development headers. On Debian-based systems the build packages are `build-essential`, `pkg-config`, `libfontconfig-dev` (or `libfontconfig1-dev`), and `libxkbcommon-dev`. On Fedora/RHEL use `gcc`, `pkgconf-pkg-config`, `fontconfig-devel`, and `libxkbcommon-devel`. Clipboard helpers include `wl-clipboard` on Wayland and `xclip` on X11.

A standalone build requires read access to the physical input devices and write access to `/dev/uinput`. See the [packaged udev rules](../dist/99-manguesechee.rules) for the group and active-session permissions. Run only one agent per user. A second agent for the same user refuses to start.

```sh
cargo build --release --workspace --locked
./target/release/manguesechee-agent
```

In a second terminal, from the repository root, check the running agent and open the UI.

```sh
./target/release/manguesechee-cli status
./target/release/manguesechee-ui
```

To build a package without installing it, run `./dist/package.sh` with `dpkg-deb` or `rpmbuild` available. The package goes into `dist/` by default. For a separate output directory, use a command such as `./dist/package.sh --rpm /tmp/packages`.

## Connecting two machines

### Using the desktop app

1. Open **Manguesechee** on both computers. The setup wizard appears only when `config.toml` is missing. The installer or a previous agent launch may already have created it. You can change the role, discovery setting, and default peer in **Settings**.
2. On the computer with your keyboard and mouse, open **Peers**. Choose **Connect** beside a discovered peer, or **+ Connect Machine** to enter an [address](#peer-addresses) and select its screen placement.
3. Compare the six-digit codes on the two machines. If they match and you initiated the connection, select **Confirm & Pair** on each within two minutes. Use **Reject / Cancel** if the codes differ or the request is unexpected.
4. In **Screen Topology**, check the placement. With a peer on the right, press **Ctrl+Alt+Right** to switch to it. Press **Ctrl+Alt+Escape** to return immediately.

### Pairing from the terminal

Start the connection on **one** computer. Replace the sample address with the peer's address.

```sh
manguesechee-cli peers
manguesechee-cli connect 192.168.1.50:24800
```

On **each** machine, run `manguesechee-cli pairings`. Each line contains a local request ID, a six-digit verification code, and a device name. If the codes match, approve the request on each machine within two minutes. Replace `REQUEST_ID` with the **local request ID** from the first column on that machine.

```sh
manguesechee-cli approve REQUEST_ID
manguesechee-cli status
```

Reject unexpected requests with `manguesechee-cli reject REQUEST_ID`. A connection request runs in the background. Check `status` for the connected peer before switching screens or sending files.

To revoke a pairing, select **Unpair** or run `manguesechee-cli forget 192.168.1.50:24800` with the exact address from `peers`. This closes the peer's sessions and removes its local saved entry, including its position. If an identity change is expected, reconnect, verify the new code on both machines, and check the layout again.

### Peer addresses

The CLI accepts a peer name from `peers`, a hostname, or an IP address. The default TCP port is `24800`. Choose one of these examples and substitute your peer's details.

| Target | Example |
|---|---|
| Discovered display name | `manguesechee-cli connect "Office Laptop"` |
| Hostname with a custom port | `manguesechee-cli connect laptop.local:24000` |
| IPv4 with the default port | `manguesechee-cli connect 192.168.1.50` |
| IPv6 with an explicit port | `manguesechee-cli connect '[2001:db8::1]:24800'` |
| Link-local IPv6 with a numeric interface index | `manguesechee-cli connect '[fe80::1%2]:24800'` |

For link-local IPv6, replace `2` with the index of the local network interface shown by `ip link show`. Discovery prefers IPv4 and skips IPv6 link-local addresses because mDNS results lack that index. If discovery is unavailable, connect directly to the peer's LAN address.

## Screen layout and shortcuts

Each machine occupies one grid position relative to the controller at `(0, 0)`. Right is `(1, 0)`, left is `(-1, 0)`, above is `(0, 1)`, and below is `(0, -1)`. Place a second peer at `(2, 0)` to reach it through a connected machine at `(1, 0)`. Use **Screen Topology** or the [layout commands](#layout-commands).

| Default shortcut | Action |
|---|---|
| **Ctrl+Alt+Arrow** | Jump one grid position in that direction. |
| **Ctrl+Alt+Tab** | Switch between local control and a connected peer. |
| **Scroll Lock** | Toggle the local edge lock. |
| **Ctrl+Alt+Escape** | Release captured input and return to local control, even with configurable hotkeys disabled. |

By default, flick the pointer through an edge away from the 50-pixel corner zones. Slow movement stops at the edge. To allow a slower crossing, set **Dwell Delay** to a positive value such as 150 ms and keep pushing against the edge. Fast flicks still cross immediately. Set **Flick Velocity** to `0` to use only the delay. If both values are zero, any eligible crossing switches screens immediately.

### System tray

Closing the window or selecting **Hide to Tray** hides the UI while the agent keeps running. On desktops with a StatusNotifierItem host, click the tray icon to restore the window. The tray menu also provides connection, lock, switch, and daemon controls. **Quit Manguesechee** exits the UI. To stop the agent as well, use **Stop Daemon** or `manguesechee-cli daemon stop`.

## Command-line reference

Run `manguesechee-cli --help` to list commands or append `--help` to a subcommand for its options. The examples below assume the installed binaries are on your PATH.

### Status and discovery

```sh
manguesechee-cli status
manguesechee-cli status --watch --interval 2
manguesechee-cli status --json
manguesechee-cli peers --json
```

`status --json` always returns an object with `running`, `pid`, and `status` (`null` when the agent is stopped). `connect`, `switch`, and `daemon` commands exit with a nonzero status when the requested change is not observed.

`status` distinguishes a connected peer with local control from a peer currently receiving input. Press **Ctrl+C** to stop `--watch`.

Use `manguesechee-cli discovery off` to stop mDNS browsing and advertising or `manguesechee-cli discovery on` to resume. Changes take effect immediately and persist across restarts. Saved peers can still reconnect by address.

### Session controls

| Command | Effect |
|---|---|
| `manguesechee-cli lock` | Prevent local edge crossings. |
| `manguesechee-cli unlock` | Allow edge crossings. |
| `manguesechee-cli toggle-lock` | Toggle the edge lock. |
| `manguesechee-cli switch` | Toggle control between the local machine and a connected peer. |
| `manguesechee-cli disconnect` | End current sessions and stop retries while keeping pairings and layouts. Use `connect` to reconnect. |

### Layout commands

Use the full address shown by `manguesechee-cli peers`, including the port. The examples place a peer on the left, then move it to the right using exact coordinates.

```sh
manguesechee-cli layout
manguesechee-cli layout set 192.168.1.50:24800 left
manguesechee-cli layout grid 192.168.1.50:24800 1 0
manguesechee-cli layout --json
manguesechee-cli resistance 150
```

`layout set` accepts `left`, `right`, `above`, and `below`. For negative coordinates, use `--` before the positional arguments, for example `manguesechee-cli layout grid -- 192.168.1.50:24800 -1 0`. The controller stores the coordinates locally and sends the relative direction to the connected peer. `resistance` sets the local dwell delay in milliseconds.

### Agent service

| Command | Effect |
|---|---|
| `manguesechee-cli daemon status` | Check the agent process and systemd user unit. |
| `manguesechee-cli daemon start` | Start the agent. |
| `manguesechee-cli daemon restart` | Restart the systemd user service. |
| `manguesechee-cli daemon stop` | Stop the agent. |
| `manguesechee-cli daemon enable` | Enable the systemd user unit and start it immediately. |
| `manguesechee-cli daemon disable` | Disable automatic starts by systemd, leaving the current process running. |

The desktop's tray autostart entry is separate. Opening the UI can start the agent even when the user unit is disabled.

## Clipboard and file transfers

Enable **Clipboard Sharing** on both computers for text. For files and folders, also enable **File Transfer** on both. Copy a selection in the source file manager, wait for the transfer to finish in **File Transfers**, then press **Ctrl+V** in the destination folder on the receiving machine.

To send a file or folder from the terminal, check the destination with `status` first.

```sh
manguesechee-cli status
manguesechee-cli send-file ~/Documents/presentation.pdf
```

- **Sending to** identifies the destination. Wait for **Received by** before pasting. The receiver has written the selection to its cache and published it to the clipboard. Paste it to keep a copy in the folder you want.
- **Staged … on the local clipboard** means the CLI found no connected peer and used `wl-copy` or `xclip` locally. This can exit successfully without delivering anything remotely. Connect and run `send-file` again.
- A failed transfer or failed local staging returns a nonzero exit status. Check the sharing settings and limits on both machines.

The default limit is **500 MiB per selection**, including `send-file`. Files always travel on their own connection, so **each machine must be able to reach the other on its listening port**. A selection may contain up to 8,192 files and directories. Folder traversal skips symbolic links. Two selected items with the same name arrive as `name` and `name (2)`. Completed selections are temporary, typically under `~/.cache/manguesechee/staged/`; cleanup keeps the five most recent received directories. If you copy something else while a transfer runs, your newer selection is kept and the notification shows where the files are.

Only a file selection is sent as files: a path copied as text stays text. Clearing the clipboard is not propagated.

## Desktop integration

### Waybar and Polybar

`manguesechee-cli status --waybar` emits a JSON object with `text`, `tooltip`, `class`, and `percentage`. Merge the following module into your Waybar configuration and add `custom/manguesechee` to a module list.

```json
{
  "custom/manguesechee": {
    "format": "{}",
    "return-type": "json",
    "interval": 2,
    "exec": "manguesechee-cli status --waybar",
    "on-click": "manguesechee-cli toggle-lock",
    "on-click-middle": "manguesechee-cli switch",
    "on-click-right": "manguesechee-ui"
  }
}
```

For a Polybar `custom/script` module, extract the display text with `jq` if available.

```ini
[module/manguesechee]
type = custom/script
exec = manguesechee-cli status --waybar | jq -r .text
interval = 2
click-left = manguesechee-cli toggle-lock
click-middle = manguesechee-cli switch
```

### Window manager bindings

For Sway or i3, add these lines to `~/.config/sway/config` or `~/.config/i3/config`.

```i3
# Toggle cursor lock
bindsym $mod+F12 exec manguesechee-cli toggle-lock

# Toggle between local and remote control
bindsym $mod+grave exec manguesechee-cli switch
```

For Hyprland, add these bindings to `~/.config/hypr/hyprland.conf`.

```ini
bind = SUPER, F12, exec, manguesechee-cli toggle-lock
bind = SUPER, grave, exec, manguesechee-cli switch
```

## Configuration

Run `manguesechee-cli config path` to find the file and `manguesechee-cli config show` to inspect it. The default location is `~/.config/manguesechee/config.toml` or `$XDG_CONFIG_HOME/manguesechee/config.toml` when that variable is set.

The following sections show the defaults. Merge changes into your existing file, keeping the generated `[device]` identity and any `[[peers]]` entries. Restart the agent after manual edits. **Save & Apply Settings** in the UI restarts the service for you.

```toml
[network]
discovery = true
port = 24800
tls = true

[input]
enabled = true
switch_delay_ms = 0
corner_deadzone_px = 50
cursor_locked = false
edge_velocity_threshold = 20

[clipboard]
enabled = true
files_enabled = true
fast_limit_mb = 15
background_limit_mb = 500

[screen]
width = 1920
height = 1080

[hotkeys]
enabled = true
toggle_cursor_lock = "ScrollLock"
switch_screen = "Ctrl+Alt+Tab"
emergency_escape = "Ctrl+Alt+Escape"
```

- **Network** — TLS 1.3 is mandatory. Legacy `tls = false` settings have no effect and the agent rejects `manguesechee-cli tls off`. If you change the port, update peer addresses and firewall rules.
- **Input** — `enabled = false` (**Receive only** in the app) skips automatic outgoing connections at startup and reverse connections to incoming controllers. The agent still listens for incoming connections, and a manual `connect` still works. To select specific devices, set `mouse_device` or `keyboard_device` to an input device path in `[input]`.
- **Screen** — The agent uses detected dimensions when available and falls back to `[screen]`. A standalone agent accepts `--width` and `--height` to override detection.
- **Hotkeys** — The configurable bindings affect the controller. The built-in **Ctrl+Alt+Escape** remains available even if you change `emergency_escape`.
- **Errors** — An unreadable or invalid `config.toml` stops the agent with a message; it is never replaced by defaults.
- **One controller at a time** — While one machine controls this computer, other machines are refused. A machine that is itself controlling a peer gives that up when the peer takes over: moving the peer's own mouse or keyboard toward you makes it the controller, so the last one to act wins.
- **Peers** — Explicit `grid_x` and `grid_y` take precedence over `position`. Pairing records are stored separately in `known_peers.json`. Adding a layout entry alone grants no access.

For example, a saved peer to the right has a layout entry like this. Keep the actual peer ID and address from your installation.

```toml
[[peers]]
id = "arch-laptop"
address = "192.168.1.50:24800"
position = "right"
grid_x = 1
grid_y = 0
```

## Troubleshooting

### Checking the running agent

If the installer reports **The installed agent could not be verified**, or the CLI cannot reach the socket, run these commands from your desktop account without `sudo`.

```sh
systemctl --user daemon-reload
systemctl --user restart manguesechee-agent
systemctl --user status manguesechee-agent
manguesechee-cli status
```

For a package installation, verify that the service runs the current `/usr/bin/manguesechee-agent`. The following check compares the running executable to the installed file, including when an older process still has the same path.

```sh
pid=$(systemctl --user show -p MainPID --value manguesechee-agent)
if [ "$pid" -gt 0 ] && [ "/proc/$pid/exe" -ef /usr/bin/manguesechee-agent ]; then
    echo "Running the installed agent"
else
    systemctl --user cat manguesechee-agent
fi
```

If the unit is printed, inspect its `ExecStart` and any local overrides. For live logs, open **Logs & Debug** or run `journalctl --user -u manguesechee-agent -f`.

### Common issues

| Symptom | What to check |
|---|---|
| Peer missing from the list | Check the discovery setting with `manguesechee-cli status` on both machines and verify that the LAN allows UDP 5353. Try a [direct connection](#peer-addresses) over TCP 24800 or your custom port. |
| Repeated connection errors | Verify the peer address, port, and service. The agent retries listed peers every three seconds. Use `manguesechee-cli disconnect` to stop retries. |
| Peer identity changed | Check whether the other machine was reinstalled or its identity changed intentionally. If confirmed, [forget the old pairing and pair again](#pairing-from-the-terminal). |
| Connected but the pointer stays local | Run `manguesechee-cli unlock`, check `layout`, then try **Ctrl+Alt+Arrow**. Check the [edge settings](#screen-layout-and-shortcuts) if the shortcut works. |
| Permission denied on input devices | Check `id -nG` for `input` and `uinput` and inspect permissions with `ls -l /dev/uinput /dev/input/event*`. Sign out and back in after group changes. |
| Files do not appear when pasting | Check that both agents can access their desktop clipboards. Confirm both sharing options, the selection size, and the [delivery result](#clipboard-and-file-transfers). |
