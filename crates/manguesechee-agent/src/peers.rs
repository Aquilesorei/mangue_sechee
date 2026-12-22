//! What the agent records about a peer, identically for both connection
//! directions. Disk access always happens outside the agent state lock.

use crate::ipc_server::SharedState;
use manguesechee_core::config::{self, free_cell, Config};
use manguesechee_core::ipc::PeerInfo;
use manguesechee_core::protocol::{opposite_position, Edge};
use tracing::{info, warn};

pub fn persist(change: impl FnOnce(&mut Config)) {
    if let Err(e) = config::update(change) {
        warn!("cannot save configuration: {e:#}");
    }
}

/// Publish an authenticated peer to the IPC view and the configuration.
pub fn register(
    state: &SharedState,
    id: &str,
    name: &str,
    display_name: &str,
    address: &str,
    outbound: bool,
) {
    let saved_cell = config::load().ok().and_then(|cfg| {
        cfg.peers
            .iter()
            .find(|p| p.id == id)
            .or_else(|| {
                cfg.peers
                    .iter()
                    .find(|p| p.address.as_deref() == Some(address))
            })
            .map(|p| p.coordinates())
    });
    let cell = {
        let mut s = state.lock().unwrap();
        if outbound {
            s.connected_to.get_or_insert_with(|| address.to_owned());
            s.last_error = None;
        }
        let index = s
            .peers
            .iter()
            .position(|p| p.id == id)
            .or_else(|| s.peers.iter().position(|p| p.address == address));
        let index = index.unwrap_or_else(|| {
            let used: Vec<_> = s.peers.iter().map(|p| (p.grid_x, p.grid_y)).collect();
            let mut cell = saved_cell.unwrap_or((1, 0));
            if used.contains(&cell) {
                cell = free_cell(&used);
            }
            let mut peer =
                PeerInfo::new(name, address, true, false, config::position_for_cell(cell));
            (peer.grid_x, peer.grid_y) = cell;
            s.peers.push(peer);
            s.peers.len() - 1
        });
        let peer = &mut s.peers[index];
        peer.id = id.to_owned();
        peer.paired = true;
        if !manguesechee_core::names::is_raw_uuid(display_name) {
            peer.display_name = display_name.to_owned();
        }
        if outbound || !peer.connected {
            peer.address = address.to_owned();
        }
        peer.connected |= outbound;
        (peer.grid_x, peer.grid_y)
    };
    persist(|cfg| cfg.upsert_peer(id, address, display_name, cell, outbound));
}

/// A peer told us which side of it we are on. Follow the hint unless that cell
/// already belongs to another machine.
pub fn apply_topology_hint(state: &SharedState, id: &str, position: &str) {
    let side = opposite_position(position);
    let cell = Edge::from_str(side).delta();
    {
        let mut s = state.lock().unwrap();
        if s.peers
            .iter()
            .any(|p| p.id != id && (p.grid_x, p.grid_y) == cell)
        {
            warn!("peer asks to be on the {side}, but that cell is taken; keeping the layout");
            return;
        }
        s.topology_configured = true;
        for p in s.peers.iter_mut().filter(|p| p.id == id) {
            // An equivalent side keeps a finer manual placement.
            if p.position != side {
                p.position = side.into();
                (p.grid_x, p.grid_y) = cell;
            }
        }
    }
    info!("peer layout updated: it is now on the {side}");
    persist(|cfg| {
        for p in cfg.peers.iter_mut().filter(|p| p.id == id) {
            if p.position != side {
                p.position = side.into();
                (p.grid_x, p.grid_y) = (Some(cell.0), Some(cell.1));
            }
        }
    });
}

pub fn apply_identity(state: &SharedState, id: &str, display_name: &str) {
    info!("peer {id} is now called {display_name}");
    for p in &mut state.lock().unwrap().peers {
        if p.id == id {
            p.display_name = display_name.to_owned();
        }
    }
    persist(|cfg| {
        for p in cfg.peers.iter_mut().filter(|p| p.id == id) {
            p.display_name = Some(display_name.to_owned());
        }
    });
}
