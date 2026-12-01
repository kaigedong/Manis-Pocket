//! Multi-device chat, group conversations, trust tiers, and file-copy transfer
//! domain models shared between persistence, P2P sync, and the desktop UI.

use serde::{Deserialize, Serialize};

/// Trust tier controlling whether a paired peer participates in automatic
/// clipboard synchronization or only in explicit chat & file transfers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustTier {
    /// One of the user's own devices: automatic clipboard sync + chat + files.
    #[default]
    SelfDevice,
    /// A colleague or friend's terminal: chat & file sharing only (clipboard isolated).
    Friend,
}

impl TrustTier {
    /// Canonical string persisted in SQLite (`"self_device"` or `"friend"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SelfDevice => "self_device",
            Self::Friend => "friend",
        }
    }

    /// Parses a persisted trust tier, defaulting unknown strings safely to [`Self::SelfDevice`].
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "friend" => Self::Friend,
            _ => Self::SelfDevice,
        }
    }

    /// Returns whether automatic clipboard synchronization is permitted for this peer.
    pub fn allows_clipboard_sync(self) -> bool {
        matches!(self, Self::SelfDevice)
    }
}

/// Whether a conversation is a 1:1 direct thread or a multi-device group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConversationKind {
    /// Direct 1:1 conversation between two paired peers.
    Direct,
    /// Multi-device group conversation with an explicit title and member list.
    Group,
}

impl ConversationKind {
    /// Canonical string persisted in SQLite (`"dm"` or `"group"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "dm",
            Self::Group => "group",
        }
    }

    /// Parses a persisted conversation kind.
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "group" => Self::Group,
            _ => Self::Direct,
        }
    }
}

/// Payload category of a chat message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageKind {
    /// Plain text or code snippet.
    Text,
    /// Image attachment with inline preview.
    Image,
    /// Full file copy transferred peer-to-peer.
    FileCopy,
}

impl MessageKind {
    /// Canonical string persisted in SQLite (`"text"`, `"image"`, or `"file_copy"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::FileCopy => "file_copy",
        }
    }

    /// Parses a persisted message kind.
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "image" => Self::Image,
            "file_copy" => Self::FileCopy,
            _ => Self::Text,
        }
    }
}

/// A paired peer record including its trust tier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeerRecord {
    /// Remote libp2p peer ID.
    pub peer_id: String,
    /// Human-readable device name.
    pub display_name: String,
    /// Whether this peer is the legacy sync-group admin.
    pub is_admin: bool,
    /// Trust boundary (`self_device` vs `friend`).
    pub trust_tier: TrustTier,
}

/// A direct or group conversation persisted in SQLite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    /// Stable conversation identifier (`dm:<peerA>:<peerB>` or `grp:<uuid>`).
    pub id: String,
    /// Direct message or multi-device group.
    pub kind: ConversationKind,
    /// Display title (remote device name for DM, user-chosen title for Group).
    pub title: String,
    /// Remote peer IDs participating in this conversation.
    pub member_peer_ids: Vec<String>,
    /// Creation time in Unix epoch milliseconds.
    pub created_at: i64,
    /// Timestamp of the latest activity in Unix epoch milliseconds.
    pub updated_at: i64,
    /// Number of unread incoming messages.
    pub unread_count: i64,
    /// Short preview string of the latest message.
    pub last_message_preview: String,
}

/// A single chat message persisted in SQLite.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Stable UUID shared across sender and recipients for idempotent delivery.
    pub id: String,
    /// Conversation this message belongs to.
    pub conversation_id: String,
    /// Sender peer ID (or `"local"` when sent before sync is started).
    pub sender_peer_id: String,
    /// Human-readable sender device name.
    pub sender_name: String,
    /// True if originated on this device.
    pub is_outgoing: bool,
    /// Payload kind (`text`, `image`, `file_copy`).
    pub kind: MessageKind,
    /// Text body, caption, or fallback filename.
    pub body: String,
    /// Original filename for image or file transfers.
    pub file_name: Option<String>,
    /// File byte size when known.
    pub file_size: Option<i64>,
    /// Lowercase hex SHA-256 digest of the transferred file.
    pub file_sha256: Option<String>,
    /// Local filesystem path for the sent or received attachment.
    pub local_path: Option<String>,
    /// File transfer state (`"sending"`, `"receiving"`, `"completed"`, `"failed"`).
    pub transfer_state: Option<String>,
    /// Transfer completion fraction in `[0.0, 1.0]`.
    pub transfer_progress: f64,
    /// Creation time in Unix epoch milliseconds.
    pub created_at: i64,
    /// Message delivery state (`"pending"`, `"sent"`, `"delivered"`, `"failed"`).
    pub delivery_state: String,
}

/// Real-time chat/transfer notification forwarded from the sync engine to the UI.
#[derive(Clone, Debug)]
pub enum ChatSyncEvent {
    /// A new message arrived or a conversation was created/updated.
    MessageReceived {
        /// Conversation affected.
        conversation_id: String,
        /// Newly stored message ID.
        message_id: String,
    },
    /// A group definition arrived from another device.
    GroupSynced {
        /// Conversation affected.
        conversation_id: String,
    },
    /// Delivery status of an outgoing message changed.
    DeliveryUpdated {
        /// Message whose delivery state changed.
        message_id: String,
        /// Whether at least one peer acknowledged receipt.
        delivered: bool,
    },
    /// Transfer progress or completion updated for an attachment message.
    TransferUpdated {
        /// Message whose attachment progress changed.
        message_id: String,
    },
}

/// Computes a deterministic direct-message conversation ID shared by both peers.
///
/// Sorting the two peer IDs guarantees both devices independently compute the
/// exact same conversation ID without a setup round-trip.
pub fn dm_conversation_id(peer_a: &str, peer_b: &str) -> String {
    if peer_a <= peer_b {
        format!("dm:{peer_a}:{peer_b}")
    } else {
        format!("dm:{peer_b}:{peer_a}")
    }
}

/// Formats a byte count into a compact human-readable string (`420 B`, `12.4 KB`, `3.8 MB`).
pub fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Sanitizes an incoming filename so received attachments can never escape the
/// downloads directory.
pub fn sanitize_file_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('.');
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '\0')
        .take(180)
        .collect();
    if cleaned.is_empty() {
        "received-file".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dm_conversation_id_is_symmetric() {
        assert_eq!(
            dm_conversation_id("12D3KooWB", "12D3KooWA"),
            dm_conversation_id("12D3KooWA", "12D3KooWB")
        );
        assert_eq!(dm_conversation_id("peer-a", "peer-b"), "dm:peer-a:peer-b");
    }

    #[test]
    fn trust_tier_isolates_friends_from_clipboard_sync() {
        assert!(TrustTier::SelfDevice.allows_clipboard_sync());
        assert!(!TrustTier::Friend.allows_clipboard_sync());
        assert_eq!(TrustTier::parse("friend"), TrustTier::Friend);
        assert_eq!(TrustTier::parse("self_device"), TrustTier::SelfDevice);
        assert_eq!(TrustTier::parse("unknown"), TrustTier::SelfDevice);
    }

    #[test]
    fn sanitize_file_name_strips_traversal_and_control_chars() {
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\Users\\a\\demo.mp4"), "demo.mp4");
        assert_eq!(sanitize_file_name("..."), "received-file");
        assert_eq!(sanitize_file_name("report\x00.pdf"), "report.pdf");
    }

    #[test]
    fn format_byte_size_scales_cleanly() {
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(2048), "2.0 KB");
        assert_eq!(format_byte_size(5 * 1024 * 1024), "5.0 MB");
    }
}
