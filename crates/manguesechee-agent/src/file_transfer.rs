use crate::file_clipboard;
use crate::ipc_server::SharedState;
use anyhow::{ensure, Context};
use manguesechee_core::ipc::{FileTransferInfo, TransferHistoryEntry};
use manguesechee_core::protocol::{FileInfo, Message};
use manguesechee_network::transport::{TcpSender, TcpTransport, Transport};
use rustix::fs::{mkdirat, openat, Mode, OFlags};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use tracing::{info, warn};

pub const CHUNK_SIZE: usize = 64 * 1024;

struct Entry {
    path: PathBuf,
    size: u64,
    received: u64,
}

// Walk relative to directory descriptors so symlink substitution cannot
// redirect a chunk outside the private staging directory.
fn open_entry(root: &File, path: &Path, create: bool) -> anyhow::Result<File> {
    let mut dir = root.try_clone()?;
    let mut parts = path.components().peekable();
    while let Some(component) = parts.next() {
        let Component::Normal(name) = component else {
            anyhow::bail!("invalid file path");
        };
        if parts.peek().is_none() {
            let flags = if create {
                OFlags::CREATE | OFlags::EXCL
            } else {
                OFlags::APPEND
            };
            return Ok(openat(
                &dir,
                name,
                flags | OFlags::NOFOLLOW | OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )?
            .into());
        }
        if create {
            match mkdirat(&dir, name, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
        }
        dir = openat(
            &dir,
            name,
            OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
    }
    anyhow::bail!("empty path")
}

struct ActiveReceiver {
    staging: tempfile::TempDir,
    root: File,
    entries: Vec<Entry>,
    tops: Vec<PathBuf>,
    total: u64,
    name: String,
    bytes_received: u64,
}

impl ActiveReceiver {
    fn new(base: &Path, files: Vec<FileInfo>, total: u64, limit: u64) -> anyhow::Result<Self> {
        ensure!(
            !files.is_empty() && files.len() <= 8192,
            "invalid file count"
        );
        ensure!(
            files.iter().try_fold(0u64, |a, f| a.checked_add(f.size)) == Some(total)
                && total <= limit,
            "invalid transfer size"
        );
        let staging = tempfile::Builder::new()
            .prefix(".incoming-")
            .tempdir_in(base)?;
        let root = File::open(staging.path())?;
        let name = files[0].filename.clone();
        let mut entries = Vec::new();
        let mut tops = Vec::new();
        let mut seen = HashSet::new();
        for f in files {
            let path = PathBuf::from(f.relative_path.unwrap_or(f.filename));
            ensure!(
                path.components().all(|c| matches!(c, Component::Normal(_))),
                "invalid file path"
            );
            let first = path.components().next().context("empty path")?.as_os_str();
            if seen.insert(first.to_owned()) {
                tops.push(PathBuf::from(first));
            }
            open_entry(&root, &path, true)?;
            entries.push(Entry {
                path,
                size: f.size,
                received: 0,
            });
        }
        Ok(Self {
            staging,
            root,
            entries,
            total,
            name,
            tops,
            bytes_received: 0,
        })
    }
    fn write_chunk(&mut self, index: usize, offset: u64, data: &[u8]) -> anyhow::Result<()> {
        let file = self.entries.get_mut(index).context("invalid file index")?;
        ensure!(
            offset == file.received
                && !data.is_empty()
                && data.len() <= CHUNK_SIZE
                && data.len() as u64 <= file.size - offset,
            "invalid chunk offset or length"
        );
        open_entry(&self.root, &file.path, false)?.write_all(data)?;
        file.received += data.len() as u64;
        self.bytes_received += data.len() as u64;
        Ok(())
    }
    fn finish(self, publish: impl FnOnce(&[PathBuf]) -> anyhow::Result<()>) -> anyhow::Result<()> {
        ensure!(
            self.entries.iter().all(|e| e.size == e.received),
            "incomplete files"
        );
        let parent = self
            .staging
            .path()
            .parent()
            .context("missing staging parent")?;
        let completed = parent.join(format!("received-{}", uuid::Uuid::new_v4()));
        std::fs::rename(self.staging.path(), &completed)?;
        let paths: Vec<_> = self.tops.iter().map(|top| completed.join(top)).collect();
        if let Err(e) = publish(&paths) {
            let _ = std::fs::remove_dir_all(completed);
            return Err(e);
        }
        Ok(())
    }
}

struct Progress {
    id: String,
    state: SharedState,
}

impl Progress {
    fn start(
        id: &str,
        name: &str,
        total: u64,
        receiving: bool,
        state: &SharedState,
    ) -> anyhow::Result<Self> {
        let mut s = state.lock().unwrap();
        ensure!(
            s.active_transfers.len() < 32
                && !s.active_transfers.iter().any(|t| t.transfer_id == id),
            "too many or duplicate transfers"
        );
        s.active_transfers.push(FileTransferInfo {
            transfer_id: id.into(),
            filename: name.into(),
            bytes_transferred: 0,
            total_bytes: total,
            is_receiving: receiving,
        });
        Ok(Self {
            id: id.into(),
            state: state.clone(),
        })
    }
    fn update(&self, bytes: u64) {
        if let Some(t) = self
            .state
            .lock()
            .unwrap()
            .active_transfers
            .iter_mut()
            .find(|t| t.transfer_id == self.id)
        {
            t.bytes_transferred = bytes;
        }
    }
    fn completed(&self, filename: String, total_bytes: u64, is_receiving: bool) {
        let mut state = self.state.lock().unwrap();
        state.transfer_history.insert(
            0,
            TransferHistoryEntry {
                filename,
                total_bytes,
                is_receiving,
                completed_at: current_timestamp(),
            },
        );
        state.transfer_history.truncate(15);
    }
}
impl Drop for Progress {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap()
            .active_transfers
            .retain(|t| t.transfer_id != self.id);
    }
}

#[derive(Default)]
pub struct FileReceiver {
    active: HashMap<String, (ActiveReceiver, Progress)>,
}

impl FileReceiver {
    pub fn handle_offer(
        &mut self,
        id: String,
        files: Vec<FileInfo>,
        total: u64,
        background: bool,
        state: &SharedState,
    ) -> anyhow::Result<()> {
        ensure!(
            state.lock().unwrap().clipboard_enabled,
            "clipboard disabled"
        );
        let limits = manguesechee_core::config::load()?.clipboard;
        let limit = if background {
            limits.background_limit_mb
        } else {
            limits.fast_limit_mb
        };
        let progress = Progress::start(
            &id,
            files.first().context("empty offer")?.filename.as_str(),
            total,
            true,
            state,
        )?;
        let receiver = ActiveReceiver::new(
            &file_clipboard::staging_base()?,
            files,
            total,
            u64::from(limit) * 1024 * 1024,
        )?;
        self.active.insert(id, (receiver, progress));
        Ok(())
    }
    pub fn handle_chunk(
        &mut self,
        id: &str,
        index: usize,
        offset: u64,
        data: &[u8],
        state: &SharedState,
    ) -> anyhow::Result<()> {
        ensure!(
            state.lock().unwrap().file_transfer_enabled,
            "transfer disabled"
        );
        let (receiver, progress) = self.active.get_mut(id).context("unknown transfer")?;
        if let Err(e) = receiver.write_chunk(index, offset, data) {
            self.active.remove(id);
            return Err(e);
        }
        progress.update(receiver.bytes_received);
        Ok(())
    }
    pub fn handle_done(&mut self, id: &str, state: &SharedState) -> anyhow::Result<()> {
        let (receiver, progress) = self.active.remove(id).context("unknown transfer")?;
        ensure!(
            state.lock().unwrap().file_transfer_enabled,
            "transfer disabled"
        );
        let name = receiver.name.clone();
        let total = receiver.total;
        ensure!(
            state.lock().unwrap().clipboard_enabled,
            "clipboard disabled"
        );
        receiver.finish(file_clipboard::set_file_clipboard)?;
        progress.completed(name.clone(), total, true);
        file_clipboard::clean_old_staged_dirs();
        file_clipboard::show_notification("Manguesechee", &format!("Ready to paste: {name}"));
        Ok(())
    }
}
static LAST_PREMATURE_NOTIF: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Checks if any file transfer is currently being received.
/// If so, shows a desktop notification informing the user of the progress percentage.
/// Rate-limited to once every 2 seconds.
pub fn notify_premature_paste_if_transferring(ipc_state: &SharedState) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = LAST_PREMATURE_NOTIF.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < 2 {
        return;
    }

    let s = ipc_state.lock().unwrap();
    if let Some(active) = s.active_transfers.iter().find(|t| t.is_receiving) {
        LAST_PREMATURE_NOTIF.store(now, std::sync::atomic::Ordering::Relaxed);
        let pct = if active.total_bytes > 0 {
            ((active.bytes_transferred as f64 / active.total_bytes as f64) * 100.0) as u32
        } else {
            0
        };
        let body = format!(
            "⏳ Transfert en cours ({}%) — veuillez patienter avant de coller !",
            pct.min(99)
        );
        file_clipboard::show_notification("Manguesechee", &body);
    }
}

