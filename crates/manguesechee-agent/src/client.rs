use manguesechee_core::events::InputEvent;
use manguesechee_core::protocol::{Edge, Message};

use manguesechee_input::{KeyboardCapture, MouseCapture};
use manguesechee_network::transport::TcpReceiver;
use manguesechee_network::{connect, TcpTransport, Transport};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::clipboard;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
enum InboundSignal {
    ReturnControl(Edge, Option<f32>),
    Pong,
    Disconnected(String),
}

struct PeerConnectedGuard {
    ipc_state: crate::ipc_server::SharedState,
    addr: String,
}

impl Drop for PeerConnectedGuard {
    fn drop(&mut self) {
        let mut s = self.ipc_state.lock().unwrap();
        for p in &mut s.peers {
            if p.address == self.addr {
                p.connected = false;
            }
        }
        if s.connected_to.as_deref() == Some(&self.addr) {
            s.connected_to = s
                .peers
                .iter()
                .find(|p| p.connected)
                .map(|p| p.address.clone());
            s.topology_configured = false;
            s.tls_active = false;
        }
    }
}

#[derive(Debug, Clone)]
struct PeerIdentity {
    name: String,
    id: String,
    display_name: String,
}

async fn exchange_identity(
    transport: &mut TcpTransport,
    local_name: &str,
    local_id: &str,
    local_display_name: &str,
    local_port: u16,
) -> anyhow::Result<PeerIdentity> {
    transport
        .send(&Message::ControlIdentity {
            port: local_port,
            name: local_name.to_string(),
            id: local_id.to_string(),
            display_name: Some(local_display_name.to_string()),
        })
        .await?;

    match transport.receive().await? {
        Message::ControlIdentity {
            name,
            id,
            display_name,
            ..
        } => {
            let disp = manguesechee_core::names::clean_display_name(
                display_name.as_deref().unwrap_or(""),
                &id,
            );
            info!("peer: name={name} id={id} display={disp}");
            Ok(PeerIdentity {
                name,
                id,
                display_name: disp,
            })
        }
        other => anyhow::bail!("expected Identity, got {other:?}"),
    }
}

fn register_peer_in_ipc_and_config(
    ipc_state: &crate::ipc_server::SharedState,
    addr: &str,
    peer: &PeerIdentity,
) {
    let existing_pos = {
        let mut s = ipc_state.lock().unwrap();
        s.connected_to.get_or_insert_with(|| addr.to_owned());
        s.last_error = None;
        if let Some(p) = s
            .peers
            .iter_mut()
            .find(|p| p.address == addr || p.name == peer.id)
        {
            p.connected = true;
            p.paired = true;
            if !manguesechee_core::names::is_raw_uuid(&peer.display_name) {
                p.display_name = peer.display_name.clone();
            }
            p.address = addr.to_owned();
            p.position.clone()
        } else {
            let (pos, gx, gy) = manguesechee_core::config::load()
                .ok()
                .and_then(|cfg| {
                    cfg.peers
                        .iter()
                        .find(|p| p.address.as_deref() == Some(addr) || p.id == peer.id)
                        .map(|p| {
                            let (x, y) = p.coordinates();
                            (p.position.clone(), x, y)
                        })
                })
                .unwrap_or_else(|| ("right".to_string(), 1, 0));

            s.peers.push(manguesechee_core::ipc::PeerInfo {
                name: peer.name.clone(),
                display_name: peer.display_name.clone(),
                address: addr.to_string(),
                paired: true,
                connected: true,
                position: pos.clone(),
                grid_x: gx,
                grid_y: gy,
            });
            pos
        }
    };

    if let Ok(mut cfg) = manguesechee_core::config::load() {
        if let Some(saved) = cfg.peers.iter_mut().find(|p| p.id == peer.id) {
            if saved.address.as_deref() != Some(addr) {
                saved.address = Some(addr.to_owned());
                let _ = manguesechee_core::config::save(&cfg);
            }
        } else if !cfg.peers.iter().any(|p| {
            p.address.as_deref().is_some_and(|saved| {
                manguesechee_network::connection::normalize_address(saved)
                    .is_ok_and(|saved| saved == addr)
            })
        }) {
            cfg.peers.push(
                manguesechee_core::config::PeerConfig::new(
                    peer.id.clone(),
                    Some(addr.to_string()),
                    existing_pos,
                )
                .with_display_name(Some(peer.display_name.clone())),
            );
            let _ = manguesechee_core::config::save(&cfg);
        }
    }
}

