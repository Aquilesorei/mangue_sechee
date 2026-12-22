//! Shared IPC path conventions and message types.
//! Agent writes PID file + listens on Unix socket.
//! GUI reads PID file to check liveness, connects to socket to send commands.

use std::path::PathBuf;

/// Directory of the agent's PID file and socket. Agent, UI and CLI resolve it
/// the same way, whatever their environment.
pub fn runtime_dir() -> PathBuf {
    resolve_runtime_dir(std::env::var("XDG_RUNTIME_DIR").ok(), unsafe {
        libc::getuid()
    })
    .join("manguesechee")
}

fn resolve_runtime_dir(configured: Option<String>, uid: u32) -> PathBuf {
    match configured.filter(|dir| !dir.is_empty()) {
        Some(dir) => dir.into(),
        None => {
            let session = PathBuf::from(format!("/run/user/{uid}"));
            if session.is_dir() {
                session
            } else {
                PathBuf::from(format!("/tmp/manguesechee-{uid}"))
            }
        }
    }
}

pub fn pid_file() -> PathBuf {
    runtime_dir().join("agent.pid")
}
pub fn socket_path() -> PathBuf {
    runtime_dir().join("agent.sock")
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PairingRequest {
    pub request: String,
    pub name: String,
    pub code: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "cmd")]
pub enum GuiCommand {
    GetStatus,
    SendFile {
        path: PathBuf,
    },
    DecidePairing {
        request: String,
        approve: bool,
    },
    Connect {
        address: String,
    },
    Disconnect,
    SetClipboard {
        enabled: bool,
    },
    SetDiscovery {
        enabled: bool,
    },
    SetFileTransfer {
        enabled: bool,
    },
    SetTls {
        enabled: bool,
    },
    SetCursorLock {
        locked: bool,
    },
    ToggleCursorLock,
    SwitchScreen,
    ForgetPeer {
        address: String,
    },
    SyncTopology {
        address: String,
        position: String,
    },
    SyncTopologyGrid {
        address: String,
        grid_x: i32,
        grid_y: i32,
    },
    SetEdgeResistance {
        delay_ms: u32,
    },
    SetDisplayName {
        display_name: String,
    },
    SetPeerDisplayName {
        address: String,
        display_name: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type")]
pub enum AgentEvent {
    TransferUpdate {
        transfer_id: String,
        peer: String,
        received: bool,
    },
    Status {
        #[serde(default)]
        active_peer: Option<String>,
        #[serde(default)]
        pending_pairings: Vec<PairingRequest>,
        local_name: String,
        #[serde(default)]
        local_display_name: String,
        connected_to: Option<String>,
        discovery: bool,
        #[serde(default = "default_true")]
        file_transfer_enabled: bool,
        #[serde(default)]
        tls_enabled: bool,
        #[serde(default)]
        tls_active: bool,
        cursor_locked: bool,
        #[serde(default)]
        edge_delay_ms: u32,
        last_error: Option<String>,
        topology_configured: bool,
        peers: Vec<PeerInfo>,
        #[serde(default)]
        active_transfers: Vec<FileTransferInfo>,
        #[serde(default)]
        transfer_history: Vec<TransferHistoryEntry>,
    },
    Ok,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PeerInfo {
    /// Verified machine identity, empty until one is known.
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    pub address: String,
    pub paired: bool,
    pub connected: bool,
    pub position: String,
    #[serde(default)]
    pub grid_x: i32,
    #[serde(default)]
    pub grid_y: i32,
}

impl PeerInfo {
    pub fn new(
        name: impl Into<String>,
        address: impl Into<String>,
        paired: bool,
        connected: bool,
        position: impl Into<String>,
    ) -> Self {
        let n = name.into();
        let addr = address.into();
        let disp = crate::names::clean_display_name(&n, &addr);
        let pos = position.into();
        let (gx, gy) = match pos.to_lowercase().as_str() {
            "left" => (-1, 0),
            "right" => (1, 0),
            "above" | "top" => (0, 1),
            "below" | "bottom" => (0, -1),
            _ => (1, 0),
        };
        Self {
            id: String::new(),
            name: n,
            display_name: disp,
            address: addr,
            paired,
            connected,
            position: pos,
            grid_x: gx,
            grid_y: gy,
        }
    }

    pub fn with_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = display_name.into();
        self
    }

    pub fn effective_display_name(&self) -> String {
        if !self.display_name.trim().is_empty() && !crate::names::is_raw_uuid(&self.display_name) {
            self.display_name.clone()
        } else if !self.name.trim().is_empty() && !crate::names::is_raw_uuid(&self.name) {
            self.name.clone()
        } else {
            crate::names::name_from_id(&self.address)
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FileTransferInfo {
    pub transfer_id: String,
    pub filename: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub is_receiving: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TransferHistoryEntry {
    pub filename: String,
    pub total_bytes: u64,
    pub completed_at: String,
    pub is_receiving: bool,
}

/// Send one command to the agent and wait for its answer. An agent-side error
/// is returned as an error.
pub fn request(command: &GuiCommand) -> anyhow::Result<AgentEvent> {
    use anyhow::Context;
    use std::io::{BufRead, BufReader, Write};
    let timeout = Some(std::time::Duration::from_secs(2));
    let mut stream = std::os::unix::net::UnixStream::connect(socket_path())
        .context("the agent is not running")?;
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    writeln!(stream, "{}", serde_json::to_string(command)?)?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .context("the agent did not answer")?;
    match serde_json::from_str(&line).context("unreadable answer from the agent")? {
        AgentEvent::Error { message } => anyhow::bail!("{message}"),
        event => Ok(event),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_empty_runtime_variables_agree() {
        assert_eq!(
            resolve_runtime_dir(None, 4_000_000),
            resolve_runtime_dir(Some(String::new()), 4_000_000)
        );
        assert_eq!(
            resolve_runtime_dir(Some("/x".into()), 1),
            PathBuf::from("/x")
        );
    }
}
