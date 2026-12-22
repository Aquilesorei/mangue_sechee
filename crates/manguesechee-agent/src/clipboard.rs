//! Desktop selection access: one watcher per machine, one ordered writer.

#[cfg(not(test))]
use crate::file_clipboard::parse_clipboard_file_uris;
#[cfg(not(test))]
use arboard::Clipboard;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// A desktop selection with its type kept: only an explicit file selection may
/// ever cause file contents to be read, never text that looks like a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Text(String),
    Files(Vec<PathBuf>),
}

#[cfg(not(test))]
static CLIPBOARD: Mutex<Option<Clipboard>> = Mutex::new(None);
/// Serializes desktop reads and writes, so the watcher never observes a
/// selection we are still publishing.
static DESKTOP: Mutex<()> = Mutex::new(());

/// Max clipboard text payload (5 MiB) to avoid network saturation
pub const MAX_CLIPBOARD_BYTES: usize = 5 * 1024 * 1024;

pub fn fits(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES
}

struct Subscriber {
    peer: String,
    tx: mpsc::Sender<Selection>,
    delivered: u64,
}

/// Which selection is current and which peer already received it.
#[derive(Default)]
struct Hub {
    subscribers: Vec<Subscriber>,
    latest: Option<Selection>,
    /// Advances on every local change.
    revision: u64,
    watcher: Option<std::thread::Thread>,
}

impl Hub {
    fn subscribe(&mut self, peer: String, tx: mpsc::Sender<Selection>) {
        self.subscribers.push(Subscriber {
            peer,
            tx,
            delivered: self.revision,
        });
    }

    fn observe(&mut self, current: Selection) {
        let usable = match &current {
            Selection::Text(text) => fits(text),
            Selection::Files(paths) => !paths.is_empty(),
        };
        // An empty or oversized selection is not propagated.
        if usable && self.latest.as_ref() != Some(&current) {
            self.latest = Some(current);
            self.revision += 1;
        }
    }

    /// Record a selection that came from a peer so it is not sent back.
    fn synced(&mut self, selection: Selection) {
        self.latest = Some(selection);
        for s in &mut self.subscribers {
            s.delivered = self.revision;
        }
    }

    /// Send the latest change once to each machine, whatever the number of
    /// connections to it. A full queue is retried on the next pass.
    fn deliver(&mut self) {
        self.subscribers.retain(|s| !s.tx.is_closed());
        let Some(latest) = &self.latest else { return };
        for i in 0..self.subscribers.len() {
            let s = &self.subscribers[i];
            if s.delivered >= self.revision || s.tx.try_send(latest.clone()).is_err() {
                continue;
            }
            let peer = s.peer.clone();
            for other in &mut self.subscribers {
                if other.peer == peer {
                    other.delivered = self.revision;
                }
            }
        }
    }
}

static HUB: std::sync::LazyLock<Mutex<Hub>> = std::sync::LazyLock::new(Default::default);

/// Receive local selection changes for `peer` until the receiver is dropped.
pub fn subscribe(peer: String, tx: mpsc::Sender<Selection>, state: crate::ipc_server::SharedState) {
    let mut hub = HUB.lock().unwrap();
    hub.subscribe(peer, tx);
    if hub.watcher.is_some() {
        return;
    }
    let watcher = std::thread::spawn(move || {
        // What was already selected at startup is not a change.
        if let Some(initial) = read_if_enabled(&state, get_selection) {
            HUB.lock().unwrap().synced(initial);
        }
        loop {
            std::thread::park_timeout(Duration::from_millis(350));
            {
                let mut hub = HUB.lock().unwrap();
                hub.subscribers.retain(|s| !s.tx.is_closed());
                if hub.subscribers.is_empty() {
                    hub.watcher = None;
                    return;
                }
            }
            if !state.lock().unwrap().clipboard_enabled {
                continue;
            }
            let _desktop = DESKTOP.lock().unwrap();
            let current = get_selection();
            let mut hub = HUB.lock().unwrap();
            if let Some(current) = current {
                hub.observe(current);
            }
            hub.deliver();
        }
    });
    hub.watcher = Some(watcher.thread().clone());
}

/// Check the selection now instead of at the next poll.
pub fn flush() {
    if let Some(watcher) = &HUB.lock().unwrap().watcher {
        watcher.unpark();
    }
}

