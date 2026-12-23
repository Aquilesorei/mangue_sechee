use anyhow::Context;
use manguesechee_core::events::InputEvent;
use manguesechee_core::protocol::{Edge, Message};
#[cfg(not(test))]
use manguesechee_input::{KeyboardInjector, MouseInjector};
use manguesechee_network::transport::{TcpReceiver, TcpSender};
use manguesechee_network::{wrap, TcpTransport, Transport};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tracing::{error, info, warn};

use crate::clipboard::{self, Selection};
use crate::edge::EdgeDetector;

#[derive(Debug, Clone)]
struct PeerIdentity {
    port: u16,
    name: String,
    id: String,
    display_name: String,
}

#[cfg(test)]
#[derive(Default)]
struct FakeDevice {
    held: Vec<InputEvent>,
}

#[cfg(test)]
impl FakeDevice {
    fn inject(&mut self, event: &InputEvent) -> anyhow::Result<()> {
        self.held.push(event.clone());
        Ok(())
    }
    fn release_all(&mut self) -> anyhow::Result<()> {
        self.held.clear();
        Ok(())
    }
}
#[cfg(test)]
type MouseInjector = FakeDevice;
#[cfg(test)]
type KeyboardInjector = FakeDevice;
struct VirtualDevices {
    mouse: MouseInjector,
    keyboard: KeyboardInjector,
}

impl VirtualDevices {
    #[cfg(test)]
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            mouse: Default::default(),
            keyboard: Default::default(),
        })
    }
    #[cfg(not(test))]
    fn new() -> anyhow::Result<Self> {
        let mouse = MouseInjector::new().map_err(|e| {
            error!("failed to create virtual mouse: {e:#}");
            anyhow::anyhow!("Virtual mouse creation failed: {e}. Check /dev/uinput permissions.")
        })?;
        let keyboard = KeyboardInjector::new().map_err(|e| {
            error!("failed to create virtual keyboard: {e:#}");
            anyhow::anyhow!("Virtual keyboard creation failed: {e}. Check /dev/uinput permissions.")
        })?;
        Ok(Self { mouse, keyboard })
    }

    /// On error the devices are in an unknown state: drop them.
    fn release_all(&mut self) -> anyhow::Result<()> {
        let mouse = self.mouse.release_all();
        let keyboard = self.keyboard.release_all();
        mouse.and(keyboard)
    }
}

/// Handshakes admitted at once, before they identify themselves.
const MAX_NEGOTIATING: usize = 64;
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);

/// What every inbound connection needs to know about this machine.
#[derive(Clone)]
pub struct Local {
    pub name: String,
    pub id: String,
    pub screen: (u32, u32),
    pub port: u16,
    pub state: crate::ipc_server::SharedState,
    pub connect_tx: tokio::sync::mpsc::UnboundedSender<String>,
    pub broadcast_tx: tokio::sync::broadcast::Sender<Message>,
}

