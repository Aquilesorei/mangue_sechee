use anyhow::Context;
use manguesechee_core::config::{self, Config};
use manguesechee_core::ipc::{self, AgentEvent, GuiCommand, PeerInfo};
use manguesechee_core::protocol::Message;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tracing::{info, warn};

#[derive(Debug)]
pub struct AgentState {
    pub router: Option<crate::routing::Control>,
    /// Control session currently allowed to inject input on this machine.
    pub seat: Option<[u8; 32]>,
    /// Advances on Disconnect; connection attempts from before are void.
    pub epoch: u64,
    /// Signalled once the reply to `Shutdown` has been written.
    pub shutdown: Arc<tokio::sync::Notify>,
    /// Outgoing connection loops, by address, with their epoch.
    pub attempts: std::collections::HashMap<String, u64>,
    pub active_peer: Option<String>,
    pub sessions: crate::session::Sessions,
    pub local_name: String,
    pub local_display_name: String,
    pub connected_to: Option<String>,
    pub discovery: bool,
    pub discovery_changes: tokio::sync::watch::Sender<bool>,
    pub clipboard_enabled: bool,
    pub file_transfer_enabled: bool,
    pub tls_enabled: bool,
    pub cursor_locked: bool,
    pub is_forwarding: bool,
    pub last_error: Option<String>,
    pub topology_configured: bool,
    pub disconnect_requested: bool,
    pub edge_delay_ms: u32,
    pub peers: Vec<PeerInfo>,
    pub active_transfers: Vec<manguesechee_core::ipc::FileTransferInfo>,
    pub transfer_history: Vec<manguesechee_core::ipc::TransferHistoryEntry>,
}

impl Default for AgentState {
    fn default() -> Self {
        Self {
            router: None,
            seat: None,
            epoch: 0,
            shutdown: Default::default(),
            attempts: Default::default(),
            active_peer: None,
            sessions: Default::default(),
            local_name: String::new(),
            local_display_name: String::new(),
            connected_to: None,
            discovery: true,
            discovery_changes: tokio::sync::watch::channel(true).0,
            clipboard_enabled: true,
            file_transfer_enabled: true,
            tls_enabled: true,
            cursor_locked: false,
            is_forwarding: false,
            last_error: None,
            topology_configured: false,
            disconnect_requested: false,
            edge_delay_ms: 0,
            peers: Vec::new(),
            active_transfers: Vec::new(),
            transfer_history: Vec::new(),
        }
    }
}

pub type SharedState = Arc<Mutex<AgentState>>;

/// Proof that this is the only agent of the runtime directory.
pub struct PidGuard {
    /// Held for its lock, released on exit.
    _lock: std::fs::File,
}
impl PidGuard {
    /// Lock the instance before touching the PID file or the socket, so that a
    /// second agent can never remove the first one's.
    pub fn acquire() -> anyhow::Result<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let dir = ipc::runtime_dir();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        anyhow::ensure!(
            std::fs::metadata(&dir)?.uid() == unsafe { libc::getuid() },
            "runtime directory {} belongs to another user",
            dir.display()
        );
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("agent.lock"))?;
        anyhow::ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "another manguesechee-agent is already running"
        );
        let path = ipc::pid_file();
        std::fs::write(&path, std::process::id().to_string())
            .with_context(|| format!("write PID to {}", path.display()))?;
        Ok(Self { _lock: lock })
    }
}
impl Drop for PidGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(ipc::pid_file());
        let _ = std::fs::remove_file(ipc::socket_path());
    }
}

pub async fn run(
    state: SharedState,
    connect_tx: tokio::sync::mpsc::UnboundedSender<String>,
    broadcast_tx: tokio::sync::broadcast::Sender<manguesechee_core::protocol::Message>,
) -> anyhow::Result<()> {
    let path = ipc::socket_path();
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("bind Unix socket {}", path.display()))?;
    info!("IPC socket: {}", path.display());
    loop {
        let (stream, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        let connect_tx = connect_tx.clone();
        let broadcast_tx = broadcast_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, state, connect_tx, broadcast_tx).await {
                warn!("IPC client: {e}");
            }
        });
    }
}