/// Number of local selection changes seen so far.
pub fn revision() -> u64 {
    HUB.lock().unwrap().revision
}

/// Publish a peer's text without blocking the caller (a network task).
pub fn publish_remote(text: String) {
    static WRITER: std::sync::LazyLock<std::sync::mpsc::SyncSender<String>> =
        std::sync::LazyLock::new(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<String>(4);
            std::thread::spawn(move || {
                for text in rx {
                    if let Err(e) = set_text(&text) {
                        warn!("failed to set local clipboard: {e:#}");
                    }
                }
            });
            tx
        });
    if !fits(&text) {
        warn!("ignoring clipboard text of {} bytes", text.len());
    } else if WRITER.try_send(text).is_err() {
        warn!("desktop clipboard is not keeping up; dropping a selection");
    }
}

pub fn read_if_enabled<T>(
    state: &crate::ipc_server::SharedState,
    read: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let enabled = state.lock().unwrap().clipboard_enabled;
    if enabled {
        read()
    } else {
        None
    }
}

/// Run a publication under the desktop lock and remember it on success only.
pub fn publish_locked(
    selection: Selection,
    write: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _desktop = DESKTOP.lock().unwrap();
    write()?;
    HUB.lock().unwrap().synced(selection);
    Ok(())
}

/// Run a desktop helper with a deadline. `Some` only if it succeeded; its
/// output is bounded and the child is always reaped.
#[cfg(not(test))]
pub fn run_helper(program: &str, args: &[&str], input: Option<&[u8]>) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    const DEADLINE: Duration = Duration::from_secs(2);

    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        // Copy tools keep running in the background: give them no pipe.
        .stdout(if input.is_some() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let writer = input.map(|bytes| {
        let (mut stdin, bytes) = (child.stdin.take(), bytes.to_vec());
        std::thread::spawn(move || {
            stdin
                .take()
                .is_some_and(|mut s| s.write_all(&bytes).is_ok())
        })
    });
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout
                .take(MAX_CLIPBOARD_BYTES as u64 + 1)
                .read_to_end(&mut bytes);
            let _ = out_tx.send(bytes);
        });
    }
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < DEADLINE => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                warn!("{program} did not finish in time");
                return None;
            }
        }
    };
    if !status.success() || writer.is_some_and(|w| !w.join().unwrap_or(false)) {
        return None;
    }
    if input.is_some() {
        return Some(Vec::new());
    }
    out_rx
        .recv_timeout(DEADLINE)
        .ok()
        .filter(|b| b.len() <= MAX_CLIPBOARD_BYTES)
}

/// Ensure environment variables required for Wayland and X11 clipboard access are set.
/// When running under a systemd --user service, DISPLAY, WAYLAND_DISPLAY, or XAUTHORITY
/// may not have been imported into the service manager's environment.
pub fn ensure_display_env() {
    let uid = unsafe { libc::getuid() };

    // 1. Ensure XDG_RUNTIME_DIR is set
    let runtime_dir = match std::env::var("XDG_RUNTIME_DIR") {
        Ok(dir) if !dir.is_empty() => std::path::PathBuf::from(dir),
        _ => {
            let dir = format!("/run/user/{}", uid);
            let p = std::path::PathBuf::from(&dir);
            if p.exists() {
                std::env::set_var("XDG_RUNTIME_DIR", &dir);
                p
            } else {
                std::path::PathBuf::from(format!("/tmp/manguesechee-{}", uid))
            }
        }
    };

    // 2. Ensure WAYLAND_DISPLAY is set and valid
    let wayland_valid = std::env::var("WAYLAND_DISPLAY")
        .map(|name| runtime_dir.join(name).exists())
        .unwrap_or(false);

    if !wayland_valid {
        for i in 0..5 {
            let name = if i == 0 {
                "wayland-0".to_string()
            } else {
                format!("wayland-{}", i)
            };
            if runtime_dir.join(&name).exists() {
                info!("auto-detected WAYLAND_DISPLAY={name}");
                std::env::set_var("WAYLAND_DISPLAY", &name);
                break;
            }
        }
    }

    // 3. Ensure DISPLAY is set and valid
    let display_valid = std::env::var("DISPLAY")
        .map(|disp| {
            let socket_num = disp.trim_start_matches(':');
            std::path::Path::new(&format!("/tmp/.X11-unix/X{socket_num}")).exists()
        })
        .unwrap_or(false);

    if !display_valid {
        for i in 0..5 {
            let x_socket = format!("/tmp/.X11-unix/X{}", i);
            if std::path::Path::new(&x_socket).exists() {
                let disp = format!(":{}", i);
                info!("auto-detected DISPLAY={disp}");
                std::env::set_var("DISPLAY", &disp);
                break;
            }
        }
    }

    // 4. Ensure XAUTHORITY is set for X11 authentication
    if std::env::var("XAUTHORITY").is_err() {
        if let Some(home) = dirs::home_dir() {
            let xauth = home.join(".Xauthority");
            if xauth.exists() {
                std::env::set_var("XAUTHORITY", xauth.to_string_lossy().as_ref());
            }
        }
        if std::env::var("XAUTHORITY").is_err() && runtime_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&runtime_dir) {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    let name = file_name.to_string_lossy();
                    if name.starts_with("xauth_")
                        || name.ends_with(".xauth")
                        || name == "Xauthority"
                    {
                        std::env::set_var("XAUTHORITY", entry.path().to_string_lossy().as_ref());
                        break;
                    }
                }
            }
        }
    }
}

