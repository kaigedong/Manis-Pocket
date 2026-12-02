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
    /// Zero-download network file/directory share over HTTP Range + WebDAV.
    FileShare,
}

impl MessageKind {
    /// Canonical string persisted in SQLite (`"text"`, `"image"`, `"file_copy"`, or `"file_share"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::FileCopy => "file_copy",
            Self::FileShare => "file_share",
        }
    }

    /// Parses a persisted message kind.
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "image" => Self::Image,
            "file_copy" => Self::FileCopy,
            "file_share" => Self::FileShare,
            _ => Self::Text,
        }
    }
}

/// Access permission tier granted to a network file/directory share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShareAccessMode {
    /// Default safe mode: remote peers can browse, stream, and read without modifying host files.
    #[default]
    ReadOnly,
    /// Collaborative mode: remote peers can also create, edit, rename, and delete within the shared root.
    ReadWrite,
}

impl ShareAccessMode {
    /// Canonical string persisted in SQLite and sent on the wire (`"read_only"` or `"read_write"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
        }
    }

    /// Parses a persisted or wire access mode, defaulting safely to [`Self::ReadOnly`].
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "read_write" => Self::ReadWrite,
            _ => Self::ReadOnly,
        }
    }

    /// Returns whether mutating WebDAV operations are permitted.
    pub fn is_read_write(self) -> bool {
        matches!(self, Self::ReadWrite)
    }
}

/// A zero-download network share hosted locally or received from a paired peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileShare {
    /// Stable share identifier (`shr:<uuid>`).
    pub id: String,
    /// Conversation in which this share was announced.
    pub conversation_id: String,
    /// Peer ID of the device hosting the shared path.
    pub owner_peer_id: String,
    /// Human-readable device name of the host.
    pub owner_name: String,
    /// True if hosted by this device; false if received from a remote peer.
    pub is_local: bool,
    /// Canonical local filesystem path (present only for local shares).
    pub root_path: Option<String>,
    /// Display name of the shared file or directory.
    pub display_name: String,
    /// True if the shared path is a directory (WebDAV mountable).
    pub is_dir: bool,
    /// Byte size of the shared file (or 0 for directories).
    pub size_bytes: u64,
    /// Permission level (`ReadOnly` vs `ReadWrite`).
    pub access_mode: ShareAccessMode,
    /// Transport protocol label (`"http_webdav"`).
    pub protocol: String,
    /// Ordered reachable HTTP/WebDAV URLs (LAN first, then overlay/loopback).
    pub urls: Vec<String>,
    /// Random capability token embedded in the share URLs (local shares only).
    pub token: String,
    /// Creation time in Unix epoch milliseconds.
    pub created_at: i64,
    /// Optional expiry timestamp in Unix epoch milliseconds.
    pub expires_at: Option<i64>,
    /// True once the host has revoked this share.
    pub revoked: bool,
}

impl FileShare {
    /// Returns the preferred primary URL for opening, streaming, or mounting this share.
    pub fn primary_url(&self) -> Option<&str> {
        self.urls.first().map(String::as_str)
    }

    /// Returns whether this share is currently active (not revoked and not expired).
    pub fn is_active(&self) -> bool {
        if self.revoked {
            return false;
        }
        if let Some(exp) = self.expires_at {
            return chrono::Utc::now().timestamp_millis() < exp;
        }
        true
    }
}

/// A paired peer record including its trust tier, multi-NIC route book, and auto-connect preference.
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
    /// All known reachable multiaddrs (LAN, ZeroTier, etc.) prioritized by route quality.
    #[serde(default)]
    pub addresses: Vec<String>,
    /// Most recent multiaddr that successfully established a connection.
    #[serde(default)]
    pub last_good_addr: Option<String>,
    /// Whether to reconnect automatically when the peer is seen or on startup (Bluetooth-like).
    #[serde(default = "default_auto_connect")]
    pub auto_connect: bool,
}

fn default_auto_connect() -> bool {
    true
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
    /// Payload kind (`text`, `image`, `file_copy`, `file_share`).
    pub kind: MessageKind,
    /// Text body, caption, or fallback filename.
    pub body: String,
    /// Original filename for image, file copy, or network share messages.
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
    /// Optional reference into `file_shares.id` when `kind == MessageKind::FileShare`.
    #[serde(default)]
    pub share_id: Option<String>,
    /// Creation time in Unix epoch milliseconds.
    pub created_at: i64,
    /// Message delivery state (`"pending"`, `"sent"`, `"delivered"`, `"failed"`).
    pub delivery_state: String,
}

/// Real-time chat/transfer notification forwarded from the sync engine to the UI.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    /// A network share was created, updated (RO/RW), or revoked.
    ShareUpdated {
        /// Share identifier affected.
        share_id: String,
    },
    /// A `SelfDevice` peer requested to view our screen (used to spin up a WebRTC host session).
    ScreenShareRequested {
        /// Peer ID requesting the screen stream.
        peer_id: String,
        /// Stable session ID.
        session_id: String,
        /// Requesting device display name.
        requester_name: String,
    },
    /// A serverless P2P screen-sharing offer arrived from a `SelfDevice` peer.
    ScreenShareOffered {
        /// Peer ID hosting the screen stream.
        peer_id: String,
        /// Stable session ID.
        session_id: String,
        /// Host device display name.
        host_name: String,
        /// Ordered direct multi-NIC frame URLs (legacy/Android HTTP fallback).
        urls: Vec<String>,
        /// Optional width hint in pixels.
        width: u32,
        /// Optional height hint in pixels.
        height: u32,
        /// Target refresh rate hint.
        fps: u8,
    },
    /// WebRTC signaling envelope (SDP offer/answer or ICE candidate) for an active screen session.
    ScreenShareSignal {
        /// Remote `SelfDevice` peer ID.
        peer_id: String,
        /// Stable session ID.
        session_id: String,
        /// Signal type (`"webrtc_offer"`, `"webrtc_answer"`, `"ice_candidate"`).
        kind: String,
        /// Signal payload (SDP or serialized ICE candidate).
        payload: String,
    },
    /// A P2P screen-sharing session was stopped by either side.
    ScreenShareStopped {
        /// Session identifier that ended.
        session_id: String,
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