pub async fn run(listener: TcpListener, local: Local) {
    if let Ok(addr) = listener.local_addr() {
        info!("listening on {addr}");
    }
    let admission = Arc::new(tokio::sync::Semaphore::new(MAX_NEGOTIATING));
    loop {
        match listener.accept().await {
            Ok((stream, peer_addr)) => {
                info!("incoming from {peer_addr}");
                let Ok(permit) = admission.clone().try_acquire_owned() else {
                    warn!("too many pending connections; refusing {peer_addr}");
                    continue;
                };
                let local = local.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle(stream, peer_addr, permit, local).await {
                        error!("session error from {peer_addr}: {e:#}");
                    }
                });
            }
            Err(e) => {
                warn!("accept error: {e}");
                // A persistent error (no descriptors left) must not spin.
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

async fn negotiate_tls_and_identity(
    mut transport: TcpTransport,
    peer_addr: SocketAddr,
    permit: tokio::sync::OwnedSemaphorePermit,
    local: &Local,
) -> anyhow::Result<Option<(TcpTransport, PeerIdentity)>> {
    let (certs, key) = manguesechee_network::tls::load_or_generate_identity(&local.name)?;
    let config = manguesechee_network::tls::create_server_config(certs, key)?;
    let first = tokio::time::timeout(NEGOTIATION_TIMEOUT, async {
        transport.upgrade_to_tls_server(config).await?;
        transport.receive().await
    })
    .await
    .context("negotiation timed out")??;
    drop(permit);
    let (peer_name, peer_id, peer_display_name, listen_port) = match first {
        Message::FileSession {
            transfer_id,
            ticket,
        } => {
            let _guard = crate::session::attach_file(&local.state, ticket, &transport)?;
            crate::file_transfer::handle_incoming_file_channel(
                transport,
                transfer_id,
                local.state.clone(),
            )
            .await?;
            return Ok(None);
        }
        Message::ControlIdentity {
            name,
            id,
            display_name,
            port,
        } => {
            let display = manguesechee_core::names::clean_display_name(
                display_name.as_deref().unwrap_or(""),
                &id,
            );
            (name, id, display, port)
        }
        _ => anyhow::bail!("expected peer identity from {peer_addr}"),
    };
    let display_name = local.state.lock().unwrap().local_display_name.clone();
    tokio::time::timeout(
        NEGOTIATION_TIMEOUT,
        transport.send(&Message::ControlIdentity {
            port: local.port,
            name: local.name.clone(),
            id: local.id.clone(),
            display_name: Some(display_name),
        }),
    )
    .await??;

    Ok(Some((
        transport,
        PeerIdentity {
            port: listen_port,
            name: peer_name,
            id: peer_id,
            display_name: peer_display_name,
        },
    )))
}

fn register_peer_and_auto_connect(address: &str, peer: &PeerIdentity, local: &Local) {
    crate::peers::register(
        &local.state,
        &peer.id,
        &peer.name,
        &peer.display_name,
        address,
        false,
    );
    let input_enabled = manguesechee_core::config::load().is_ok_and(|c| c.input.enabled);
    if input_enabled && !local.state.lock().unwrap().attempts.contains_key(address) {
        info!("Bidirectional auto-connect: initiating reverse controller connection to {address}");
        let _ = local.connect_tx.send(address.to_owned());
    }
}

/// The only writer of an inbound connection. Control replies have their own
/// queue and go first; clipboard and state updates cannot crowd them out.
struct Writer {
    sender: TcpSender,
    control: tokio::sync::mpsc::Receiver<Message>,
    selections: tokio::sync::mpsc::Receiver<Selection>,
    broadcasts: tokio::sync::broadcast::Receiver<Message>,
    peer_id: String,
    peer_address: String,
    state: crate::ipc_server::SharedState,
    peer_files_enabled: Arc<AtomicBool>,
}

impl Writer {
    async fn next(&mut self) -> Option<Message> {
        loop {
            tokio::select! {
                biased;
                msg = self.control.recv() => return msg,
                msg = self.broadcasts.recv() => match msg {
                    Ok(Message::TopologySync { target, .. }) if target != self.peer_id => {}
                    Ok(msg) => return Some(msg),
                    // Updates were missed: repeat the state that must converge.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let s = self.state.lock().unwrap();
                        return Some(Message::FileTransferStatus {
                            enabled: s.file_transfer_enabled && s.clipboard_enabled,
                        });
                    }
                    Err(_) => return None,
                },
                Some(selection) = self.selections.recv() => {
                    let (clipboard, files) = {
                        let s = self.state.lock().unwrap();
                        (s.clipboard_enabled, s.file_transfer_enabled)
                    };
                    match selection {
                        _ if !clipboard => {}
                        Selection::Text(text) => return Some(Message::ClipboardSync { text }),
                        Selection::Files(paths) if files && self.peer_files_enabled.load(Ordering::SeqCst) => {
                            crate::file_transfer::share(self.peer_address.clone(), paths, self.state.clone());
                        }
                        Selection::Files(_) => info!("file sharing is off; selection not sent"),
                    }
                }
            }
        }
    }

    async fn run(mut self, socket: std::net::TcpStream) {
        while let Some(msg) = self.next().await {
            let sent = tokio::time::timeout(Duration::from_secs(5), self.sender.send(&msg)).await;
            if !matches!(sent, Ok(Ok(()))) {
                warn!("cannot write to peer; closing the session");
                break;
            }
        }
        // Wake the reader so held input is released.
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }
}

struct ServerLoopContext<'a> {
    session: [u8; 32],
    edge: &'a mut EdgeDetector,
    devices: &'a mut VirtualDevices,
    /// Set while the peer owns this seat: the edge leading back to it.
    control: Option<Edge>,
    /// A takeover we refused; answered after the next Ping.
    refused: Option<(Edge, Option<f32>)>,
    ctrl_held: bool,
    file_receiver: crate::file_transfer::FileReceiver,
    out_tx: &'a tokio::sync::mpsc::Sender<Message>,
    ipc_state: &'a crate::ipc_server::SharedState,
    peer_files_enabled: &'a Arc<AtomicBool>,
    peer_id: &'a str,
}