/// Send files <= 15 MB inline over the primary connection.
pub async fn send_fast_transfer(
    transfer_id: String,
    files: Vec<FileInfo>,
    disk_paths: Vec<PathBuf>,
    total_size: u64,
    sender: &mut TcpSender,
    acknowledgments: &mut tokio::sync::mpsc::Receiver<String>,
    ipc_state: &SharedState,
) -> anyhow::Result<()> {
    let first_name = files
        .first()
        .map(|f| f.filename.clone())
        .unwrap_or_else(|| "files".into());
    info!(
        "sending fast-path files: '{first_name}' ({} bytes)",
        total_size
    );

    let size_str = file_clipboard::format_bytes(total_size);
    let start_msg = if files.len() == 1 {
        format!("📤 Envoi de '{first_name}' ({size_str})…")
    } else {
        format!("📤 Envoi de {} fichiers ({size_str})…", files.len())
    };
    file_clipboard::show_notification("Manguesechee", &start_msg);

    let progress = Progress::start(&transfer_id, &first_name, total_size, false, ipc_state)?;
    sender
        .send(&Message::FileTransferOffer {
            transfer_id: transfer_id.clone(),
            files: files.clone(),
            total_size,
            is_background: false,
        })
        .await?;

    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut total_sent = 0u64;

    for (idx, path) in disk_paths.iter().enumerate() {
        let mut f = File::open(path)?;
        let mut offset = 0u64;
        let file_len = f.metadata()?.len();

        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let is_last = offset + (n as u64) >= file_len;
            sender
                .send(&Message::FileTransferChunk {
                    transfer_id: transfer_id.clone(),
                    file_index: idx,
                    offset,
                    data: buf[..n].to_vec(),
                    is_last_chunk: is_last,
                })
                .await?;

            offset += n as u64;
            total_sent += n as u64;

            {
                let mut s = ipc_state.lock().unwrap();
                if let Some(t) = s
                    .active_transfers
                    .iter_mut()
                    .find(|t| t.transfer_id == transfer_id)
                {
                    t.bytes_transferred = total_sent;
                }
            }

            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    sender
        .send(&Message::FileTransferDone {
            transfer_id: transfer_id.clone(),
        })
        .await?;

    let confirmed =
        tokio::time::timeout(std::time::Duration::from_secs(30), acknowledgments.recv()).await?;
    ensure!(
        confirmed.as_deref() == Some(&transfer_id),
        "missing file acknowledgment"
    );
    progress.completed(first_name.clone(), total_size, false);
    info!("fast-path file transfer completed ({} bytes)", total_size);
    let done_msg = if files.len() == 1 {
        format!("✅ Envoi terminé : '{first_name}'")
    } else {
        format!("✅ Envoi terminé de {} fichiers", files.len())
    };
    file_clipboard::show_notification("Manguesechee", &done_msg);
    Ok(())
}

/// Spawns a dedicated background task to stream files > 15 MB over a secondary TCP connection.
pub fn spawn_background_sender(
    peer_addr: String,
    files: Vec<FileInfo>,
    disk_paths: Vec<PathBuf>,
    total_size: u64,
    ipc_state: SharedState,
) {
    let transfer_id = uuid::Uuid::new_v4().to_string();
    let first_name = files
        .first()
        .map(|f| f.filename.clone())
        .unwrap_or_else(|| "files".into());
    info!(
        "spawning dedicated background file sender for '{first_name}' ({} bytes) to {peer_addr}",
        total_size
    );

    let size_str = file_clipboard::format_bytes(total_size);
    let start_msg = if files.len() == 1 {
        format!("📤 Envoi de '{first_name}' ({size_str})…")
    } else {
        format!("📤 Envoi de {} fichiers ({size_str})…", files.len())
    };
    file_clipboard::show_notification("Manguesechee", &start_msg);

    let first_name_done = first_name.clone();
    let files_count = files.len();
    tokio::spawn(async move {
        {
            let mut s = ipc_state.lock().unwrap();
            s.active_transfers.push(FileTransferInfo {
                transfer_id: transfer_id.clone(),
                filename: first_name.clone(),
                bytes_transferred: 0,
                total_bytes: total_size,
                is_receiving: false,
            });
        }

        let result: anyhow::Result<()> = async {
            let (ticket, name) = {
                let state = ipc_state.lock().unwrap();
                let (ticket, _) = state
                    .sessions
                    .live
                    .iter()
                    .find(|(_, c)| c.address == peer_addr)
                    .context("no active control session")?;
                (*ticket, state.local_name.clone())
            };
            let mut transport = manguesechee_network::connect(&peer_addr).await?;
            crate::session::client_tls(&mut transport, &name).await?;
            let _guard = crate::session::attach_file(&ipc_state, ticket, &transport)?;
            transport
                .send(&Message::FileSession {
                    transfer_id: transfer_id.clone(),
                    ticket,
                })
                .await?;
            run_background_stream(
                &mut transport,
                transfer_id.clone(),
                files,
                disk_paths,
                total_size,
                &ipc_state,
            )
            .await
        }
        .await;
        let stream_ok = result.is_ok();
        if let Err(e) = result {
            warn!("background file transfer failed: {e:#}");
        }
        let mut s = ipc_state.lock().unwrap();
        s.active_transfers.retain(|t| t.transfer_id != transfer_id);
        if stream_ok {
            let done_msg = if files_count == 1 {
                format!("✅ Envoi terminé : '{first_name_done}'")
            } else {
                format!("✅ Envoi terminé de {files_count} fichiers")
            };
            file_clipboard::show_notification("Manguesechee", &done_msg);

            s.transfer_history.insert(
                0,
                TransferHistoryEntry {
                    filename: first_name,
                    total_bytes: total_size,
                    completed_at: current_timestamp(),
                    is_receiving: false,
                },
            );
            if s.transfer_history.len() > 15 {
                s.transfer_history.truncate(15);
            }
        }
    });
}

async fn run_background_stream(
    transport: &mut TcpTransport,
    transfer_id: String,
    files: Vec<FileInfo>,
    disk_paths: Vec<PathBuf>,
    total_size: u64,
    ipc_state: &SharedState,
) -> anyhow::Result<()> {
    // 2. Offer
    transport
        .send(&Message::FileTransferOffer {
            transfer_id: transfer_id.clone(),
            files,
            total_size,
            is_background: true,
        })
        .await?;

    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut total_sent = 0u64;

    // 3. Stream chunks
    for (idx, path) in disk_paths.iter().enumerate() {
        let mut f = File::open(path)?;
        let mut offset = 0u64;
        let file_len = f.metadata()?.len();

        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let is_last = offset + (n as u64) >= file_len;
            transport
                .send(&Message::FileTransferChunk {
                    transfer_id: transfer_id.clone(),
                    file_index: idx,
                    offset,
                    data: buf[..n].to_vec(),
                    is_last_chunk: is_last,
                })
                .await?;

            offset += n as u64;
            total_sent += n as u64;

            {
                let mut s = ipc_state.lock().unwrap();
                if let Some(t) = s
                    .active_transfers
                    .iter_mut()
                    .find(|t| t.transfer_id == transfer_id)
                {
                    t.bytes_transferred = total_sent;
                }
            }

            // Pace transmission to prevent bufferbloat and Wi-Fi congestion.
            // 64 KiB every 2 ms (~32 MB/s) leaves network queues free for real-time mouse/keyboard packets.
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }

    transport
        .send(&Message::FileTransferDone {
            transfer_id: transfer_id.clone(),
        })
        .await?;
    ensure!(
        matches!(tokio::time::timeout(std::time::Duration::from_secs(30),transport.receive()).await??, Message::FileReceived {transfer_id:id} if id==transfer_id),
        "missing file acknowledgment"
    );
    info!("background stream finished ({} bytes)", total_size);
    Ok(())
}

/// Handler for an incoming dedicated secondary data socket.
pub async fn handle_incoming_file_channel(
    mut transport: TcpTransport,
    init_transfer_id: String,
    ipc_state: SharedState,
) -> anyhow::Result<()> {
    if !ipc_state.lock().unwrap().file_transfer_enabled {
        warn!("incoming file channel for transfer {init_transfer_id} rejected — file transfer disabled");
        return Ok(());
    }
    let mut receiver = FileReceiver::default();
    let Message::FileTransferOffer {
        transfer_id,
        files,
        total_size,
        is_background: true,
    } = transport.receive().await?
    else {
        anyhow::bail!("expected a background offer");
    };
    ensure!(transfer_id == init_transfer_id, "file channel ID mismatch");
    receiver.handle_offer(transfer_id.clone(), files, total_size, true, &ipc_state)?;
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(30), transport.receive())
            .await??
        {
            Message::FileTransferChunk {
                transfer_id: id,
                file_index,
                offset,
                data,
                ..
            } if id == transfer_id => {
                receiver.handle_chunk(&id, file_index, offset, &data, &ipc_state)?
            }
            Message::FileTransferDone { transfer_id: id } if id == transfer_id => {
                receiver.handle_done(&transfer_id, &ipc_state)?;
                transport
                    .send(&Message::FileReceived { transfer_id })
                    .await?;
                break;
            }
            _ => anyhow::bail!("unexpected message on file channel"),
        }
    }
    Ok(())
}