pub fn spawn_capture_workers(
    mouse_paths: Vec<PathBuf>,
    keyboard_paths: Vec<PathBuf>,
) -> (
    mpsc::Receiver<InputEvent>,
    tokio::sync::watch::Sender<bool>,
    tokio::sync::watch::Sender<bool>,
) {
    let (ev_tx, ev_rx) = mpsc::channel::<InputEvent>(512);
    let (grab_mouse_tx, grab_mouse_rx) = tokio::sync::watch::channel(false);
    let (grab_keyboard_tx, grab_keyboard_rx) = tokio::sync::watch::channel(false);

    for path in mouse_paths {
        let tx = ev_tx.clone();
        let mut grab_rx = grab_mouse_rx.clone();
        tokio::spawn(async move {
            match MouseCapture::open(&path) {
                Err(e) => warn!("mouse {}: {e:#}", path.display()),
                Ok(mut cap) => loop {
                    tokio::select! {
                        res = grab_rx.changed() => match res {
                            Ok(_) => {
                                let g = *grab_rx.borrow();
                                if let Err(e) = if g { cap.grab() } else { cap.ungrab() } {
                                    warn!("mouse grab {}: {e}", path.display());
                                }
                            }
                            Err(_) => {
                                let _ = cap.force_ungrab();
                                break;
                            }
                        },
                        ev = cap.next_event() => match ev {
                            Ok(ev) => {
                                if tx.send(ev).await.is_err() {
                                    let _ = cap.force_ungrab();
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = cap.force_ungrab();
                                warn!("mouse read {}: {e}", path.display());
                                break;
                            }
                        }
                    }
                },
            }
        });
    }

    for path in keyboard_paths {
        let tx = ev_tx.clone();
        let mut grab_rx = grab_keyboard_rx.clone();
        tokio::spawn(async move {
            match KeyboardCapture::open(&path) {
                Err(e) => warn!("keyboard {}: {e:#}", path.display()),
                Ok(mut cap) => loop {
                    tokio::select! {
                        res = grab_rx.changed() => match res {
                            Ok(_) => {
                                let g = *grab_rx.borrow();
                                if let Err(e) = if g { cap.grab() } else { cap.ungrab() } {
                                    warn!("keyboard grab {}: {e}", path.display());
                                }
                            }
                            Err(_) => {
                                let _ = cap.ungrab();
                                break;
                            }
                        },
                        ev = cap.next_event() => match ev {
                            Ok(ev) => {
                                if tx.send(ev).await.is_err() {
                                    let _ = cap.ungrab();
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = cap.ungrab();
                                warn!("keyboard read {}: {e}", path.display());
                                break;
                            }
                        }
                    }
                },
            }
        });
    }

    (ev_rx, grab_mouse_tx, grab_keyboard_tx)
}

fn spawn_inbound_receiver(
    responses: mpsc::Sender<Message>,
    mut receiver: TcpReceiver,
    initial_msg: Option<Message>,
    addr: String,
    ipc_state: crate::ipc_server::SharedState,
    peer_files_recv: Arc<AtomicBool>,
) -> mpsc::Receiver<InboundSignal> {
    let (inbound_tx, inbound_rx) = mpsc::channel::<InboundSignal>(32);
    let state_for_recv = Arc::clone(&ipc_state);
    let peer_addr_str = addr.clone();
    let mut pending_first_msg = initial_msg;

    tokio::spawn(async move {
        let mut file_receiver = crate::file_transfer::FileReceiver::default();
        loop {
            let res = if let Some(m) = pending_first_msg.take() {
                Ok(m)
            } else {
                receiver.receive().await
            };
            match res {
                Ok(Message::PairAccepted { name, .. }) => {
                    info!("← PairAccepted received from peer '{name}'");
                }
                Ok(Message::FileTransferStatus { enabled }) => {
                    info!("peer updated FileTransferStatus: enabled={enabled}");
                    peer_files_recv.store(enabled, Ordering::SeqCst);
                }
                Ok(Message::ReturnControl { edge, ratio }) => {
                    info!("← ReturnControl ({edge:?}, ratio={ratio:?})");
                    let _ = inbound_tx
                        .send(InboundSignal::ReturnControl(edge, ratio))
                        .await;
                }
                Ok(Message::FileTransferOffer {
                    transfer_id,
                    files,
                    total_size,
                    is_background,
                }) => {
                    if state_for_recv.lock().unwrap().file_transfer_enabled {
                        if let Err(e) = file_receiver.handle_offer(
                            transfer_id,
                            files,
                            total_size,
                            is_background,
                            &state_for_recv,
                        ) {
                            warn!("file offer rejected: {e}");
                            break;
                        }
                    } else {
                        warn!("incoming file transfer offer {transfer_id} ignored — file transfer disabled");
                    }
                }
                Ok(Message::FileTransferChunk {
                    transfer_id,
                    file_index,
                    offset,
                    data,
                    is_last_chunk: _,
                }) => {
                    if let Err(e) = file_receiver.handle_chunk(
                        &transfer_id,
                        file_index,
                        offset,
                        &data,
                        &state_for_recv,
                    ) {
                        warn!("file chunk rejected: {e}");
                        break;
                    }
                }
                Ok(Message::FileTransferDone { transfer_id }) => {
                    if let Err(e) = file_receiver.handle_done(&transfer_id, &state_for_recv) {
                        warn!("file completion failed: {e}");
                        break;
                    }
                    if responses
                        .send(Message::FileReceived { transfer_id })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Message::ClipboardSync { text }) => {
                    info!("← ClipboardSync from server ({} bytes)", text.len());
                    if state_for_recv.lock().unwrap().clipboard_enabled {
                        if let Err(e) = clipboard::set_text(&text) {
                            warn!("failed to set local clipboard: {e}");
                        }
                    }
                }
                Ok(Message::TopologySync { position, .. }) => {
                    let opp = manguesechee_core::protocol::opposite_position(&position).to_string();
                    info!("client: received TopologySync: remote set position to {position} -> setting local peer to {opp}");
                    {
                        let mut s = state_for_recv.lock().unwrap();
                        s.topology_configured = true;
                        let single_peer = s.peers.len() == 1;
                        for p in &mut s.peers {
                            if single_peer || p.address == peer_addr_str {
                                p.position = opp.clone();
                            }
                        }
                    }
                    if let Ok(mut cfg) = manguesechee_core::config::load() {
                        let single_peer = cfg.peers.len() == 1;
                        for p in &mut cfg.peers {
                            let p_addr = p.address.as_deref().unwrap_or("");
                            if single_peer
                                || p_addr == peer_addr_str
                                || peer_addr_str.contains(p_addr)
                                || (!p_addr.is_empty() && p_addr.contains(&peer_addr_str))
                            {
                                p.position = opp.clone();
                            }
                        }
                        let _ = manguesechee_core::config::save(&cfg);
                    }
                }
                Ok(Message::IdentityUpdate { name, display_name }) => {
                    info!("← peer updated identity: name={name} display={display_name}");
                    {
                        let mut s = state_for_recv.lock().unwrap();
                        for p in &mut s.peers {
                            if p.address == peer_addr_str || p.name == name {
                                p.display_name = display_name.clone();
                            }
                        }
                    }
                    if let Ok(mut cfg) = manguesechee_core::config::load() {
                        for p in &mut cfg.peers {
                            let p_addr = p.address.as_deref().unwrap_or("");
                            if p_addr == peer_addr_str
                                || peer_addr_str.contains(p_addr)
                                || (!p_addr.is_empty() && p_addr.contains(&peer_addr_str))
                                || p.name.as_deref() == Some(&name)
                            {
                                p.display_name = Some(display_name.clone());
                            }
                        }
                        let _ = manguesechee_core::config::save(&cfg);
                    }
                }
                Ok(Message::Pong) => {
                    let _ = inbound_tx.send(InboundSignal::Pong).await;
                }
                Ok(Message::Goodbye) => {
                    info!("← Goodbye received from peer {peer_addr_str}");
                    let _ = inbound_tx
                        .send(InboundSignal::Disconnected("peer closed connection".into()))
                        .await;
                    break;
                }
                Err(e) => {
                    warn!("← receiver error from peer {peer_addr_str}: {e:#}");
                    let _ = inbound_tx
                        .send(InboundSignal::Disconnected(format!("receiver error: {e}")))
                        .await;
                    break;
                }
                Ok(other) => warn!("unexpected: {other:?}"),
            }
        }

        let _ = inbound_tx
            .send(InboundSignal::Disconnected("receiver task finished".into()))
            .await;
    });

    inbound_rx
}

pub async fn connect_to(
    addr: &str,
    local_name: String,
    local_id: String,
    local_display_name: String,
    local_port: u16,
    ipc_state: crate::ipc_server::SharedState,
    broadcast_tx: tokio::sync::broadcast::Sender<Message>,
) -> anyhow::Result<()> {
    info!("connecting to {addr}");
    let mut transport = connect(addr).await?;

    crate::session::client_tls(&mut transport, &local_name).await?;
    let peer = exchange_identity(
        &mut transport,
        &local_name,
        &local_id,
        &local_display_name,
        local_port,
    )
    .await?;
    let session = crate::session::authenticate(
        &mut transport,
        &peer.id,
        &peer.display_name,
        addr,
        &ipc_state,
    )
    .await?;
    let (peer_files_enabled, mut broadcasts) = session
        .exchange_file_status(&mut transport, &broadcast_tx)
        .await?;
    ipc_state.lock().unwrap().tls_active = true;
    let initial_msg = None;
    register_peer_in_ipc_and_config(&ipc_state, addr, &peer);

    let _conn_guard = PeerConnectedGuard {
        ipc_state: Arc::clone(&ipc_state),
        addr: addr.to_string(),
    };

    let (mut sender, receiver) = transport.into_split();

    let (routed_tx, mut routed_rx) = mpsc::channel(512);
    let router = ipc_state
        .lock()
        .unwrap()
        .router
        .clone()
        .ok_or_else(|| anyhow::anyhow!("controller unavailable"))?;
    router.send(crate::routing::Command::Register {
        id: peer.id.clone(),
        address: addr.into(),
        session: session.1,
        writer: routed_tx,
    })?;
    let (clip_tx, mut clips) = mpsc::channel(16);
    clipboard::spawn_watcher(clip_tx.clone(), ipc_state.clone());
    let mut signals = spawn_inbound_receiver(
        clip_tx,
        receiver,
        initial_msg,
        addr.into(),
        ipc_state.clone(),
        peer_files_enabled.clone(),
    );
    let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut missed = 0;
    let result: anyhow::Result<()> = async {
        loop {
            let message = tokio::select! {
                item = routed_rx.recv() => match item {
                    Some(msg) => msg,
                    None => break,
                },
                signal = signals.recv() => match signal {
                    Some(InboundSignal::Pong) => {
                        missed = 0;
                        continue;
                    }
                    Some(InboundSignal::ReturnControl(edge, ratio)) => {
                        router.send(crate::routing::Command::Returned {
                            id: peer.id.clone(),
                            session: session.1,
                            edge,
                            ratio,
                        })?;
                        continue;
                    }
                    Some(InboundSignal::Disconnected(reason)) => {
                        info!("session closed: {reason}");
                        break;
                    }
                    None => break,
                },
                _ = heartbeat.tick() => {
                    anyhow::ensure!(missed < 4, "peer heartbeat expired");
                    missed += 1;
                    Message::Ping
                },
                item = broadcasts.recv() => match item {
                    Ok(Message::Goodbye) => break,
                    Ok(Message::TopologySync { target, .. }) if target != peer.id => continue,
                    Ok(msg) => msg,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                },
                item = clips.recv() => match item {
                    Some(Message::ClipboardSync { text }) => {
                        if !ipc_state.lock().unwrap().clipboard_enabled {
                            continue;
                        }
                        if let Some(paths) = crate::file_clipboard::parse_clipboard_file_uris(&text) {
                            if ipc_state.lock().unwrap().file_transfer_enabled
                                && peer_files_enabled.load(Ordering::SeqCst)
                            {
                                let (files, paths, total) = match crate::file_clipboard::collect_checked(&paths)
                                {
                                    Ok(batch) => batch,
                                    Err(e) => {
                                        warn!("file selection failed: {e}");
                                        continue;
                                    }
                                };
                                let limit = manguesechee_core::config::load()?
                                    .clipboard
                                    .background_limit_mb;
                                if total <= u64::from(limit) * 1024 * 1024 {
                                    crate::file_transfer::spawn_background_sender(
                                        addr.into(),
                                        files,
                                        paths,
                                        total,
                                        ipc_state.clone(),
                                    );
                                }
                            }
                            continue;
                        }
                        Message::ClipboardSync { text }
                    }
                    Some(msg) => msg,
                    None => break,
                },
            };
            tokio::time::timeout(Duration::from_millis(750),sender.send(&message)).await??;
        }
        Ok(())
    }.await;
    let _ = router.send(crate::routing::Command::Closed {
        id: peer.id,
        session: session.1,
    });
    result
}