impl ServerLoopContext<'_> {
    /// A reply that cannot be queued ends the session: the peer must never
    /// keep its devices grabbed while we ignore its input.
    fn reply(&self, msg: Message) -> anyhow::Result<()> {
        self.out_tx
            .try_send(msg)
            .context("control queue full; closing the session")
    }

    fn release(&mut self) -> anyhow::Result<()> {
        self.control = None;
        self.ctrl_held = false;
        let mut s = self.ipc_state.lock().unwrap();
        if s.seat == Some(self.session) {
            s.seat = None;
        }
        drop(s);
        self.devices.release_all()
    }

    /// Claim the single injection seat of this machine. Being the controller
    /// ourselves is no obstacle: the peer only asks after someone moved its
    /// physical devices, so the last one to act wins. Another controller does
    /// keep the seat.
    fn claim(&self) -> bool {
        let mut s = self.ipc_state.lock().unwrap();
        let free = s.seat.is_none_or(|owner| owner == self.session);
        if free {
            s.seat = Some(self.session);
            // Give up our own remote control, pending or active.
            if let Some(router) = &s.router {
                let _ = router.send(crate::routing::Command::Release);
            }
        }
        free
    }
}

fn handle_server_message(msg: Message, ctx: &mut ServerLoopContext<'_>) -> anyhow::Result<bool> {
    // The local emergency shortcut may have revoked the seat.
    if let Some(back) = ctx.control {
        if ctx.ipc_state.lock().unwrap().seat != Some(ctx.session) {
            ctx.release()?;
            ctx.reply(Message::ReturnControl {
                edge: back,
                ratio: None,
            })?;
        }
    }
    match msg {
        Message::EdgeCrossed { edge: entry, ratio } => {
            let return_edge = entry.opposite();
            if ctx.claim() {
                // With no third machine to hop to, any other edge would only
                // throw the pointer back by accident.
                // ponytail: a hub layout we cannot see looks like two machines;
                // send the grid to the controlled side if that matters.
                let neighbours = {
                    let s = ctx.ipc_state.lock().unwrap();
                    s.peers.iter().filter(|p| p.connected).count()
                };
                ctx.edge
                    .set_allowed_edge((neighbours <= 1).then_some(return_edge));
                ctx.edge.place_at_entry_ratio(&return_edge, ratio);
                ctx.control = Some(return_edge);
                ctx.refused = None;
                ctx.ctrl_held = false;
                info!("cursor entered from {return_edge:?} (controller exited {entry:?}, ratio={ratio:?}) — multi-directional navigation enabled");
            } else {
                warn!("another machine is using this seat; refusing the takeover");
                ctx.refused = Some((return_edge, ratio));
            }
        }

        Message::ReturnControl { edge, ratio: _ } => {
            ctx.refused = None;
            ctx.release()?;
            info!("controller reclaimed control via ReturnControl ({edge:?}) — released all virtual keys & mouse buttons");
        }

        Message::InputEvent(event) => {
            if ctx.control.is_none() {
                return Ok(true);
            }

            if let InputEvent::MouseMove { dx, dy } = &event {
                if let Some(exit) = ctx.edge.update(*dx, *dy) {
                    let ratio = ctx.edge.current_ratio(exit);
                    info!("cursor left via {exit:?} (ratio={ratio:.2}) — ReturnControl");
                    ctx.release()?;
                    ctx.reply(Message::ReturnControl {
                        edge: exit,
                        ratio: Some(ratio),
                    })?;
                    // The selection follows on its own queue; nothing waits for it.
                    clipboard::flush();
                    return Ok(true);
                }
            }

            match &event {
                InputEvent::Key { key, pressed } => {
                    if key.is_ctrl() {
                        ctx.ctrl_held = *pressed;
                    } else if *pressed
                        && *key == manguesechee_core::events::KeyCode::KEY_V
                        && ctx.ctrl_held
                    {
                        crate::file_transfer::notify_premature_paste_if_transferring(ctx.ipc_state);
                    }
                }
                InputEvent::KeySync { pressed_keys } => {
                    ctx.ctrl_held = pressed_keys.iter().any(|k| k.is_ctrl());
                }
                _ => {}
            }

            match &event {
                InputEvent::MouseMove { .. }
                | InputEvent::MouseButton { .. }
                | InputEvent::MouseScroll { .. } => ctx.devices.mouse.inject(&event)?,
                InputEvent::Key { .. } | InputEvent::KeySync { .. } => {
                    ctx.devices.keyboard.inject(&event)?
                }
            }
        }

        Message::FileTransferStatus { enabled } => {
            info!("server: received FileTransferStatus from peer: enabled={enabled}");
            ctx.peer_files_enabled.store(enabled, Ordering::SeqCst);
        }

        // Inline transfers from older peers. A refused or broken transfer is
        // not a reason to drop the keyboard and mouse session.
        Message::FileTransferOffer {
            transfer_id,
            files,
            total_size,
            is_background,
        } => {
            let offered = if is_background {
                Err(anyhow::anyhow!(
                    "background offers belong on their own channel"
                ))
            } else {
                ctx.file_receiver
                    .handle_offer(transfer_id, files, total_size, false, ctx.ipc_state)
            };
            if let Err(e) = offered {
                warn!("file offer rejected: {e:#}");
            }
        }

        Message::FileTransferChunk {
            transfer_id,
            file_index,
            offset,
            data,
            is_last_chunk: _,
        } => {
            if let Err(e) = ctx.file_receiver.handle_chunk(
                &transfer_id,
                file_index,
                offset,
                &data,
                ctx.ipc_state,
            ) {
                tracing::debug!("file chunk dropped: {e:#}");
            }
        }

        Message::FileTransferDone { transfer_id } => {
            let done = tokio::task::block_in_place(|| {
                ctx.file_receiver.handle_done(&transfer_id, ctx.ipc_state)
            });
            match done {
                Ok(()) => ctx.reply(Message::FileReceived { transfer_id })?,
                Err(e) => warn!("file completion failed: {e:#}"),
            }
        }

        Message::ClipboardSync { text } => {
            info!("← ClipboardSync ({} bytes)", text.len());
            if ctx.ipc_state.lock().unwrap().clipboard_enabled {
                clipboard::publish_remote(text);
            }
        }

        Message::TopologySync { position, .. } => {
            crate::peers::apply_topology_hint(ctx.ipc_state, ctx.peer_id, &position);
        }

        Message::IdentityUpdate { display_name, .. } => {
            crate::peers::apply_identity(ctx.ipc_state, ctx.peer_id, &display_name);
        }

        Message::Ping => {
            ctx.reply(Message::Pong)?;
            ctx.file_receiver.expire(Duration::from_secs(60));
            // Sent after the Pong, so the controller knows it answers this takeover.
            if let Some((edge, ratio)) = ctx.refused.take() {
                ctx.reply(Message::ReturnControl { edge, ratio })?;
            }
        }
        Message::Goodbye => {
            info!("peer disconnected");
            return Ok(false);
        }
        other => warn!("unexpected: {other:?}"),
    }
    Ok(true)
}

