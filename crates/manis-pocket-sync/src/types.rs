use crate::register::{ClipboardUpdate, Revision};
use serde::{Deserialize, Serialize};

/// Information about a discovered or paired peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub peer_id: String,
    pub display_name: String,
    pub addresses: Vec<String>,
    pub is_connected: bool,
}

/// A syncable clipboard item serialized from Swift.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncItem {
    pub id: String,
    pub application: Option<String>,
    pub first_copied_at: String,
    pub last_copied_at: String,
    pub number_of_copies: i64,
    pub pin: Option<String>,
    pub title: String,
    pub contents: Vec<SyncItemContent>,
    pub sync_timestamp: String,
    pub sync_source: String,
}

/// One content variant of a clipboard item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncItemContent {
    #[serde(rename = "type")]
    pub content_type: String,
    pub value: Option<String>,
}

/// Legacy history messages retained for the existing C ABI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncMessage {
    ItemAdded {
        item_json: String,
    },
    ItemDeleted {
        id: String,
        timestamp: String,
    },
    ItemUpdated {
        item_json: String,
    },
    Heartbeat {
        device_id: String,
        timestamp: String,
    },
}

/// Pairing messages on the signed discovery topic. Both users must confirm the
/// same short code before either peer is authorized to receive clipboard data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PairingMessage {
    Request {
        session_id: String,
        target_peer_id: String,
        device_name: String,
    },
    Confirm {
        session_id: String,
        target_peer_id: String,
        /// Makes every repeat a distinct message: gossipsub drops a message whose
        /// id it has already seen, so a byte-identical resend never reaches the
        /// peer, which is exactly the case that needs healing.
        #[serde(default)]
        nonce: u64,
    },
    Reject {
        session_id: String,
        target_peer_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClipboardRequest {
    /// Exchange revisions when a connection starts or a delivery needs repair.
    Head {
        known: Option<Revision>,
    },
    Apply {
        update: ClipboardUpdate,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApplyStatus {
    Applied,
    Stale,
    Retry,
    Invalid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClipboardResponse {
    Head {
        head: Option<Revision>,
        update: Option<ClipboardUpdate>,
    },
    Apply {
        status: ApplyStatus,
    },
}

/// Sync request for initial/reconnection bulk sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BulkSyncMessage {
    Request { since_timestamp: String },
    Response { items_json: String },
}

/// Unified event sent from Rust to platform shell via a single callback.
/// All events are JSON-serialized and dispatched to the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SyncEvent {
    #[serde(rename = "peer_discovered")]
    PeerDiscovered { peer: PeerInfo },
    #[serde(rename = "peer_lost")]
    PeerLost { peer_id: String },
    #[serde(rename = "pairing_request")]
    PairingRequest {
        peer_id: String,
        display_name: String,
        pin: String,
    },
    #[serde(rename = "pairing_complete")]
    PairingComplete { peer_id: String, success: bool },
    #[serde(rename = "item_received")]
    ItemReceived { item_json: String, peer_id: String },
    #[serde(rename = "current_clipboard_received")]
    CurrentClipboardReceived {
        event_id: String,
        peer_id: String,
        /// `None` means the peer's clipboard was cleared. Otherwise the payload
        /// is a plain MIME type (`text/plain;charset=utf-8` or `image/png`)
        /// with base64 data, so binary content can travel to the platform shell.
        content: Option<SyncItemContent>,
    },
    #[serde(rename = "item_deleted")]
    ItemDeleted { item_id: String },
    #[serde(rename = "item_updated")]
    ItemUpdated { item_json: String },
    #[serde(rename = "error")]
    Error { code: i32, message: String },
    #[serde(rename = "listening")]
    Listening { address: String },
    #[serde(rename = "file_request")]
    FileRequestReceived {
        peer_id: String,
        request_id: String,
        file_path: String,
        offset: u64,
    },
    #[serde(rename = "file_chunk")]
    FileChunkReceived {
        request_id: String,
        file_name: String,
        file_size: u64,
        chunk_index: u32,
        total_chunks: u32,
        data: Vec<u8>,
    },
    #[serde(rename = "file_complete")]
    FileDownloadComplete {
        request_id: String,
        file_path: String,
        success: bool,
    },
    #[serde(rename = "chat_message_received")]
    ChatMessageReceived {
        peer_id: String,
        envelope: Box<ChatEnvelope>,
        /// Base64-encoded inline image payload when present.
        inline_b64: Option<String>,
    },
    #[serde(rename = "chat_group_synced")]
    ChatGroupSynced {
        peer_id: String,
        conversation_id: String,
        title: String,
        member_peer_ids: Vec<String>,
        created_at: i64,
    },
    #[serde(rename = "chat_delivery_updated")]
    ChatDeliveryUpdated {
        message_id: String,
        peer_id: String,
        delivered: bool,
    },
    #[serde(rename = "chat_file_chunk_received")]
    ChatFileChunkReceived {
        peer_id: String,
        message_id: String,
        conversation_id: String,
        chunk_index: u32,
        total_chunks: u32,
        data_b64: String,
    },
    #[serde(rename = "chat_transfer_progress")]
    ChatTransferProgress {
        message_id: String,
        peer_id: String,
        transferred_bytes: u64,
        total_bytes: u64,
    },
    #[serde(rename = "chat_transfer_complete")]
    ChatTransferComplete {
        message_id: String,
        peer_id: String,
        success: bool,
        error: Option<String>,
    },
    #[serde(rename = "chat_share_revoked")]
    ChatShareRevoked {
        peer_id: String,
        share_id: String,
        conversation_id: String,
    },
    #[serde(rename = "chat_share_access_changed")]
    ChatShareAccessChanged {
        peer_id: String,
        share_id: String,
        conversation_id: String,
        access_mode: String,
    },
    /// Emitted when a peer's reachable multi-NIC routes or active interface change.
    #[serde(rename = "peer_route_updated")]
    PeerRouteUpdated {
        peer_id: String,
        display_name: String,
        active_addr: Option<String>,
        addresses: Vec<String>,
    },
    /// Serverless direct P2P screen-share request received from a paired peer.
    #[serde(rename = "screen_share_requested")]
    ScreenShareRequested {
        peer_id: String,
        session_id: String,
        requester_name: String,
    },
    /// Serverless direct P2P screen-share offer containing multi-NIC stream URLs.
    #[serde(rename = "screen_share_offered")]
    ScreenShareOffered {
        peer_id: String,
        session_id: String,
        host_name: String,
        urls: Vec<String>,
        width: u32,
        height: u32,
        fps: u8,
    },
    /// Notification that a P2P screen-share session was stopped by either side.
    #[serde(rename = "screen_share_stopped")]
    ScreenShareStopped { peer_id: String, session_id: String },
    /// WebRTC signaling envelope (SDP offer/answer or ICE candidate) exchanged over libp2p.
    #[serde(rename = "screen_share_signal")]
    ScreenShareSignal {
        peer_id: String,
        session_id: String,
        kind: String,
        payload: String,
    },
}

/// Direct, paired-only clipboard state protocol.
pub const CLIPBOARD_PROTOCOL: &str = "/manis-pocket-sync/clipboard/3";

/// Direct, paired-only multi-device chat and chunked file copy protocol.
pub const CHAT_PROTOCOL: &str = "/manis-pocket-sync/chat/1";

/// Chunk size used when streaming file copies peer-to-peer (256 KiB).
pub const CHAT_FILE_CHUNK_BYTES: usize = 256 * 1024;

/// Metadata attached to a `file_copy` chat envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatFileMeta {
    pub file_name: String,
    pub file_size: u64,
    pub sha256: String,
    pub total_chunks: u32,
    pub chunk_size: u32,
}

/// Metadata attached to a zero-download `file_share` chat envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatShareMeta {
    pub share_id: String,
    pub display_name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub access_mode: String,
    pub protocol: String,
    pub urls: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// Wire envelope for a multi-device chat message (text, inline image, file header, or network share).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEnvelope {
    pub message_id: String,
    pub conversation_id: String,
    pub conversation_kind: String,
    pub conversation_title: String,
    pub member_peer_ids: Vec<String>,
    pub sender_name: String,
    pub kind: String,
    pub body: String,
    #[serde(default)]
    pub file_meta: Option<ChatFileMeta>,
    #[serde(default)]
    pub share_meta: Option<ChatShareMeta>,
    pub created_at: i64,
}