fn current_timestamp() -> String {
    let now = std::time::SystemTime::now();
    let since = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let hours = (since / 3600) % 24;
    let minutes = (since / 60) % 60;
    let seconds = since % 60;
    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(path: &str, size: u64) -> FileInfo {
        FileInfo {
            filename: "file".into(),
            relative_path: Some(path.into()),
            size,
        }
    }

    #[test]
    fn publishes_complete_tree_including_empty_files() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let mut recv = ActiveReceiver::new(
            base.path(),
            vec![entry("folder/a", 3), entry("folder/b", 0)],
            3,
            3,
        )?;
        recv.write_chunk(0, 0, b"abc")?;
        recv.finish(|paths| {
            assert_eq!(paths.len(), 1);
            assert_eq!(std::fs::read(paths[0].join("a"))?, b"abc");
            assert_eq!(std::fs::metadata(paths[0].join("b"))?.len(), 0);
            Ok(())
        })
    }
    #[test]
    fn interrupted_or_invalid_files_never_publish() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        assert!(ActiveReceiver::new(base.path(), vec![entry("../outside", 1)], 1, 1).is_err());
        assert!(ActiveReceiver::new(base.path(), vec![entry("a", 2)], 2, 1).is_err());
        let mut recv = ActiveReceiver::new(base.path(), vec![entry("a", 2)], 2, 2)?;
        assert!(recv.write_chunk(0, 1, b"x").is_err());
        assert!(recv.write_chunk(0, 0, b"abc").is_err());
        recv.write_chunk(0, 0, b"x")?;
        assert!(recv
            .finish(|_| panic!("incomplete tree published"))
            .is_err());
        assert_eq!(std::fs::read_dir(base.path())?.count(), 0);
        Ok(())
    }
    #[test]
    fn refuses_symlinks_in_staging() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let root = File::open(base.path())?;
        std::os::unix::fs::symlink(base.path(), base.path().join("link"))?;
        assert!(open_entry(&root, Path::new("link/a"), true).is_err());
        Ok(())
    }
}