async fn run_server_event_loop(
    mut receiver: TcpReceiver,
    mut ctx: ServerLoopContext<'_>,
) -> anyhow::Result<()> {
    loop {
        let msg = if ctx.control.is_some() {
            match tokio::time::timeout(Duration::from_secs(15), receiver.receive()).await {
                Ok(msg) => msg,
                Err(_) => {
                    warn!("timed out waiting for peer with active control — releasing virtual devices");
                    break;
                }
            }
        } else {
            receiver.receive().await
        };
        let msg = match msg {
            Ok(msg) => msg,
            Err(e) => {
                info!("peer connection closed: {e:#}");
                break;
            }
        };
        if !handle_server_message(msg, &mut ctx)? {
            break;
        }
    }
    ctx.release()
}

async fn handle(
    stream: TcpStream,
    peer_addr: SocketAddr,
    permit: tokio::sync::OwnedSemaphorePermit,
    local: Local,
) -> anyhow::Result<()> {
    let epoch = local.state.lock().unwrap().epoch;
    let transport = wrap(stream);
    let Some((mut transport, peer)) =
        negotiate_tls_and_identity(transport, peer_addr, permit, &local).await?
    else {
        return Ok(());
    };

    anyhow::ensure!(peer.port != 0, "peer advertised port zero");
    let mut endpoint = peer_addr;
    if endpoint.ip().to_canonical() != endpoint.ip() {
        endpoint.set_ip(endpoint.ip().to_canonical());
    }
    endpoint.set_port(peer.port);
    let address = endpoint.to_string();
    let session = crate::session::authenticate(
        &mut transport,
        &peer.id,
        &peer.display_name,
        &address,
        &local.state,
        crate::session::Attempt {
            outbound: false,
            local_id: local.id.clone(),
            epoch,
        },
    )
    .await?;
    let (peer_files_enabled, broadcasts) = session
        .exchange_file_status(&mut transport, &local.broadcast_tx)
        .await?;
    register_peer_and_auto_connect(&address, &peer, &local);

    let socket = transport.shutdown_handle()?;
    let (sender, receiver) = transport.into_split();
    let mut devices = VirtualDevices::new()?;
    info!("virtual mouse + keyboard ready");

    let cfg_input = manguesechee_core::config::load()
        .map(|c| c.input)
        .unwrap_or_default();
    let mut edge = EdgeDetector::new(local.screen.0, local.screen.1).with_settings(
        cfg_input.corner_deadzone_px,
        cfg_input.switch_delay_ms,
        false,
        cfg_input.edge_velocity_threshold,
    );

    let (out_tx, control) = tokio::sync::mpsc::channel::<Message>(16);
    let (selection_tx, selections) = tokio::sync::mpsc::channel(4);
    clipboard::subscribe(peer.id.clone(), selection_tx, local.state.clone());
    let writer = tokio::spawn(
        Writer {
            sender,
            control,
            selections,
            broadcasts,
            peer_id: peer.id.clone(),
            peer_address: address,
            state: local.state.clone(),
            peer_files_enabled: peer_files_enabled.clone(),
        }
        .run(socket),
    );

    let ctx = ServerLoopContext {
        session: session.1,
        edge: &mut edge,
        devices: &mut devices,
        control: None,
        refused: None,
        ctrl_held: false,
        file_receiver: Default::default(),
        out_tx: &out_tx,
        ipc_state: &local.state,
        peer_files_enabled: &peer_files_enabled,
        peer_id: &peer.id,
    };

    let result = run_server_event_loop(receiver, ctx).await;
    writer.abort();
    result?;

    tokio::time::sleep(Duration::from_millis(50)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_controller_owns_the_seat() -> anyhow::Result<()> {
        let state: crate::ipc_server::SharedState = Default::default();
        let (router, mut commands) = tokio::sync::mpsc::unbounded_channel();
        {
            let mut s = state.lock().unwrap();
            s.router = Some(router);
            // We are controlling a peer: a takeover must still succeed.
            s.is_forwarding = true;
        }
        let files = Arc::new(AtomicBool::new(false));
        let (out_a, mut a_rx) = tokio::sync::mpsc::channel(8);
        let (out_b, mut b_rx) = tokio::sync::mpsc::channel(8);
        let mut edges = [EdgeDetector::new(1920, 1080), EdgeDetector::new(1920, 1080)];
        let mut devices = [VirtualDevices::new()?, VirtualDevices::new()?];
        let [edge_a, edge_b] = &mut edges;
        let [dev_a, dev_b] = &mut devices;
        let context = |session, edge, devices, out_tx| ServerLoopContext {
            session,
            edge,
            devices,
            control: None,
            refused: None,
            ctrl_held: false,
            file_receiver: Default::default(),
            out_tx,
            ipc_state: &state,
            peer_files_enabled: &files,
            peer_id: "peer",
        };
        let mut a = context([1; 32], edge_a, dev_a, &out_a);
        let mut b = context([2; 32], edge_b, dev_b, &out_b);
        let cross = || Message::EdgeCrossed {
            edge: Edge::Right,
            ratio: None,
        };
        let key = || {
            Message::InputEvent(InputEvent::Key {
                key: manguesechee_core::events::KeyCode::KEY_V,
                pressed: true,
            })
        };

        handle_server_message(cross(), &mut a)?;
        assert!(matches!(
            commands.try_recv(),
            Ok(crate::routing::Command::Release)
        ));
        handle_server_message(cross(), &mut b)?;
        assert!(
            commands.try_recv().is_err(),
            "a refusal released our control"
        );
        handle_server_message(key(), &mut b)?;
        assert!(b.devices.keyboard.held.is_empty());
        handle_server_message(Message::Ping, &mut b)?;
        // The order matters: the Pong tells which takeover the refusal answers.
        assert!(matches!(b_rx.try_recv()?, Message::Pong));
        assert!(matches!(b_rx.try_recv()?, Message::ReturnControl { .. }));
        handle_server_message(key(), &mut a)?;
        assert_eq!(a.devices.keyboard.held.len(), 1);
        assert!(a_rx.try_recv().is_err());

        a.release()?;
        handle_server_message(cross(), &mut b)?;
        assert_eq!(state.lock().unwrap().seat, Some([2; 32]));

        // Two machines: only the edge we came through (Left) leads back.
        std::thread::sleep(Duration::from_millis(1600)); // entry cooldown
        while b_rx.try_recv().is_ok() {}
        let push = |dx, dy| Message::InputEvent(InputEvent::MouseMove { dx, dy });
        // Right wall, then top wall, each away from the corners.
        handle_server_message(push(5000, 0), &mut b)?;
        handle_server_message(push(-900, 0), &mut b)?;
        handle_server_message(push(0, -5000), &mut b)?;
        assert!(b_rx.try_recv().is_err() && b.control.is_some());
        handle_server_message(push(0, 500), &mut b)?;
        handle_server_message(push(-5000, 0), &mut b)?;
        assert!(matches!(b_rx.try_recv()?, Message::ReturnControl { .. }));
        Ok(())
    }
}
