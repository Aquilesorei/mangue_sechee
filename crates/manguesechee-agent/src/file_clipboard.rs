use anyhow::Context;
use manguesechee_core::protocol::FileInfo;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use tracing::info;

pub use manguesechee_core::files::path_to_file_uri;

/// Decode percent-encoded URI strings (e.g. `%20` -> space).
pub fn percent_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let s_bytes = s.as_bytes();
    let mut i = 0;
    while i < s_bytes.len() {
        if s_bytes[i] == b'%' && i + 2 < s_bytes.len() {
            if let Ok(b) = u8::from_str_radix(
                std::str::from_utf8(&s_bytes[i + 1..i + 3]).unwrap_or(""),
                16,
            ) {
                bytes.push(b);
                i += 3;
                continue;
            }
        }
        bytes.push(s_bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).to_string()
}

/// Detect and extract local file paths if the clipboard text represents copied files.
/// Accepts:
/// - RFC 2483 file URIs (`file:///path` or `file://localhost/path`), percent-encoded or unencoded
/// - Raw absolute filesystem paths (`/path/to/file`) from modern desktop environments
/// - GNOME/Nautilus clipboard headers (`copy\n...`, `cut\n...`)
/// Returns None if the text does not represent valid existing local files.
pub fn parse_clipboard_file_uris(text: &str) -> Option<Vec<PathBuf>> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    let mut paths = Vec::new();
    for line in lines {
        if line == "copy" || line == "cut" {
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        // Strip surrounding quotes if present (e.g. "/path/to/file")
        let line_clean = line.trim_matches(|c| c == '"' || c == '\'');

        if let Some(stripped) = line_clean.strip_prefix("file://") {
            let without_host = if let Some(after_localhost) = stripped.strip_prefix("localhost") {
                after_localhost
            } else {
                stripped
            };
            let decoded = percent_decode(without_host);
            let path = PathBuf::from(decoded);
            if path.exists() {
                paths.push(path);
            } else {
                // If a referenced path does not exist, treat as regular text
                return None;
            }
        } else if line_clean.starts_with('/') {
            let path = PathBuf::from(line_clean);
            if path.exists() {
                paths.push(path);
            } else {
                return None;
            }
        } else {
            // Line does not match any file or URI pattern
            return None;
        }
    }

    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

/// Recursively gather file entries and total size for file transfer.
pub fn collect_checked(paths: &[PathBuf]) -> anyhow::Result<(Vec<FileInfo>, Vec<PathBuf>, u64)> {
    fn visit(
        path: &Path,
        relative: &Path,
        files: &mut Vec<FileInfo>,
        disk: &mut Vec<PathBuf>,
        total: &mut u64,
    ) -> anyhow::Result<()> {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Ok(());
        }
        anyhow::ensure!(files.len() < 8192, "too many transfer entries");
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("unsupported filename")?;
        let relative_path = relative.to_str().context("unsupported filename")?;
        let size = if metadata.is_dir() { 0 } else { metadata.len() };
        *total = total.checked_add(size).context("size overflow")?;
        files.push(FileInfo {
            is_directory: metadata.is_dir(),
            filename: name.into(),
            size,
            relative_path: Some(relative_path.into()),
        });
        disk.push(path.to_owned());
        if metadata.is_dir() {
            for child in std::fs::read_dir(path)? {
                let child = child?;
                visit(
                    &child.path(),
                    &relative.join(child.file_name()),
                    files,
                    disk,
                    total,
                )?;
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    let mut disk = Vec::new();
    let mut total = 0;
    let mut used = std::collections::HashSet::new();
    for path in paths {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("missing filename")?;
        let mut unique = name.to_owned();
        let mut copy = 1;
        while !used.insert(unique.clone()) {
            copy += 1;
            unique = match name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()) {
                Some((stem, ext)) => format!("{stem} ({copy}).{ext}"),
                None => format!("{name} ({copy})"),
            };
        }
        visit(path, Path::new(&unique), &mut files, &mut disk, &mut total)?;
    }
    Ok((files, disk, total))
}

/// Get destination directory in user cache for receiving files.
pub fn staging_base() -> anyhow::Result<PathBuf> {
    let base = dirs::cache_dir()
        .ok_or_else(|| anyhow::anyhow!("no user cache directory"))?
        .join("manguesechee/staged");
    std::fs::create_dir_all(&base)?;
    Ok(base)
}

/// Partial receptions left by a process that was killed.
pub fn remove_interrupted_receives() {
    let entries = staging_base().ok().and_then(|b| std::fs::read_dir(b).ok());
    for entry in entries.into_iter().flatten().flatten() {
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".incoming-")
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub fn clean_old_staged_dirs(keep: &Path) {
    let Some(base) = keep.parent() else {
        return;
    };
    if let Ok(entries) = std::fs::read_dir(base) {
        let mut dirs: Vec<_> = entries
            .flatten()
            .filter(|e| {
                e.file_name().as_encoded_bytes().starts_with(b"received-")
                    && e.path().is_dir()
                    && e.path() != keep
            })
            .collect();
        // Keep up to 5 most recent transfer dirs, `keep` included
        if dirs.len() > 4 {
            dirs.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
            for entry in dirs.iter().take(dirs.len() - 4) {
                if let Err(e) = std::fs::remove_dir_all(entry.path()) {
                    tracing::warn!("cannot remove {}: {e}", entry.path().display());
                }
            }
        }
    }
}

/// Set the local clipboard to point to local staged files so Nautilus/Dolphin/COSMIC paste them.
/// Publish received files as a file selection, never as text.
pub fn set_file_clipboard(paths: &[PathBuf]) -> anyhow::Result<()> {
    crate::clipboard::publish_locked(crate::clipboard::Selection::Files(paths.to_vec()), || {
        write_file_clipboard(paths)
    })
}

#[cfg(test)]
fn write_file_clipboard(paths: &[PathBuf]) -> anyhow::Result<()> {
    *crate::clipboard::TEST_CLIPBOARD.lock().unwrap() =
        Some(crate::clipboard::Selection::Files(paths.to_vec()));
    Ok(())
}
#[cfg(not(test))]
fn write_file_clipboard(paths: &[PathBuf]) -> anyhow::Result<()> {
    crate::clipboard::ensure_display_env();

    let mut uri_list = String::new();
    for p in paths {
        let uri = path_to_file_uri(p);
        uri_list.push_str(&uri);
        uri_list.push_str("\r\n");
    }

    let bytes = Some(uri_list.as_bytes());
    let wayland =
        std::env::var("WAYLAND_DISPLAY").is_ok() || std::env::var("XDG_RUNTIME_DIR").is_ok();
    let mut success = wayland
        && crate::clipboard::run_helper("wl-copy", &["-t", "text/uri-list"], bytes).is_some();

    // CRITICAL: NEVER run xclip if wl-copy succeeded!
    // In Wayland sessions with Xwayland (like Pop!_OS and Fedora), running xclip
    // makes Xwayland claim the Wayland clipboard, terminating wl-copy and advertising
    // text/plain to native Wayland apps, which causes COSMIC Files and Dolphin
    // to paste a text file instead of the actual file!
    if !success && std::env::var("DISPLAY").is_ok() {
        success = crate::clipboard::run_helper(
            "xclip",
            &["-selection", "clipboard", "-t", "text/uri-list"],
            bytes,
        )
        .is_some();
    }

    // CRITICAL: If wl-copy or xclip succeeded, return immediately!
    // NEVER call crate::clipboard::set_text(&uri_list) when wl-copy / xclip succeeds.
    // In Wayland and X11, calling set_text creates a new text/plain clipboard selection
    // which immediately overwrites and terminates the text/uri-list data source, causing
    // COSMIC Files and Dolphin to paste a text file instead of the actual file!
    if success {
        info!("local file clipboard set ({} files)", paths.len());
        Ok(())
    } else {
        anyhow::bail!("failed to set file clipboard via wl-copy or xclip")
    }
}

/// Show desktop notification using standard `notify-send`.
#[cfg(test)]
pub fn show_notification(_: &str, _: &str) {}
#[cfg(not(test))]
pub fn show_notification(title: &str, body: &str) {
    if let Ok(mut child) = std::process::Command::new("notify-send")
        .args(["-a", "Manguesechee", "-i", "manguesechee", title, body])
        .spawn()
    {
        // Reap it, without waiting for the notification service here.
        std::thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_to_file_uri() {
        let path = Path::new("/home/user/test.txt");
        assert_eq!(path_to_file_uri(path), "file:///home/user/test.txt");

        let space_path = Path::new("/home/user/my test file.png");
        assert_eq!(
            path_to_file_uri(space_path),
            "file:///home/user/my%20test%20file.png"
        );
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(
            percent_decode("/home/user/my%20file.txt"),
            "/home/user/my file.txt"
        );
        assert_eq!(percent_decode("%2Ftmp%2Ftest"), "/tmp/test");
    }

    #[test]
    fn test_parse_clipboard_file_uris() {
        let temp_path =
            std::env::temp_dir().join(format!("mangue_test_{}.txt", std::process::id()));
        std::fs::write(&temp_path, "hello").unwrap();
        let path_str = temp_path.to_str().unwrap();

        // Standard RFC 2483 URI
        let uri_text = format!("file://{path_str}\r\n");
        let parsed = parse_clipboard_file_uris(&uri_text);
        assert!(parsed.is_some());
        assert_eq!(parsed.unwrap()[0], PathBuf::from(path_str));

        // Raw path
        let raw_text = format!("{path_str}\n");
        let parsed_raw = parse_clipboard_file_uris(&raw_text);
        assert!(parsed_raw.is_some());
        assert_eq!(parsed_raw.unwrap()[0], PathBuf::from(path_str));

        // Non-existent path
        let fake = "file:///nonexistent/path/for/sure/12345.txt";
        assert!(parse_clipboard_file_uris(fake).is_none());

        // Plain text
        let text = "just some random text without paths";
        assert!(parse_clipboard_file_uris(text).is_none());

        let _ = std::fs::remove_file(temp_path);
    }

    #[test]
    fn same_basenames_are_renamed() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut paths = Vec::new();
        for dir in ["a", "b"] {
            std::fs::create_dir(root.path().join(dir))?;
            paths.push(root.path().join(dir).join("note.txt"));
            std::fs::write(paths.last().unwrap(), dir)?;
        }
        let (files, ..) = collect_checked(&paths)?;
        let names: Vec<_> = files
            .iter()
            .filter_map(|f| f.relative_path.clone())
            .collect();
        assert_eq!(names, ["note.txt", "note (2).txt"]);
        Ok(())
    }

    #[test]
    fn retention_never_removes_the_published_delivery() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        // The published delivery is the oldest directory by modification time.
        let keep = base.path().join("received-keep");
        std::fs::create_dir(&keep)?;
        for i in 0..6 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            std::fs::create_dir(base.path().join(format!("received-{i}")))?;
        }
        clean_old_staged_dirs(&keep);
        assert!(keep.is_dir());
        assert_eq!(std::fs::read_dir(base.path())?.count(), 5);
        Ok(())
    }
}
