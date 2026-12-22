use crate::ipc_server::SharedState;
use manguesechee_core::config;
use manguesechee_core::ipc::PeerInfo;
use manguesechee_network::{DiscoveredPeer, Discovery};
use tracing::{info, warn};

pub async fn run(
    name: String,
    id: String,
    port: u16,
    state: SharedState,
    connect_tx: tokio::sync::mpsc::UnboundedSender<String>,
    broadcast_tx: tokio::sync::broadcast::Sender<manguesechee_core::protocol::Message>,
) {
    let mut enabled = state.lock().unwrap().discovery_changes.subscribe();
    loop {
        if !*enabled.borrow_and_update() {
            if enabled.changed().await.is_err() {
                return;
            }
            continue;
        }
        let mut announced = state.lock().unwrap().local_display_name.clone();
        let disc = match Discovery::new(&name, &id, &announced, port) {
            Ok(disc) => disc,
            Err(e) => {
                warn!("mDNS unavailable: {e}");
                tokio::select! { _ = enabled.changed() => {}, _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {} }
                continue;
            }
        };
        loop {
            let discovered = disc.poll();
            if !discovered.is_empty() {
                // Disk reads happen before taking the state lock.
                let known = crate::session::load_known_peers().unwrap_or_default();
                let saved = config::load().ok();
                for peer in discovered {
                    // Don't add ourselves if we discover our own announcement
                    if peer.id == id {
                        continue;
                    }
                    info!(
                        "discovered peer: name={} display={} id={} addr={}",
                        peer.name, peer.display_name, peer.id, peer.address
                    );
                    resolve_name_collision(&peer, &name, &id, &state, &broadcast_tx);
                    let paired = known.contains(&peer.id);
                    let moved = register_or_update(
                        &peer,
                        paired,
                        saved.as_ref(),
                        &mut state.lock().unwrap(),
                    );
                    if let Some(address) = moved {
                        info!("peer {} moved; reconnecting to {address}", peer.name);
                        let _ = connect_tx.send(address);
                    }
                }
            }
            // Also announce names changed from the UI.
            let display = state.lock().unwrap().local_display_name.clone();
            if display != announced {
                if let Err(e) = disc.update_display_name(&name, &id, &display, port) {
                    warn!("cannot announce the new name: {e}");
                }
                announced = display;
            }
            tokio::select! {
                changed = enabled.changed() => { if changed.is_err() { return; } break; }
                _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
            }
        }
    }
}

fn resolve_name_collision(
    peer: &DiscoveredPeer,
    name: &str,
    id: &str,
    state: &SharedState,
    broadcast_tx: &tokio::sync::broadcast::Sender<manguesechee_core::protocol::Message>,
) {
    let new_name = {
        let mut state = state.lock().unwrap();
        let current = state.local_display_name.clone();
        if peer.display_name.trim().is_empty()
            || manguesechee_core::names::is_raw_uuid(&peer.display_name)
            || !peer.display_name.eq_ignore_ascii_case(&current)
        {
            return;
        }
        // Deterministic tie-breaker: compare internal IDs.
        // If my id < peer.id, this device yields and renegotiates a free name.
        if id >= peer.id.as_str() {
            info!(
                "mDNS: Autonomous name negotiation: collision on '{current}' with peer '{}' (id={}). This device holds priority; peer will yield.",
                peer.name, peer.id
            );
            return;
        }
        let mut taken: Vec<String> = state
            .peers
            .iter()
            .map(|p| p.effective_display_name())
            .collect();
        taken.push(peer.display_name.clone());
        let new_name = manguesechee_core::names::generate_free_name(&taken);
        info!(
            "mDNS: Autonomous name negotiation! Display name collision on '{current}' with peer '{}' (id={}). Yielding and renegotiated to '{new_name}'",
            peer.name, peer.id
        );
        state.local_display_name = new_name.clone();
        new_name
    };
    crate::peers::persist(|cfg| cfg.device.display_name = new_name.clone());
    let _ = broadcast_tx.send(manguesechee_core::protocol::Message::IdentityUpdate {
        name: name.to_string(),
        display_name: new_name,
    });
}

/// Update the peer list from an announcement. Returns the new address of a
/// machine we are trying to reach at its old one.
fn register_or_update(
    peer: &DiscoveredPeer,
    is_paired: bool,
    saved: Option<&config::Config>,
    state: &mut crate::ipc_server::AgentState,
) -> Option<String> {
    let index = state
        .peers
        .iter()
        .position(|p| p.id == peer.id || p.name == peer.id)
        .or_else(|| {
            // Entries without a verified identity can only match by address or name.
            state
                .peers
                .iter()
                .position(|p| p.id.is_empty() && (p.address == peer.address || p.name == peer.name))
        });
    let Some(index) = index else {
        let used: Vec<_> = state.peers.iter().map(|p| (p.grid_x, p.grid_y)).collect();
        let mut cell = saved
            .and_then(|cfg| {
                cfg.peers
                    .iter()
                    .find(|p| p.id == peer.id || p.address.as_deref() == Some(&peer.address))
            })
            .map_or((1, 0), |p| p.coordinates());
        if used.contains(&cell) {
            cell = config::free_cell(&used);
        }
        let mut info = PeerInfo::new(
            peer.name.clone(),
            peer.address.clone(),
            is_paired,
            false,
            config::position_for_cell(cell),
        )
        .with_display_name(peer.display_name.clone());
        info.id = peer.id.clone();
        (info.grid_x, info.grid_y) = cell;
        state.peers.push(info);
        return None;
    };
    let existing = &mut state.peers[index];
    existing.name = peer.name.clone();
    if !manguesechee_core::names::is_raw_uuid(&peer.display_name) {
        existing.display_name = peer.display_name.clone();
    }
    existing.paired = is_paired;
    if existing.connected || existing.address == peer.address {
        return None;
    }
    let old = std::mem::replace(&mut existing.address, peer.address.clone());
    // Follow only an intention that is still alive.
    (!state.disconnect_requested && state.attempts.contains_key(&old)).then(|| peer.address.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_address_keeps_the_identity_and_the_connection_intent() {
        let mut state = crate::ipc_server::AgentState::default();
        let mut peer = DiscoveredPeer {
            id: "b".into(),
            name: "host".into(),
            display_name: "B".into(),
            address: "10.0.0.1:1".into(),
            port: 1,
            ip: std::net::Ipv4Addr::LOCALHOST.into(),
        };
        assert_eq!(register_or_update(&peer, true, None, &mut state), None);
        state.attempts.insert(peer.address.clone(), 0);
        peer.address = "10.0.0.2:1".into();
        assert_eq!(
            register_or_update(&peer, true, None, &mut state),
            Some(peer.address.clone())
        );
        // A homonym is another machine.
        peer.id = "c".into();
        register_or_update(&peer, false, None, &mut state);
        assert_eq!(state.peers.len(), 2);
    }
}