async fn handle_client(
    stream: tokio::net::UnixStream,
    state: SharedState,
    connect_tx: tokio::sync::mpsc::UnboundedSender<String>,
    broadcast_tx: tokio::sync::broadcast::Sender<manguesechee_core::protocol::Message>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        stream.peer_cred()?.uid() == unsafe { libc::getuid() },
        "IPC user mismatch"
    );
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let event = match serde_json::from_str::<GuiCommand>(&line) {
            Ok(GuiCommand::SendFile { path }) => match send_file(path, &state, &mut writer).await {
                Ok(event) => event,
                Err(e) => AgentEvent::Error {
                    message: e.to_string(),
                },
            },
            Ok(cmd) => {
                let shutdown = matches!(cmd, GuiCommand::Shutdown);
                let event = handle_command(cmd, &state, &connect_tx, &broadcast_tx);
                if shutdown {
                    let mut resp = serde_json::to_string(&event)?;
                    resp.push('\n');
                    writer.write_all(resp.as_bytes()).await?;
                    state.lock().unwrap().shutdown.notify_one();
                    break;
                }
                event
            }
            Err(e) => AgentEvent::Error {
                message: e.to_string(),
            },
        };
        let mut resp = serde_json::to_string(&event)?;
        resp.push('\n');
        writer.write_all(resp.as_bytes()).await?;
    }
    Ok(())
}

async fn send_file(
    path: std::path::PathBuf,
    state: &SharedState,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
) -> anyhow::Result<AgentEvent> {
    let (peer, id) = {
        let s = state.lock().unwrap();
        anyhow::ensure!(
            s.file_transfer_enabled && s.clipboard_enabled,
            "file sharing disabled"
        );
        (
            s.connected_to.clone().context("no connected peer")?,
            uuid::Uuid::new_v4().to_string(),
        )
    };
    let (files, paths, total) = tokio::task::spawn_blocking(move || {
        anyhow::ensure!(
            path.is_absolute() && path.exists(),
            "file or directory does not exist"
        );
        crate::file_clipboard::collect_checked(&[path])
    })
    .await??;
    anyhow::ensure!(!files.is_empty(), "no transferable files");
    let limit = config::load()?.clipboard.background_limit_mb;
    anyhow::ensure!(
        total <= u64::from(limit) * 1024 * 1024,
        "file exceeds transfer limit"
    );
    let event = AgentEvent::TransferUpdate {
        transfer_id: id.clone(),
        peer: peer.clone(),
        received: false,
    };
    let mut bytes = serde_json::to_vec(&event)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    crate::file_transfer::send_background(&peer, &id, files, paths, total, state).await?;
    Ok(AgentEvent::TransferUpdate {
        transfer_id: id,
        peer,
        received: true,
    })
}

fn sync_peer_position(
    state: &SharedState,
    tx: &tokio::sync::broadcast::Sender<Message>,
    address: &str,
    position: &str,
) {
    let s = state.lock().unwrap();
    if let Some(peer) = s.sessions.live.values().find(|c| c.address == address) {
        let _ = tx.send(Message::TopologySync {
            target: peer.id.clone(),
            position: position.to_owned(),
        });
    }
}

fn error(e: impl std::fmt::Display) -> AgentEvent {
    AgentEvent::Error {
        message: e.to_string(),
    }
}

fn reply(result: anyhow::Result<()>) -> AgentEvent {
    match result {
        Ok(()) => AgentEvent::Ok,
        Err(e) => error(format!("{e:#}")),
    }
}

/// Persist a setting, then apply it to the running agent. Nothing changes if
/// it cannot be saved, and the disk is not touched under the state lock.
fn set(
    state: &SharedState,
    save: impl FnOnce(&mut Config),
    apply: impl FnOnce(&mut AgentState),
) -> anyhow::Result<()> {
    config::update(save)?;
    apply(&mut state.lock().unwrap());
    Ok(())
}

/// Move one peer to a grid cell, exchanging cells with its current occupant.
fn place(
    state: &SharedState,
    tx: &tokio::sync::broadcast::Sender<Message>,
    address: &str,
    cell: (i32, i32),
) -> anyhow::Result<()> {
    anyhow::ensure!(cell != (0, 0), "that cell is this computer");
    let moves = {
        let s = state.lock().unwrap();
        let target = match s.peers.iter().position(|p| p.address == address) {
            Some(i) => i,
            None if address.is_empty() && s.peers.len() == 1 => 0,
            None => anyhow::bail!("unknown peer '{address}'; name one peer"),
        };
        let from = (s.peers[target].grid_x, s.peers[target].grid_y);
        let mut moves = vec![(s.peers[target].clone(), cell)];
        moves.extend(
            s.peers
                .iter()
                .enumerate()
                .filter(|(i, p)| *i != target && (p.grid_x, p.grid_y) == cell)
                .map(|(_, p)| {
                    let free = if from == cell { (0, 0) } else { from };
                    (p.clone(), free)
                }),
        );
        // A legacy layout with a shared cell has no cell to give back.
        let mut used: Vec<_> = s.peers.iter().map(|p| (p.grid_x, p.grid_y)).collect();
        used.push(cell);
        for (_, to) in moves.iter_mut().filter(|(_, to)| *to == (0, 0)) {
            *to = config::free_cell(&used);
            used.push(*to);
        }
        moves
    };
    config::update(|cfg| {
        for (peer, (x, y)) in &moves {
            for p in cfg
                .peers
                .iter_mut()
                .filter(|p| p.id == peer.id || p.address.as_deref() == Some(peer.address.as_str()))
            {
                p.position = config::position_for_cell((*x, *y)).into();
                (p.grid_x, p.grid_y) = (Some(*x), Some(*y));
            }
        }
    })?;
    {
        let mut s = state.lock().unwrap();
        s.topology_configured = true;
        for (peer, (x, y)) in &moves {
            for p in s.peers.iter_mut().filter(|p| p.address == peer.address) {
                p.position = config::position_for_cell((*x, *y)).into();
                (p.grid_x, p.grid_y) = (*x, *y);
            }
        }
    }
    for (peer, cell) in &moves {
        sync_peer_position(state, tx, &peer.address, config::position_for_cell(*cell));
    }
    Ok(())
}