/// Classify data offered under a file-list type.
#[cfg(not(test))]
fn typed(text: String) -> Selection {
    match parse_clipboard_file_uris(&text) {
        Some(paths) => Selection::Files(paths),
        None => Selection::Text(text),
    }
}

/// Read the local selection across the available backends (wl-paste, arboard,
/// xclip, xsel). File-list types are asked for first, so that file manager
/// copies keep their meaning.
#[cfg(not(test))]
fn get_selection() -> Option<Selection> {
    if std::env::var("WAYLAND_DISPLAY").is_err() || std::env::var("DISPLAY").is_err() {
        ensure_display_env();
    }
    let paste = |program: &str, args: &[&str]| {
        run_helper(program, args, None)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|text| !text.is_empty())
    };
    let wayland =
        std::env::var("WAYLAND_DISPLAY").is_ok() || std::env::var("XDG_RUNTIME_DIR").is_ok();
    let x11 = std::env::var("DISPLAY").is_ok();
    const FILE_TYPES: [&str; 2] = ["text/uri-list", "x-special/gnome-copied-files"];

    if wayland {
        for mime in FILE_TYPES {
            if let Some(text) = paste("wl-paste", &["-t", mime, "--no-newline"]) {
                return Some(typed(text));
            }
        }
        if let Some(text) = paste("wl-paste", &["--no-newline"]) {
            return Some(Selection::Text(text));
        }
    }
    if x11 {
        for mime in FILE_TYPES {
            let args = ["-selection", "clipboard", "-t", mime, "-o"];
            if let Some(text) = paste("xclip", &args) {
                return Some(typed(text));
            }
        }
    }
    if let Ok(mut guard) = CLIPBOARD.lock() {
        if guard.is_none() {
            *guard = Clipboard::new().ok();
        }
        if let Some(cb) = guard.as_mut() {
            if let Ok(paths) = cb.get().file_list() {
                if !paths.is_empty() {
                    return Some(Selection::Files(paths));
                }
            }
            if let Ok(text) = cb.get_text() {
                if !text.is_empty() {
                    return Some(Selection::Text(text));
                }
            }
            // CRITICAL: Do NOT re-create `*guard = Clipboard::new().ok()` on Err!
            // In arboard/X11, cb holds ownership of the selection. Recreating Clipboard
            // closes the X11 connection window, destroying any active selection.
        }
    }
    if x11 {
        return paste("xclip", &["-selection", "clipboard", "-o"])
            .or_else(|| paste("xsel", &["--clipboard", "--output"]))
            .map(Selection::Text);
    }
    None
}