/// Request-response frames exchanged over [`CHAT_PROTOCOL`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChatWireRequest {
    Message {
        envelope: Box<ChatEnvelope>,
        /// Optional inline bytes (used for images <= 4 MiB).
        #[serde(default)]
        inline_bytes: Option<Vec<u8>>,
    },
    FileChunk {
        message_id: String,
        conversation_id: String,
        chunk_index: u32,
        total_chunks: u32,
        data: Vec<u8>,
    },
    GroupSync {
        conversation_id: String,
        title: String,
        member_peer_ids: Vec<String>,
        created_at: i64,
    },
    ShareRevoked {
        share_id: String,
        conversation_id: String,
    },
    ShareAccessChanged {
        share_id: String,
        conversation_id: String,
        access_mode: String,
    },
    ScreenShareRequest {
        session_id: String,
        requester_name: String,
    },
    ScreenShareOffer {
        session_id: String,
        host_name: String,
        urls: Vec<String>,
        width: u32,
        height: u32,
        fps: u8,
    },
    ScreenShareStop {
        session_id: String,
    },
    /// WebRTC signaling envelope (SDP offer/answer or ICE candidate) for high-FPS screen sharing.
    ScreenShareSignal {
        session_id: String,
        kind: String,
        payload: String,
    },
}

/// Acknowledgement returned over [`CHAT_PROTOCOL`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChatWireResponse {
    Ack { ok: bool, error: Option<String> },
}

/// Protocol name for pairing request-response.
pub const PAIRING_PROTOCOL: &str = "/manis-pocket-sync/pairing/2";

/// Protocol name for bulk sync request-response.
pub const BULK_SYNC_PROTOCOL: &str = "/manis-pocket-sync/bulk/1";

/// Fixed listen port for reliable reconnection.
pub const LISTEN_PORT: u16 = 31774;

// ── File transfer ─────────────────────────────────────────────────

/// Protocol name for file transfer request-response.
pub const FILE_TRANSFER_PROTOCOL: &str = "/manis-pocket-sync/file/1";

/// Metadata extracted from a file clipboard item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub name: String,
    pub size: u64,
}

/// Request to download a file chunk from a peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRequest {
    pub request_id: String,
    pub file_path: String,
    pub offset: u64,
}

/// Response containing a chunk of file data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChunk {
    pub request_id: String,
    pub file_name: String,
    pub file_size: u64,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub data: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_events_carry_only_the_content_payload() {
        let event = SyncEvent::CurrentClipboardReceived {
            event_id: "e".into(),
            peer_id: "p".into(),
            content: Some(SyncItemContent {
                content_type: "image/png".into(),
                value: Some("aGk=".into()),
            }),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"content\""));
        assert!(
            !json.contains("\"text\""),
            "text field must be gone: {json}"
        );
    }
}