fn handle_command(
    cmd: GuiCommand,
    state: &SharedState,
    connect_tx: &tokio::sync::mpsc::UnboundedSender<String>,
    broadcast_tx: &tokio::sync::broadcast::Sender<Message>,
) -> AgentEvent {
    match cmd {
        GuiCommand::SendFile { .. } => error("streaming IPC required"),
        GuiCommand::DecidePairing { request, approve } => {
            reply(state.lock().unwrap().sessions.decide(&request, approve))
        }
        GuiCommand::GetStatus => {
            let s = state.lock().unwrap();
            AgentEvent::Status {
                active_peer: s.active_peer.clone(),
                pending_pairings: s
                    .sessions
                    .pending
                    .values()
                    .filter(|p| p.waiting())
                    .map(|p| p.info.clone())
                    .collect(),
                local_name: s.local_name.clone(),
                local_display_name: s.local_display_name.clone(),
                connected_to: s.connected_to.clone(),
                discovery: s.discovery,
                file_transfer_enabled: s.file_transfer_enabled,
                tls_enabled: s.tls_enabled,
                // Every published session is authenticated TLS.
                tls_active: !s.sessions.live.is_empty(),
                cursor_locked: s.cursor_locked,
                edge_delay_ms: s.edge_delay_ms,
                last_error: s.last_error.clone(),
                topology_configured: s.topology_configured,
                peers: s.peers.clone(),
                active_transfers: s.active_transfers.clone(),
                transfer_history: s.transfer_history.clone(),
            }
        }
        GuiCommand::Connect { address } => {
            let address = match manguesechee_network::connection::normalize_address(&address) {
                Ok(address) => address,
                Err(e) => return error(e),
            };
            info!("IPC: connect requested to {address}");
            let mut s = state.lock().unwrap();
            s.last_error = None;
            s.disconnect_requested = false;
            reply(
                connect_tx
                    .send(address)
                    .map_err(|_| anyhow::anyhow!("connection manager unavailable")),
            )
        }
        GuiCommand::Disconnect => {
            info!("IPC: disconnect requested");
            let mut s = state.lock().unwrap();
            // Voids every attempt still negotiating or sleeping.
            s.epoch += 1;
            s.attempts.clear();
            s.connected_to = None;
            s.topology_configured = false;
            s.disconnect_requested = true;
            s.seat = None;
            if let Some(router) = &s.router {
                let _ = router.send(crate::routing::Command::Release);
            }
            let _ = broadcast_tx.send(Message::Goodbye);
            s.sessions.live.clear();
            s.sessions.pending.clear();
            AgentEvent::Ok
        }
        GuiCommand::SetDiscovery { enabled } => reply(set(
            state,
            |c| c.network.discovery = enabled,
            |s| {
                s.discovery = enabled;
                s.discovery_changes.send_replace(enabled);
            },
        )),
        GuiCommand::SetClipboard { enabled } => reply(set(
            state,
            |c| c.clipboard.enabled = enabled,
            |s| {
                s.clipboard_enabled = enabled;
                let _ = broadcast_tx.send(Message::FileTransferStatus {
                    enabled: enabled && s.file_transfer_enabled,
                });
            },
        )),
        GuiCommand::SetFileTransfer { enabled } => {
            info!("IPC: set file transfer = {enabled}");
            reply(set(
                state,
                |c| c.clipboard.files_enabled = enabled,
                |s| {
                    s.file_transfer_enabled = enabled;
                    let _ = broadcast_tx.send(Message::FileTransferStatus {
                        enabled: enabled && s.clipboard_enabled,
                    });
                },
            ))
        }
        GuiCommand::SetTls { enabled: true } => AgentEvent::Ok,
        GuiCommand::SetTls { enabled: false } => error("TLS is required"),
        GuiCommand::SetCursorLock { locked } => {
            info!("IPC: set cursor lock = {locked}");
            reply(set(
                state,
                |c| c.input.cursor_locked = locked,
                |s| s.cursor_locked = locked,
            ))
        }
        GuiCommand::ToggleCursorLock => {
            let locked = !state.lock().unwrap().cursor_locked;
            info!("IPC: toggle cursor lock -> {locked}");
            reply(set(
                state,
                |c| c.input.cursor_locked = locked,
                |s| s.cursor_locked = locked,
            ))
        }
        GuiCommand::SwitchScreen => {
            if state
                .lock()
                .unwrap()
                .router
                .as_ref()
                .is_some_and(|r| r.send(crate::routing::Command::Switch).is_ok())
            {
                AgentEvent::Ok
            } else {
                error("input router unavailable")
            }
        }
        GuiCommand::SetEdgeResistance { delay_ms } => {
            info!("IPC: set edge resistance delay to {delay_ms} ms");
            reply(set(
                state,
                |c| c.input.switch_delay_ms = delay_ms,
                |s| s.edge_delay_ms = delay_ms,
            ))
        }
        GuiCommand::ForgetPeer { address } => {
            info!("IPC: forget peer at {address}");
            reply(forget_peer(state, &address))
        }
        GuiCommand::SyncTopology { address, position } => {
            info!("IPC: sync topology for {address}: {position}");
            let cell = match position.trim().to_lowercase().as_str() {
                "left" => (-1, 0),
                "right" => (1, 0),
                "above" | "top" => (0, 1),
                "below" | "bottom" => (0, -1),
                other => return error(format!("unknown position '{other}'")),
            };
            reply(place(state, broadcast_tx, &address, cell))
        }
        GuiCommand::SyncTopologyGrid {
            address,
            grid_x,
            grid_y,
        } => {
            info!("IPC: sync topology grid for {address}: ({grid_x}, {grid_y})");
            reply(place(state, broadcast_tx, &address, (grid_x, grid_y)))
        }
        GuiCommand::SetDisplayName { display_name } => {
            let clean = display_name.trim().to_string();
            if clean.is_empty() {
                return error("the name cannot be empty");
            }
            info!("IPC: update local display name to '{clean}'");
            reply(set(
                state,
                |c| c.device.display_name = clean.clone(),
                |s| {
                    s.local_display_name = clean.clone();
                    let _ = broadcast_tx.send(Message::IdentityUpdate {
                        name: s.local_name.clone(),
                        display_name: clean.clone(),
                    });
                },
            ))
        }
        GuiCommand::SetPeerDisplayName {
            address,
            display_name,
        } => {
            let clean = display_name.trim().to_string();
            info!("IPC: update peer display name for {address} to '{clean}'");
            reply(set(
                state,
                |c| {
                    for p in &mut c.peers {
                        if p.address.as_deref() == Some(address.as_str()) {
                            p.display_name = Some(clean.clone());
                        }
                    }
                },
                |s| {
                    for p in s.peers.iter_mut().filter(|p| p.address == address) {
                        p.display_name = clean.clone();
                    }
                },
            ))
        }
        GuiCommand::Shutdown => {
            info!("IPC: shutdown requested");
            AgentEvent::Ok
        }
    }
}

