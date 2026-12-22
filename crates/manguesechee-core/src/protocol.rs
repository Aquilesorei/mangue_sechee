use crate::events::InputEvent;
use serde::{Deserialize, Serialize};

/// Screen edge that a cursor crosses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn opposite(&self) -> Edge {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "left" => Edge::Left,
            "above" | "top" => Edge::Top,
            "below" | "bottom" => Edge::Bottom,
            _ => Edge::Right,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Edge::Left => "left",
            Edge::Right => "right",
            Edge::Top => "above",
            Edge::Bottom => "below",
        }
    }

    pub fn delta(&self) -> (i32, i32) {
        match self {
            Edge::Right => (1, 0),
            Edge::Left => (-1, 0),
            Edge::Top => (0, 1),
            Edge::Bottom => (0, -1),
        }
    }

    pub fn from_delta(dx: i32, dy: i32) -> Option<Edge> {
        if dx > 0 {
            Some(Edge::Right)
        } else if dx < 0 {
            Some(Edge::Left)
        } else if dy > 0 {
            Some(Edge::Top)
        } else if dy < 0 {
            Some(Edge::Bottom)
        } else {
            None
        }
    }
}

pub fn opposite_position(pos: &str) -> &'static str {
    match pos.trim().to_lowercase().as_str() {
        "left" => "right",
        "right" => "left",
        "above" | "top" => "below",
        "below" | "bottom" => "above",
        _ => "left",
    }
}

/// Encoded with bincode: a variant is identified by its position. Only append
/// new variants at the end; `variant_positions_are_stable` guards the order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Message {
    Ping,
    Pong,
    Identity {
        name: String,
        id: String,
        #[serde(default)]
        display_name: Option<String>,
    },
    /// Dynamic notification when a peer changes its display name.
    IdentityUpdate {
        name: String,
        display_name: String,
    },

    /// Sent immediately on connection to negotiate TLS upgrade.
    StartTls {
        requested: bool,
    },
    /// Responder answers whether it accepts upgrading to TLS.
    StartTlsAck {
        accept: bool,
    },

    InputEvent(InputEvent),

    EdgeCrossed {
        edge: Edge,
        #[serde(default)]
        ratio: Option<f32>,
    },
    ReturnControl {
        edge: Edge,
        #[serde(default)]
        ratio: Option<f32>,
    },

    /// Initiator sends its identity + a 6-digit verification code.
    PairRequest {
        name: String,
        id: String,
        code: String,
        #[serde(default)]
        display_name: Option<String>,
    },
    /// Responder echoes the code back if the user accepted.
    PairAccepted {
        name: String,
        id: String,
        code: String,
        #[serde(default)]
        display_name: Option<String>,
    },
    /// Responder rejected the pairing attempt.
    PairRejected {
        reason: String,
    },

    /// Sent whenever the active controller's clipboard text changes.
    ClipboardSync {
        text: String,
    },

    /// Synchronizes monitor layout across machines.
    /// `position` specifies where the receiver screen is located relative to the sender screen.
    /// Receiver automatically sets the sender to the complementary opposite position.
    TopologySync {
        target: String,
        position: String,
    },

    /// Informs the peer whether local file transfers are enabled or disabled.
    FileTransferStatus {
        enabled: bool,
    },

    /// Connection handshake for dedicated secondary data channel
    FileChannelInit {
        transfer_id: String,
    },

    /// Start a file transfer (both fast path on main channel or secondary channel)
    FileTransferOffer {
        transfer_id: String,
        files: Vec<FileInfo>,
        total_size: u64,
        is_background: bool,
    },

    /// A chunk of file data
    FileTransferChunk {
        transfer_id: String,
        file_index: usize,
        offset: u64,
        data: Vec<u8>,
        is_last_chunk: bool,
    },

    /// Completed transfer of all files in this transfer_id
    FileTransferDone {
        transfer_id: String,
    },

    Goodbye,
    PairingState {
        known: bool,
    },
    ControlIdentity {
        id: String,
        name: String,
        display_name: Option<String>,
        port: u16,
    },
    SessionReady,
    FileSession {
        transfer_id: String,
        ticket: [u8; 32],
    },
    FileReceived {
        transfer_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub is_directory: bool,
    pub filename: String,
    pub size: u64,
    pub relative_path: Option<String>,
}

#[cfg(test)]
mod wire_tests {
    use super::Message;

    #[test]
    fn variant_positions_are_stable() {
        let text = String::new;
        let edge = || super::Edge::Left;
        // One sample per position that carries no fields or only simple ones.
        let cases = [
            (0, Message::Ping),
            (1, Message::Pong),
            (
                3,
                Message::IdentityUpdate {
                    name: text(),
                    display_name: text(),
                },
            ),
            (4, Message::StartTls { requested: true }),
            (
                7,
                Message::EdgeCrossed {
                    edge: edge(),
                    ratio: None,
                },
            ),
            (
                8,
                Message::ReturnControl {
                    edge: edge(),
                    ratio: None,
                },
            ),
            (12, Message::ClipboardSync { text: text() }),
            (14, Message::FileTransferStatus { enabled: true }),
            (
                15,
                Message::FileChannelInit {
                    transfer_id: text(),
                },
            ),
            (
                18,
                Message::FileTransferDone {
                    transfer_id: text(),
                },
            ),
            (19, Message::Goodbye),
            (20, Message::PairingState { known: true }),
            (22, Message::SessionReady),
            (
                24,
                Message::FileReceived {
                    transfer_id: text(),
                },
            ),
        ];
        for (position, message) in cases {
            let bytes =
                bincode::serde::encode_to_vec(&message, bincode::config::standard()).unwrap();
            assert_eq!(bytes[0], position, "{message:?}");
        }
    }
}