/// Write text into the local clipboard and keep it available for pasting across all applications.
#[cfg(not(test))]
fn write_text(text: &str) -> anyhow::Result<()> {
    ensure_display_env();
    let mut success = false;

    // 1. Persistent native arboard
    if let Ok(mut guard) = CLIPBOARD.lock() {
        if guard.is_none() {
            *guard = Clipboard::new().ok();
        }
        if let Some(cb) = guard.as_mut() {
            if cb.set_text(text).is_ok() {
                success = true;
            } else {
                *guard = Clipboard::new().ok();
                if let Some(cb) = guard.as_mut() {
                    success = cb.set_text(text).is_ok();
                }
            }
        }
    }

    // 2. Wayland native fallback via wl-copy
    // wl-copy forks into background and retains the selection across app switches
    let wayland =
        std::env::var("WAYLAND_DISPLAY").is_ok() || std::env::var("XDG_RUNTIME_DIR").is_ok();
    let wayland_copied = wayland && run_helper("wl-copy", &[], Some(text.as_bytes())).is_some();
    success |= wayland_copied;

    // 3. X11 fallback via xclip & xsel
    // CRITICAL: On Wayland sessions with Xwayland, running both wl-copy and xclip
    // simultaneously causes an Xwayland selection race that supersedes wl-copy.
    // Only invoke xclip/xsel if Wayland is not active or wl-copy was not successful.
    if !wayland_copied && std::env::var("DISPLAY").is_ok() {
        success |= run_helper("xclip", &["-selection", "clipboard"], Some(text.as_bytes()))
            .is_some()
            || run_helper("xsel", &["--clipboard", "--input"], Some(text.as_bytes())).is_some();
    }

    anyhow::ensure!(success, "failed to write clipboard via any backend");
    info!("local clipboard updated ({} bytes)", text.len());
    Ok(())
}

pub fn set_text(text: &str) -> anyhow::Result<()> {
    publish_locked(Selection::Text(text.to_owned()), || write_text(text))
}

#[cfg(test)]
pub static TEST_CLIPBOARD: Mutex<Option<Selection>> = Mutex::new(None);

#[cfg(test)]
fn write_text(text: &str) -> anyhow::Result<()> {
    *TEST_CLIPBOARD.lock().unwrap() = Some(Selection::Text(text.to_owned()));
    Ok(())
}

#[cfg(test)]
fn get_selection() -> Option<Selection> {
    TEST_CLIPBOARD.lock().unwrap().clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Selection {
        Selection::Text(s.into())
    }

    #[test]
    fn copy_with_sync_disabled_does_not_read() {
        let state: crate::ipc_server::SharedState = Default::default();
        state.lock().unwrap().clipboard_enabled = false;
        assert!(read_if_enabled::<Selection>(&state, || panic!("clipboard read")).is_none());
    }

    #[test]
    fn test_clipboard_rw() {
        let content = "manguesechee_unit_test_content";
        set_text(content).expect("set_text");
        assert_eq!(HUB.lock().unwrap().latest, Some(text(content)));
        assert_eq!(get_selection(), Some(text(content)));
    }

    #[test]
    fn each_machine_gets_each_change_once_and_no_echo() {
        let mut hub = Hub::default();
        let (to_b, mut b) = mpsc::channel(1);
        let (to_b_again, mut b2) = mpsc::channel(4);
        let (to_c, mut c) = mpsc::channel(1);
        hub.subscribe("B".into(), to_b);
        hub.subscribe("B".into(), to_b_again);
        hub.subscribe("C".into(), to_c);
        hub.observe(text("one"));
        hub.deliver();
        hub.deliver();
        assert_eq!(b.try_recv(), Ok(text("one")));
        assert!(b2.try_recv().is_err());
        assert_eq!(c.try_recv(), Ok(text("one")));
        hub.synced(text("remote"));
        hub.observe(text("remote"));
        hub.deliver();
        assert!(c.try_recv().is_err());
    }

    #[test]
    fn a_full_queue_is_retried_and_whitespace_is_a_change() {
        let mut hub = Hub::default();
        let (tx, mut rx) = mpsc::channel(1);
        hub.subscribe("B".into(), tx);
        hub.observe(text("x"));
        hub.deliver();
        hub.observe(text("x\n"));
        hub.deliver();
        assert_eq!(rx.try_recv(), Ok(text("x")));
        hub.deliver();
        assert_eq!(rx.try_recv(), Ok(text("x\n")));
    }

    #[test]
    fn size_limit_counts_utf8_bytes() {
        let exact = "é".repeat(MAX_CLIPBOARD_BYTES / 2);
        assert!(fits(&exact));
        assert!(!fits(&(exact + "a")));
        assert!(!fits(""));
    }
}
