use manguesechee_core::protocol::{Edge, Message};

use anyhow::Context;
use manguesechee_network::transport::TcpReceiver;
use manguesechee_network::{connect, TcpTransport, Transport};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::clipboard::{self, Selection};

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
        }
    }
}

#[derive(Debug, Clone)]
struct PeerIdentity {
    name: String,
    id: String,
    display_name: String,
}

/// A Wi-Fi link can stall for seconds; only a longer block means it is gone.
const LINK_PATIENCE: Duration = Duration::from_secs(5);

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

fn spawn_inbound_receiver(
    responses: mpsc::Sender<Message>,
    mut receiver: TcpReceiver,
    peer_id: String,
    ipc_state: crate::ipc_server::SharedState,
    peer_files_recv: Arc<AtomicBool>,
) -> mpsc::Receiver<InboundSignal> {
    let (inbound_tx, inbound_rx) = mpsc::channel::<InboundSignal>(32);
    let state_for_recv = Arc::clone(&ipc_state);

    tokio::spawn(async move {
        let mut file_receiver = crate::file_transfer::FileReceiver::default();
        loop {
            match receiver.receive().await {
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
                // Inline transfers from older peers. Their failure does not
                // end the input session.
                Ok(Message::FileTransferOffer {
                    transfer_id,
                    files,
                    total_size,
                    is_background: false,
                }) => {
                    if let Err(e) = file_receiver.handle_offer(
                        transfer_id,
                        files,
                        total_size,
                        false,
                        &state_for_recv,
                    ) {
                        warn!("file offer rejected: {e:#}");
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
                        tracing::debug!("file chunk dropped: {e:#}");
                    }
                }
                Ok(Message::FileTransferDone { transfer_id }) => {
                    let done = tokio::task::block_in_place(|| {
                        file_receiver.handle_done(&transfer_id, &state_for_recv)
                    });
                    if let Err(e) = done {
                        warn!("file completion failed: {e:#}");
                    } else if responses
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
                        clipboard::publish_remote(text);
                    }
                }
                Ok(Message::TopologySync { position, .. }) => {
                    crate::peers::apply_topology_hint(&state_for_recv, &peer_id, &position);
                }
                Ok(Message::IdentityUpdate { display_name, .. }) => {
                    crate::peers::apply_identity(&state_for_recv, &peer_id, &display_name);
                }
                Ok(Message::Pong) => {
                    file_receiver.expire(std::time::Duration::from_secs(60));
                    let _ = inbound_tx.send(InboundSignal::Pong).await;
                }
                Ok(Message::Goodbye) => {
                    info!("← Goodbye received from peer {peer_id}");
                    let _ = inbound_tx
                        .send(InboundSignal::Disconnected("peer closed connection".into()))
                        .await;
                    break;
                }
                Err(e) => {
                    warn!("← receiver error from peer {peer_id}: {e:#}");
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

/// Ignores returns that answer an earlier takeover on this connection. Every
/// takeover is followed by a Ping, and the peer answers in order.
#[derive(Default)]
struct Fence {
    pings: u64,
    pongs: u64,
    takeover: u64,
}

impl Fence {
    fn current(&self) -> bool {
        self.pongs >= self.takeover
    }
}

pub struct Target<'a> {
    pub addr: &'a str,
    pub local_name: String,
    pub local_id: String,
    pub local_display_name: String,
    pub local_port: u16,
    pub epoch: u64,
}

pub async fn connect_to(
    target: Target<'_>,
    ipc_state: crate::ipc_server::SharedState,
    broadcast_tx: tokio::sync::broadcast::Sender<Message>,
) -> anyhow::Result<()> {
    let addr = target.addr;
    info!("connecting to {addr}");
    let (mut transport, peer) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut transport = connect(addr).await?;
        crate::session::client_tls(&mut transport, &target.local_name).await?;
        let peer = exchange_identity(
            &mut transport,
            &target.local_name,
            &target.local_id,
            &target.local_display_name,
            target.local_port,
        )
        .await?;
        anyhow::Ok((transport, peer))
    })
    .await
    .context("connection timed out")??;
    let session = crate::session::authenticate(
        &mut transport,
        &peer.id,
        &peer.display_name,
        addr,
        &ipc_state,
        crate::session::Attempt {
            outbound: true,
            local_id: target.local_id.clone(),
            epoch: target.epoch,
        },
    )
    .await?;
    let (peer_files_enabled, mut broadcasts) = session
        .exchange_file_status(&mut transport, &broadcast_tx)
        .await?;
    crate::peers::register(
        &ipc_state,
        &peer.id,
        &peer.name,
        &peer.display_name,
        addr,
        true,
    );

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
    let (selection_tx, mut selections) = mpsc::channel(4);
    clipboard::subscribe(peer.id.clone(), selection_tx, ipc_state.clone());
    let (response_tx, mut responses) = mpsc::channel(16);
    let mut signals = spawn_inbound_receiver(
        response_tx,
        receiver,
        peer.id.clone(),
        ipc_state.clone(),
        peer_files_enabled.clone(),
    );
    let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut missed = 0;
    let mut fence = Fence::default();
    let result: anyhow::Result<()> = async {
        loop {
            let message = tokio::select! {
                biased;
                signal = signals.recv() => match signal {
                    Some(InboundSignal::Pong) => {
                        missed = 0;
                        fence.pongs += 1;
                        continue;
                    }
                    Some(InboundSignal::ReturnControl(edge, ratio)) => {
                        if fence.current() {
                            router.send(crate::routing::Command::Returned {
                                id: peer.id.clone(),
                                session: session.1,
                                edge,
                                ratio,
                            })?;
                        }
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
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let s = ipc_state.lock().unwrap();
                        Message::FileTransferStatus {
                            enabled: s.file_transfer_enabled && s.clipboard_enabled,
                        }
                    }
                    Err(_) => break,
                },
                Some(msg) = responses.recv() => msg,
                item = routed_rx.recv() => match item {
                    // The router dropped this route: what is still queued is
                    // stale input, and closing releases it on the peer.
                    Some(_) if routed_rx.is_closed() => break,
                    Some(msg) => msg,
                    None => break,
                },
                Some(selection) = selections.recv() => {
                    let (clipboard, files) = {
                        let s = ipc_state.lock().unwrap();
                        (s.clipboard_enabled, s.file_transfer_enabled)
                    };
                    match selection {
                        _ if !clipboard => continue,
                        Selection::Text(text) => Message::ClipboardSync { text },
                        Selection::Files(paths) => {
                            if files && peer_files_enabled.load(Ordering::SeqCst) {
                                crate::file_transfer::share(addr.into(), paths, ipc_state.clone());
                            }
                            continue;
                        }
                    }
                },
            };
            let takeover = matches!(message, Message::EdgeCrossed { .. });
            let ping = matches!(message, Message::Ping);
            tokio::time::timeout(LINK_PATIENCE, sender.send(&message)).await??;
            fence.pings += u64::from(ping);
            if takeover {
                tokio::time::timeout(LINK_PATIENCE, sender.send(&Message::Ping)).await??;
                fence.pings += 1;
                fence.takeover = fence.pings;
            }
        }
        Ok(())
    }
    .await;
    let _ = router.send(crate::routing::Command::Closed {
        id: peer.id,
        session: session.1,
    });
    result
}

#[cfg(test)]
mod tests {
    use super::Fence;

    #[test]
    fn a_return_sent_before_the_latest_takeover_is_stale() {
        let mut fence = Fence {
            pings: 2,
            takeover: 2,
            pongs: 1,
        };
        assert!(!fence.current());
        fence.pongs = 2;
        assert!(fence.current());
    }
}