fn forget_peer(state: &SharedState, target: &str) -> anyhow::Result<()> {
    let ids = crate::session::forget(state, target)?;
    let gone = |id: &str, address: Option<&str>| {
        ids.iter().any(|i| i == id) || id == target || same_endpoint(address, target)
    };
    state
        .lock()
        .unwrap()
        .peers
        .retain(|p| !gone(&p.id, Some(&p.address)));
    config::update(|cfg| {
        cfg.peers.retain(|p| !gone(&p.id, p.address.as_deref()));
    })
}

/// A saved address may omit the default port that the interface sends back.
fn same_endpoint(saved: Option<&str>, target: &str) -> bool {
    use manguesechee_core::files::normalized;
    saved.is_some_and(|saved| {
        saved == target || normalized(saved).is_some_and(|a| Some(a) == normalized(target))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_address_without_a_port_can_be_forgotten() {
        assert!(same_endpoint(Some("10.0.0.1"), "10.0.0.1:24800"));
        assert!(!same_endpoint(Some("10.0.0.1:4800"), "10.0.0.1:24800"));
        assert!(!same_endpoint(None, "10.0.0.1:24800"));
    }

    #[test]
    fn invalid_topology_requests_change_nothing() {
        let state: SharedState = Default::default();
        for name in ["a", "b"] {
            let peer = PeerInfo::new(name, name, true, false, "right");
            state.lock().unwrap().peers.push(peer);
        }
        let (tx, _) = tokio::sync::broadcast::channel(4);
        assert!(place(&state, &tx, "", (-1, 0)).is_err());
        assert!(place(&state, &tx, "nobody", (-1, 0)).is_err());
        assert!(place(&state, &tx, "a", (0, 0)).is_err());
        assert!(!state.lock().unwrap().topology_configured);
    }
}
