use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use manis_pocket_sync::register::{ClipboardValue, SHAREABLE_IMAGE_MIME};
use manis_pocket_sync::{
    ChatEnvelope, NetworkManager, ScreenGrant, ShareGrant, ShareRegistry, ShareServer, SharedState,
    SyncCommand, SyncEvent, SyncState, build_screen_url, configured_share_port,
};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::chat::{
    ChatMessage, ChatSyncEvent, Conversation, ConversationKind, FileShare, MessageKind,
    ShareAccessMode, TrustTier, dm_conversation_id, sanitize_file_name,
};
use crate::model::{ClipboardContent, ClipboardItem, CoreError};
use crate::platform::ClipboardObserver;
use crate::storage::Storage;

/// Callback invoked whenever incoming P2P chat or file-transfer state changes.
pub type ChatListener = Arc<dyn Fn(ChatSyncEvent) + Send + Sync>;

/// Startup configuration for [`SyncEngine`].
pub struct SyncEngineConfig {
    /// Human-readable name advertised to peers.
    pub device_name: String,
    /// Stable device identifier.
    pub device_id: String,
    /// Platform clipboard/pairing event observer.
    pub observer: Arc<dyn ClipboardObserver>,
    /// Persisted Ed25519 keypair bytes for stable libp2p peer ID.
    pub stored_keypair: Option<Vec<u8>>,
    /// All paired peer IDs (both `self_device` and `friend`).
    pub initial_paired_peer_ids: Vec<String>,
    /// Subset of paired peer IDs permitted to sync clipboards (`self_device` only).
    pub initial_clipboard_peer_ids: Vec<String>,
    /// Persisted multi-NIC route book per paired peer: `(peer_id, last_good_addr, addresses, auto_connect)`.
    pub initial_peer_routes: Vec<(String, Option<String>, Vec<String>, bool)>,
    /// Optional path to persist clipboard register state.
    pub clipboard_store: Option<PathBuf>,
    /// Shared SQLite storage used to persist incoming chat & file transfers.
    pub storage: Arc<Mutex<Storage>>,
    /// Directory where received chat images & file copies are stored.
    pub downloads_dir: PathBuf,
    /// Shared listener slot notified on chat/transfer changes.
    pub chat_listener: Arc<Mutex<Option<ChatListener>>>,
}

/// Tracks an in-progress incoming chunked file transfer on disk.
struct InboundFileAssembly {
    part_path: PathBuf,
    downloads_dir: PathBuf,
    file_name: String,
    expected_size: u64,
    expected_sha256: String,
    chunk_size: u32,
    total_chunks: u32,
    received_chunks: u32,
    received_bytes: u64,
}

/// P2P sync engine wrapping manis-pocket-sync's NetworkManager.
/// Routes all events through the platform's `ClipboardObserver` implementation.
pub struct SyncEngine {
    /// Held only to keep the shared state alive for as long as the engine runs.
    #[allow(dead_code)]
    state: SharedState,
    command_tx: mpsc::UnboundedSender<SyncCommand>,
    #[allow(dead_code)]
    observer: Arc<dyn ClipboardObserver>,
    /// Local libp2p peer ID derived from the persisted Ed25519 keypair.
    local_peer_id: String,
    /// Live set of currently connected peer IDs (updated from events).
    connected_peers: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Active network file-share grant registry backed by the embedded HTTP/WebDAV server.
    share_registry: ShareRegistry,
    /// Bound TCP port of the embedded HTTP/WebDAV share server (0 if failed to bind).
    share_port: Arc<AtomicU16>,
    /// Non-loopback IPv4 addresses advertised by this host (ordered LAN first).
    advertised_hosts: Arc<Mutex<Vec<String>>>,
}

impl SyncEngine {
    /// Create and start the sync engine.
    /// Spawns a background thread with its own tokio runtime for the libp2p network.
    pub fn start(config: SyncEngineConfig) -> Result<(Self, Vec<u8>), CoreError> {
        let SyncEngineConfig {
            device_name,
            device_id,
            observer,
            stored_keypair,
            initial_paired_peer_ids,
            initial_clipboard_peer_ids,
            initial_peer_routes,
            clipboard_store,
            storage,
            downloads_dir,
            chat_listener,
        } = config;

        let local_key = if let Some(ref bytes) = stored_keypair {
            libp2p::identity::Keypair::from_protobuf_encoding(bytes).map_err(|e| {
                CoreError::Sync {
                    msg: format!("Invalid stored keypair: {}", e),
                }
            })?
        } else {
            libp2p::identity::Keypair::generate_ed25519()
        };
        let local_peer_id = libp2p::PeerId::from(local_key.public()).to_string();
        let keypair_bytes = local_key
            .to_protobuf_encoding()
            .map_err(|e| CoreError::Sync {
                msg: format!("Failed to encode keypair: {}", e),
            })?;

        let sync_state = SyncState::new(&device_name, &device_id).map_err(|e| CoreError::Sync {
            msg: format!("Failed to create sync state: {:?}", e),
        })?;
        let state = Arc::new(Mutex::new(sync_state));
        let obs = observer.clone();

        let connected = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let connected_clone = connected.clone();
        let advertised_hosts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let advertised_hosts_cb = advertised_hosts.clone();
        let share_registry = ShareRegistry::new();
        let share_port = Arc::new(AtomicU16::new(0));
        let inbound_files: Arc<Mutex<HashMap<String, InboundFileAssembly>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Restore any active local network shares persisted before restart.
        if let Ok(guard) = storage.lock()
            && let Ok(shares) = guard.list_file_shares()
        {
            for share in shares {
                if share.is_local
                    && share.is_active()
                    && let Some(ref root) = share.root_path
                    && let Ok(canonical_root) = std::fs::canonicalize(root)
                {
                    share_registry.register(ShareGrant {
                        share_id: share.id,
                        token: share.token,
                        canonical_root,
                        display_name: share.display_name,
                        is_dir: share.is_dir,
                        read_write: share.access_mode.is_read_write(),
                        expires_at: share.expires_at,
                        revoked: false,
                    });
                }
            }
        }

        let (command_tx, command_rx) = mpsc::unbounded_channel();

        // Register the unified event callback — dispatches clipboard events to
        // `ClipboardObserver` and persists/notifies chat & file transfer events.
        {
            let obs = observer.clone();
            let storage = storage.clone();
            let downloads_dir = downloads_dir.clone();
            let chat_listener = chat_listener.clone();
            let local_peer_id_cb = local_peer_id.clone();
            let inbound_files = inbound_files.clone();
            let command_tx_cb = command_tx.clone();
            let share_registry_cb = share_registry.clone();
            let share_port_cb = share_port.clone();
            let device_name_cb = device_name.clone();
            state
                .lock()
                .unwrap()
                .on_event
                .lock()
                .replace(Box::new(move |json: &str| {
                    if let Ok(event) = serde_json::from_str::<SyncEvent>(json) {
                        match event {
                            SyncEvent::ItemReceived { item_json, peer_id } => {
                                if let Ok(mut item) = Self::deserialize_item(&item_json) {
                                    item.sync_source = Some(peer_id);
                                    obs.on_item_received(item);
                                }
                            }
                            SyncEvent::CurrentClipboardReceived {
                                event_id,
                                peer_id,
                                content,
                            } => {
                                let now = chrono::Utc::now().timestamp_millis();
                                let bytes = content.as_ref().and_then(|payload| {
                                    base64::engine::general_purpose::STANDARD
                                        .decode(payload.value.as_deref()?)
                                        .ok()
                                });
                                let contents = match (&content, bytes) {
                                    (Some(payload), Some(bytes)) => vec![ClipboardContent {
                                        content_type: payload.content_type.clone(),
                                        value: Some(bytes),
                                    }],
                                    _ => Vec::new(),
                                };
                                // Only text payloads carry a searchable title; an
                                // image is identified by its preview in the UI.
                                let title = contents
                                    .first()
                                    .filter(|entry| entry.content_type.starts_with("text/"))
                                    .and_then(|entry| entry.value.as_ref())
                                    .and_then(|value| String::from_utf8(value.clone()).ok())
                                    .map(|text| text.chars().take(120).collect())
                                    .unwrap_or_default();
                                obs.on_item_received(ClipboardItem {
                                    id: event_id,
                                    application: None,
                                    first_copied_at: now,
                                    last_copied_at: now,
                                    number_of_copies: 1,
                                    pin: None,
                                    title,
                                    contents,
                                    sync_timestamp: now,
                                    sync_source: Some(peer_id),
                                    sync_deleted: false,
                                });
                            }
                            SyncEvent::ItemDeleted { item_id } => {
                                obs.on_item_deleted(item_id);
                            }
                            SyncEvent::ItemUpdated { item_json } => {
                                if let Ok(item) = Self::deserialize_item(&item_json) {
                                    obs.on_item_updated(item);
                                }
                            }
                            SyncEvent::PeerDiscovered { peer } => {
                                if peer.is_connected {
                                    connected_clone.lock().unwrap().insert(peer.peer_id.clone());
                                } else {
                                    connected_clone.lock().unwrap().remove(&peer.peer_id);
                                }
                                obs.on_peer_discovered(
                                    peer.peer_id,
                                    peer.display_name,
                                    peer.addresses,
                                    peer.is_connected,
                                );
                            }
                            SyncEvent::PeerLost { peer_id } => {
                                connected_clone.lock().unwrap().remove(&peer_id);
                                obs.on_peer_lost(peer_id);
                            }
                            SyncEvent::PairingRequest {
                                peer_id,
                                display_name,
                                pin,
                            } => {
                                obs.on_pairing_request(peer_id, display_name, pin);
                            }
                            SyncEvent::PairingComplete { peer_id, success } => {
                                obs.on_pairing_complete(peer_id, success);
                            }
                            SyncEvent::Listening { address } => {
                                record_listening_ipv4(&advertised_hosts_cb, &address);
                                obs.on_listening(address);
                            }
                            SyncEvent::Error { code, message } => {
                                obs.on_error(code, message);
                            }
                            SyncEvent::FileRequestReceived { .. } => {
                                // Handled by NetworkManager internally
                            }
                            SyncEvent::FileChunkReceived {
                                request_id,
                                file_name,
                                file_size,
                                chunk_index,
                                total_chunks,
                                data,
                            } => {
                                obs.on_file_chunk(
                                    request_id,
                                    file_name,
                                    file_size as i64,
                                    chunk_index as i32,
                                    total_chunks as i32,
                                    data,
                                );
                            }
                            SyncEvent::FileDownloadComplete {
                                request_id,
                                file_path,
                                success,
                            } => {
                                obs.on_file_download_complete(request_id, file_path, success);
                            }
                            SyncEvent::ChatMessageReceived {
                                peer_id,
                                envelope,
                                inline_b64,
                            } => {
                                handle_incoming_chat_message(
                                    &storage,
                                    &downloads_dir,
                                    &inbound_files,
                                    &local_peer_id_cb,
                                    &peer_id,
                                    *envelope,
                                    inline_b64,
                                    &chat_listener,
                                );
                            }
                            SyncEvent::ChatGroupSynced {
                                peer_id,
                                conversation_id,
                                title,
                                member_peer_ids,
                                created_at,
                            } => {
                                handle_incoming_group_sync(
                                    &storage,
                                    &local_peer_id_cb,
                                    &peer_id,
                                    conversation_id,
                                    title,
                                    member_peer_ids,
                                    created_at,
                                    &chat_listener,
                                );
                            }
                            SyncEvent::ChatDeliveryUpdated {
                                message_id,
                                delivered,
                                ..
                            } => {
                                let state_str = if delivered { "delivered" } else { "failed" };
                                if let Ok(guard) = storage.lock() {
                                    let _ = guard.update_message_delivery(&message_id, state_str);
                                }
                                notify_chat(
                                    &chat_listener,
                                    ChatSyncEvent::DeliveryUpdated {
                                        message_id,
                                        delivered,
                                    },
                                );
                            }
                            SyncEvent::ChatFileChunkReceived {
                                message_id,
                                chunk_index,
                                total_chunks,
                                data_b64,
                                ..
                            } => {
                                handle_incoming_chat_file_chunk(
                                    &storage,
                                    &inbound_files,
                                    &message_id,
                                    chunk_index,
                                    total_chunks,
                                    &data_b64,
                                    &chat_listener,
                                );
                            }
                            SyncEvent::ChatTransferProgress {
                                message_id,
                                transferred_bytes,
                                total_bytes,
                                ..
                            } => {
                                let progress = if total_bytes == 0 {
                                    1.0
                                } else {
                                    (transferred_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)
                                };
                                if let Ok(guard) = storage.lock() {
                                    let _ = guard.update_message_transfer(
                                        &message_id,
                                        None,
                                        "sending",
                                        progress,
                                    );
                                }
                                notify_chat(
                                    &chat_listener,
                                    ChatSyncEvent::TransferUpdated { message_id },
                                );
                            }
                            SyncEvent::ChatTransferComplete {
                                message_id,
                                success,
                                ..
                            } => {
                                if let Ok(guard) = storage.lock() {
                                    let _ = guard.update_message_transfer(
                                        &message_id,
                                        None,
                                        if success { "completed" } else { "failed" },
                                        if success { 1.0 } else { 0.0 },
                                    );
                                    let _ = guard.update_message_delivery(
                                        &message_id,
                                        if success { "delivered" } else { "failed" },
                                    );
                                }
                                notify_chat(
                                    &chat_listener,
                                    ChatSyncEvent::TransferUpdated { message_id },
                                );
                            }
                            SyncEvent::ChatShareRevoked { share_id, .. } => {
                                if let Ok(guard) = storage.lock() {
                                    let _ = guard.revoke_file_share(&share_id);
                                }
                                notify_chat(
                                    &chat_listener,
                                    ChatSyncEvent::ShareUpdated { share_id },
                                );
                            }
                            SyncEvent::ChatShareAccessChanged {
                                share_id,
                                access_mode,
                                ..
                            } => {
                                let mode = ShareAccessMode::parse(&access_mode);
                                if let Ok(guard) = storage.lock() {
                                    let _ = guard.update_file_share_access_mode(&share_id, mode);
                                }
                                notify_chat(
                                    &chat_listener,
                                    ChatSyncEvent::ShareUpdated { share_id },
                                );
                            }
                            SyncEvent::PeerRouteUpdated {
                                peer_id,
                                display_name,
                                active_addr,
                                addresses,
                            } => {
                                if let Ok(guard) = storage.lock() {
                                    let name_opt = if display_name.trim().is_empty() {
                                        None
                                    } else {
                                        Some(display_name.as_str())
                                    };
                                    let _ = guard.update_peer_routes(
                                        &peer_id,
                                        name_opt,
                                        active_addr.as_deref(),
                                        &addresses,
                                    );
                                }
                            }
                            SyncEvent::ScreenShareRequested {
                                peer_id,
                                session_id,
                                requester_name,
                            } => {
                                // Security gate: only paired `SelfDevice` peers may view our screen.
                                let allowed = storage
                                    .lock()
                                    .map(|g| {
                                        g.get_peer_trust_tier(&peer_id) == TrustTier::SelfDevice
                                    })
                                    .unwrap_or(false);
                                let port = share_port_cb.load(Ordering::Relaxed);
                                if allowed {
                                    if port > 0 {
                                        let token = uuid::Uuid::new_v4().simple().to_string();
                                        let expires_at = chrono::Utc::now().timestamp_millis()
                                            + 2 * 60 * 60 * 1000;
                                        share_registry_cb.register_screen(ScreenGrant {
                                            session_id: session_id.clone(),
                                            token: token.clone(),
                                            expires_at: Some(expires_at),
                                            revoked: false,
                                        });
                                        let hosts = resolve_advertised_hosts(&advertised_hosts_cb);
                                        let urls: Vec<String> = hosts
                                            .iter()
                                            .map(|h| build_screen_url(h, port, &session_id, &token))
                                            .collect();
                                        let _ =
                                            command_tx_cb.send(SyncCommand::SendScreenShareOffer {
                                                peer_id: peer_id.clone(),
                                                session_id: session_id.clone(),
                                                host_name: device_name_cb.clone(),
                                                urls,
                                                width: 0,
                                                height: 0,
                                                fps: 60,
                                            });
                                    }
                                    notify_chat(
                                        &chat_listener,
                                        ChatSyncEvent::ScreenShareRequested {
                                            peer_id,
                                            session_id,
                                            requester_name,
                                        },
                                    );
                                }
                            }
                            SyncEvent::ScreenShareOffered {
                                peer_id,
                                session_id,
                                host_name,
                                urls,
                                width,
                                height,
                                fps,
                            } => {
                                notify_chat(
                                    &chat_listener,
                                    ChatSyncEvent::ScreenShareOffered {
                                        peer_id,
                                        session_id,
                                        host_name,
                                        urls,
                                        width,
                                        height,
                                        fps,
                                    },
                                );
                            }
                            SyncEvent::ScreenShareSignal {
                                peer_id,
                                session_id,
                                kind,
                                payload,
                            } => {
                                // Security gate: ignore WebRTC signaling from non-SelfDevice peers.
                                let allowed = storage
                                    .lock()
                                    .map(|g| {
                                        g.get_peer_trust_tier(&peer_id) == TrustTier::SelfDevice
                                    })
                                    .unwrap_or(false);
                                if allowed {
                                    notify_chat(
                                        &chat_listener,
                                        ChatSyncEvent::ScreenShareSignal {
                                            peer_id,
                                            session_id,
                                            kind,
                                            payload,
                                        },
                                    );
                                }
                            }
                            SyncEvent::ScreenShareStopped { session_id, .. } => {
                                share_registry_cb.revoke_screen(&session_id);
                                notify_chat(
                                    &chat_listener,
                                    ChatSyncEvent::ScreenShareStopped { session_id },
                                );
                            }
                        }
                    }
                }));
        }

        let net_state = state.clone();
        let startup_observer = obs.clone();
        let server_registry = share_registry.clone();
        let share_port_thread = share_port.clone();
        let (port_tx, port_rx) = std::sync::mpsc::channel::<u16>();

        std::thread::spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(_) => {
                    let _ = port_tx.send(0);
                    return;
                }
            };
            // Start the embedded HTTP Range + WebDAV share server on the same Tokio runtime.
            let _share_server = rt.block_on(async {
                match ShareServer::start(configured_share_port(), server_registry).await {
                    Ok(server) => {
                        let bound = server.port();
                        share_port_thread.store(bound, Ordering::Relaxed);
                        let _ = port_tx.send(bound);
                        Some(server)
                    }
                    Err(e) => {
                        log::warn!("ShareServer failed to start: {e}");
                        let _ = port_tx.send(0);
                        None
                    }
                }
            });
            // The swarm opens sockets while it is built: on Linux mDNS resolves
            // interfaces through netlink, which needs a Tokio reactor context and
            // panics without one. Enter the runtime before constructing it.
            let manager = {
                let _guard = rt.enter();
                match clipboard_store {
                    Some(path) => {
                        NetworkManager::new_with_storage(command_rx, net_state, local_key, path)
                    }
                    None => NetworkManager::new(command_rx, net_state, local_key),
                }
            };
            let mut mgr = match manager {
                Ok(m) => m,
                Err(error) => {
                    startup_observer.on_error(
                        error as i32,
                        "Cannot initialize clipboard network or state".into(),
                    );
                    return;
                }
            };
            // Restore paired peers, clipboard-allowed subset, and multi-NIC route book before pumping events.
            mgr.set_initial_paired_peers(initial_paired_peer_ids);
            mgr.set_initial_clipboard_peers(initial_clipboard_peer_ids);
            mgr.set_initial_peer_routes(initial_peer_routes);
            rt.block_on(mgr.run());
        });

        let _ = port_rx.recv_timeout(Duration::from_secs(3));

        // Send StartDiscovery so peers can find us
        if let Err(e) = command_tx.send(SyncCommand::StartDiscovery) {
            log::error!("SyncEngine: failed to send StartDiscovery: {:?}", e);
        }

        Ok((
            SyncEngine {
                state,
                command_tx,
                observer: obs,
                local_peer_id,
                connected_peers: connected,
                share_registry,
                share_port,
                advertised_hosts,
            },
            keypair_bytes,
        ))
    }

    /// Returns this device's libp2p peer ID.
    pub fn local_peer_id(&self) -> &str {
        &self.local_peer_id
    }

    /// Stop the sync engine.
    pub fn stop(&self) {
        let _ = self.command_tx.send(SyncCommand::Shutdown);
    }
}

impl Drop for SyncEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

impl SyncEngine {
    fn send(&self, cmd: SyncCommand) {
        if let Err(e) = self.command_tx.send(cmd) {
            log::error!(
                "SyncEngine: failed to send command (network thread may have crashed): {:?}",
                e
            );
        }
    }

    // ── Peer management ───────────────────────────────────────────

    /// Dials an address entered by hand, for networks where mDNS is silent.
    pub fn add_peer_address(&self, address: &str) {
        self.send(SyncCommand::AddPeerAddress {
            address: address.to_string(),
        });
    }

    /// Starts looking for peers on the local network.
    pub fn start_discovery(&self) {
        self.send(SyncCommand::StartDiscovery);
    }

    /// Stops looking for peers on the local network.
    pub fn stop_discovery(&self) {
        self.send(SyncCommand::StopDiscovery);
    }

    // ── Pairing ───────────────────────────────────────────────────

    /// Asks a discovered peer to pair; its answer carries a six-digit code.
    pub fn request_pairing(&self, peer_id: &str) {
        self.send(SyncCommand::RequestPairing {
            peer_id: peer_id.to_string(),
        });
    }

    /// Accepts a pairing request after the user compared the code.
    pub fn accept_pairing(&self, peer_id: &str, pin: &str) {
        self.send(SyncCommand::AcceptPairing {
            peer_id: peer_id.to_string(),
            pin: pin.to_string(),
        });
    }

    /// Declines a pairing request.
    pub fn reject_pairing(&self, peer_id: &str) {
        self.send(SyncCommand::RejectPairing {
            peer_id: peer_id.to_string(),
        });
    }

    /// Drops a paired peer, disconnecting it if it is connected.
    pub fn unpair(&self, peer_id: &str) {
        self.send(SyncCommand::Unpair {
            peer_id: peer_id.to_string(),
        });
    }

    /// Updates whether automatic clipboard synchronization is permitted for `peer_id`.
    pub fn set_clipboard_sync_allowed(&self, peer_id: &str, allowed: bool) {
        self.send(SyncCommand::SetClipboardSyncAllowed {
            peer_id: peer_id.to_string(),
            allowed,
        });
    }

    // ── Multi-device chat & file copies ───────────────────────────

    /// Sends a text or inline-image chat message to `target_peers`.
    pub fn send_chat_message(
        &self,
        target_peers: Vec<String>,
        envelope: ChatEnvelope,
        inline_bytes: Option<Vec<u8>>,
    ) {
        self.send(SyncCommand::SendChatMessage {
            target_peers,
            envelope,
            inline_bytes,
        });
    }

    /// Announces a newly created group conversation to its members.
    pub fn send_group_sync(
        &self,
        target_peers: Vec<String>,
        conversation_id: String,
        title: String,
        member_peer_ids: Vec<String>,
        created_at: i64,
    ) {
        self.send(SyncCommand::SendGroupSync {
            target_peers,
            conversation_id,
            title,
            member_peer_ids,
            created_at,
        });
    }

    /// Streams a file copy in 256 KiB chunks to `target_peers`.
    pub fn send_chat_file(
        &self,
        target_peers: Vec<String>,
        envelope: ChatEnvelope,
        source_path: PathBuf,
    ) {
        self.send(SyncCommand::SendChatFile {
            target_peers,
            envelope,
            source_path,
        });
    }

    // ── Network file shares (Phase 3) ─────────────────────────────

    /// Returns the bound TCP port of the embedded HTTP Range + WebDAV share server.
    pub fn share_port(&self) -> u16 {
        self.share_port.load(Ordering::Relaxed)
    }

    /// Returns reachable IPv4 host addresses ordered with LAN interfaces first.
    pub fn advertised_hosts(&self) -> Vec<String> {
        resolve_advertised_hosts(&self.advertised_hosts)
    }

    // ── Bluetooth-style connection lifecycle & serverless screen sharing ──

    /// Manually connects to `peer_id` by probing all provided/saved interfaces sequentially.
    pub fn connect_peer(&self, peer_id: String, addresses: Vec<String>) {
        self.send(SyncCommand::ConnectPeer { peer_id, addresses });
    }

    /// Manually disconnects `peer_id` and pauses auto-reconnect until manually connected again.
    pub fn disconnect_peer(&self, peer_id: String) {
        self.send(SyncCommand::DisconnectPeer { peer_id });
    }

    /// Toggles automatic reconnection for `peer_id`.
    pub fn set_peer_auto_connect(&self, peer_id: String, enabled: bool) {
        self.send(SyncCommand::SetPeerAutoConnect { peer_id, enabled });
    }

    /// Requests a serverless P2P screen-sharing session from a connected `SelfDevice` peer.
    pub fn request_screen_share(
        &self,
        peer_id: String,
        session_id: String,
        requester_name: String,
    ) {
        self.send(SyncCommand::RequestScreenShare {
            peer_id,
            session_id,
            requester_name,
        });
    }

    /// Stops an active P2P screen-sharing session locally (revoking the stream) and notifies `peer_id`.
    pub fn stop_screen_share(&self, session_id: String, peer_id: Option<String>) {
        self.share_registry.revoke_screen(&session_id);
        if let Some(peer) = peer_id {
            self.send(SyncCommand::StopScreenShare {
                peer_id: peer,
                session_id,
            });
        }
    }

    /// Sends a WebRTC signaling message (SDP offer/answer or ICE candidate) to `peer_id`.
    pub fn send_screen_share_signal(
        &self,
        peer_id: String,
        session_id: String,
        kind: String,
        payload: String,
    ) {
        self.send(SyncCommand::SendScreenShareSignal {
            peer_id,
            session_id,
            kind,
            payload,
        });
    }

    /// Registers a local path grant in the running embedded HTTP/WebDAV share server.
    pub fn register_local_share(&self, grant: ShareGrant) {
        self.share_registry.register(grant);
    }

    /// Immediately revokes a local share in the embedded server (all subsequent HTTP/WebDAV requests get `410 Gone`).
    pub fn revoke_local_share(&self, share_id: &str) {
        self.share_registry.revoke(share_id);
    }

    /// Updates a local share's read/write capability in the embedded server immediately.
    pub fn set_local_share_read_write(&self, share_id: &str, read_write: bool) {
        self.share_registry.set_read_write(share_id, read_write);
    }

    /// Broadcasts share revocation to conversation peers over the chat protocol.
    pub fn send_share_revoked(
        &self,
        target_peers: Vec<String>,
        share_id: String,
        conversation_id: String,
    ) {
        self.send(SyncCommand::SendShareRevoked {
            target_peers,
            share_id,
            conversation_id,
        });
    }

    /// Broadcasts an access-mode update (`read_only` / `read_write`) to conversation peers.
    pub fn send_share_access_changed(
        &self,
        target_peers: Vec<String>,
        share_id: String,
        conversation_id: String,
        access_mode: String,
    ) {
        self.send(SyncCommand::SendShareAccessChanged {
            target_peers,
            share_id,
            conversation_id,
            access_mode,
        });
    }

    // ── Broadcast ─────────────────────────────────────────────────

    /// Sends a new entry to the paired peers.
    pub fn broadcast_item(&self, item: &ClipboardItem) {
        // Only shareable payloads are published. Returning early for anything
        // else (files, oversized images) leaves the peer's clipboard intact
        // instead of clearing it.
        if let Some(value) = Self::clipboard_value(item) {
            self.send(SyncCommand::ObserveLocalClipboard { value });
        }
    }

    /// Report the local system clipboard.
    ///
    /// `None` means the clipboard is genuinely empty and is the only case that
    /// clears the peer. An unsupported payload is skipped entirely.
    pub fn observe_local_clipboard(&self, content: Option<ClipboardContent>) {
        let value = match content {
            Some(content) => match Self::content_value(&content) {
                Some(value) => value,
                None => return,
            },
            None => ClipboardValue::Unavailable,
        };
        self.send(SyncCommand::ObserveLocalClipboard { value });
    }

    /// Reports whether the platform managed to apply a peer's clipboard value.
    pub fn confirm_current_clipboard(&self, event_id: &str, success: bool) {
        self.send(SyncCommand::CurrentClipboardApplied {
            event_id: event_id.to_owned(),
            success,
        });
    }

    /// Whether a clipboard event is safe to apply, or would overwrite what the
    /// user just copied here.
    pub fn should_apply_current_clipboard(&self, event_id: &str) -> bool {
        let (reply, result) = tokio::sync::oneshot::channel();
        if self
            .command_tx
            .send(SyncCommand::ShouldApplyCurrentClipboard {
                event_id: event_id.to_owned(),
                reply,
            })
            .is_err()
        {
            return false;
        }
        result.blocking_recv().unwrap_or(false)
    }

    /// Tells peers that an entry was deleted.
    pub fn broadcast_deletion(&self, item_id: &str) {
        self.send(SyncCommand::BroadcastDeletion {
            item_id: item_id.to_string(),
        });
    }

    /// Tells peers that an entry changed, e.g. its pin or its text.
    pub fn broadcast_update(&self, item: &ClipboardItem) {
        if let Some(json) = Self::serialize_item(item) {
            self.send(SyncCommand::BroadcastUpdate { item_json: json });
        }
    }

    // ── File transfer ────────────────────────────────────────────

    /// Asks a peer for the contents of one file, which file transfer serves.
    pub fn request_file(&self, peer_id: &str, file_path: &str) {
        let request_id = uuid::Uuid::new_v4().to_string();
        self.send(SyncCommand::SendFileChunk {
            peer_id: peer_id.to_string(),
            request_id,
            file_path: file_path.to_string(),
            offset: 0,
        });
    }

    /// Check if a peer is currently connected.
    pub fn is_peer_connected(&self, peer_id: &str) -> bool {
        self.connected_peers.lock().unwrap().contains(peer_id)
    }

    // ── Serialization ────────────────────────────────────────────

    fn portable_text(item: &ClipboardItem) -> Option<String> {
        // Only UTF-8 text and PNG images are shipped. Native pasteboard formats
        // can be large, platform-specific, or contain file paths.
        let text = item
            .contents
            .iter()
            .find(|content| {
                matches!(
                    content.content_type.as_str(),
                    "public.utf8-plain-text" | "text/plain" | "text/plain;charset=utf-8"
                )
            })?
            .value
            .as_ref()?;
        if text.is_empty() || text.len() > manis_pocket_sync::register::MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }
        String::from_utf8(text.clone()).ok()
    }

    fn portable_image(item: &ClipboardItem) -> Option<&[u8]> {
        item.contents
            .iter()
            .find(|content| matches!(content.content_type.as_str(), "public.png" | "image/png"))?
            .value
            .as_deref()
    }

    /// Pick the payload to publish: text first, then a PNG image.
    ///
    /// Text wins because most apps attach a plain-text fallback for formats we
    /// do not share, and text is the common clipboard case.
    fn clipboard_value(item: &ClipboardItem) -> Option<ClipboardValue> {
        if let Some(text) = Self::portable_text(item) {
            return Some(ClipboardValue::Text(text));
        }
        let png = Self::portable_image(item)?;
        Some(ClipboardValue::Binary {
            mime: SHAREABLE_IMAGE_MIME.into(),
            data: base64::engine::general_purpose::STANDARD.encode(png),
        })
    }

    /// Map a platform clipboard entry onto the wire value.
    fn content_value(content: &ClipboardContent) -> Option<ClipboardValue> {
        let bytes = content.value.as_ref()?;
        match content.content_type.as_str() {
            "public.utf8-plain-text" | "text/plain" | "text/plain;charset=utf-8" => {
                let text = String::from_utf8(bytes.clone()).ok()?;
                (!text.is_empty()).then_some(ClipboardValue::Text(text))
            }
            "public.png" | "image/png" => Some(ClipboardValue::Binary {
                mime: SHAREABLE_IMAGE_MIME.into(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
            _ => None,
        }
    }

    fn portable_content(item: &ClipboardItem) -> Option<manis_pocket_sync::SyncItemContent> {
        if let Some(text) = Self::portable_text(item) {
            return Some(manis_pocket_sync::SyncItemContent {
                content_type: "text/plain;charset=utf-8".into(),
                value: Some(base64::engine::general_purpose::STANDARD.encode(text.as_bytes())),
            });
        }
        let png = Self::portable_image(item)?;
        Some(manis_pocket_sync::SyncItemContent {
            content_type: "image/png".into(),
            value: Some(base64::engine::general_purpose::STANDARD.encode(png)),
        })
    }

    fn serialize_item(item: &ClipboardItem) -> Option<String> {
        let contents = vec![Self::portable_content(item)?];
        let sync_item = manis_pocket_sync::SyncItem {
            id: item.id.clone(),
            application: item.application.clone(),
            first_copied_at: Self::format_timestamp(item.first_copied_at),
            last_copied_at: Self::format_timestamp(item.last_copied_at),
            number_of_copies: item.number_of_copies as i64,
            pin: item.pin.clone(),
            title: item.title.clone(),
            contents,
            sync_timestamp: Self::format_timestamp(item.sync_timestamp),
            sync_source: item.sync_source.clone().unwrap_or_default(),
        };
        serde_json::to_string(&sync_item).ok()
    }

    fn deserialize_item(json: &str) -> Result<ClipboardItem, ()> {
        let sync_item: manis_pocket_sync::SyncItem = serde_json::from_str(json).map_err(|_| ())?;
        Ok(ClipboardItem {
            id: sync_item.id,
            application: sync_item.application,
            first_copied_at: Self::parse_timestamp(&sync_item.first_copied_at),
            last_copied_at: Self::parse_timestamp(&sync_item.last_copied_at),
            number_of_copies: sync_item.number_of_copies as i32,
            pin: sync_item.pin,
            title: sync_item.title,
            contents: sync_item
                .contents
                .into_iter()
                .map(|c| ClipboardContent {
                    content_type: c.content_type,
                    value: c.value.map(|v| {
                        base64::engine::general_purpose::STANDARD
                            .decode(v)
                            .unwrap_or_default()
                    }),
                })
                .collect(),
            sync_timestamp: Self::parse_timestamp(&sync_item.sync_timestamp),
            sync_source: if sync_item.sync_source.is_empty() {
                None
            } else {
                Some(sync_item.sync_source)
            },
            sync_deleted: false,
        })
    }

    fn format_timestamp(millis: i64) -> String {
        chrono::DateTime::from_timestamp_millis(millis)
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default()
    }

    fn parse_timestamp(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s)
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(0)
    }
}

fn notify_chat(listener: &Arc<Mutex<Option<ChatListener>>>, event: ChatSyncEvent) {
    if let Ok(guard) = listener.lock()
        && let Some(cb) = guard.as_ref()
    {
        cb(event);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_chat_message(
    storage: &Arc<Mutex<Storage>>,
    downloads_dir: &Path,
    inbound_files: &Arc<Mutex<HashMap<String, InboundFileAssembly>>>,
    local_peer_id: &str,
    peer_id: &str,
    envelope: ChatEnvelope,
    inline_b64: Option<String>,
    chat_listener: &Arc<Mutex<Option<ChatListener>>>,
) {
    let kind = ConversationKind::parse(&envelope.conversation_kind);
    let conversation_id = match kind {
        ConversationKind::Direct => dm_conversation_id(local_peer_id, peer_id),
        ConversationKind::Group => envelope.conversation_id.clone(),
    };
    let mut members: Vec<String> = envelope
        .member_peer_ids
        .into_iter()
        .filter(|id| !id.trim().is_empty() && id != local_peer_id)
        .collect();
    if !members.iter().any(|id| id == peer_id) {
        members.push(peer_id.to_string());
    }
    let title = match kind {
        ConversationKind::Direct => {
            if envelope.sender_name.trim().is_empty() {
                peer_id.to_string()
            } else {
                envelope.sender_name.clone()
            }
        }
        ConversationKind::Group => {
            if envelope.conversation_title.trim().is_empty() {
                "多端群聊".to_string()
            } else {
                envelope.conversation_title.clone()
            }
        }
    };

    let msg_kind = MessageKind::parse(&envelope.kind);
    let mut local_path: Option<String> = None;
    let mut file_name: Option<String> = None;
    let mut file_size: Option<i64> = None;
    let mut file_sha256: Option<String> = None;
    let mut transfer_state: Option<String> = None;
    let mut transfer_progress = 0.0_f64;
    let mut share_id: Option<String> = None;
    let mut incoming_share: Option<FileShare> = None;

    if msg_kind == MessageKind::Image
        && let Some(b64) = inline_b64
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&b64)
    {
        let _ = std::fs::create_dir_all(downloads_dir);
        let safe_name = sanitize_file_name(
            envelope
                .file_meta
                .as_ref()
                .map(|m| m.file_name.as_str())
                .unwrap_or("image.png"),
        );
        let dest = unique_download_path(downloads_dir, &safe_name);
        if std::fs::write(&dest, &bytes).is_ok() {
            local_path = Some(dest.to_string_lossy().to_string());
            file_name = Some(safe_name);
            file_size = Some(bytes.len() as i64);
            transfer_state = Some("completed".to_string());
            transfer_progress = 1.0;
        }
    } else if msg_kind == MessageKind::FileCopy
        && let Some(meta) = envelope.file_meta
    {
        let safe_name = sanitize_file_name(&meta.file_name);
        file_name = Some(safe_name.clone());
        file_size = Some(meta.file_size as i64);
        file_sha256 = Some(meta.sha256.clone());

        let _ = std::fs::create_dir_all(downloads_dir);
        if meta.file_size == 0 {
            let dest = unique_download_path(downloads_dir, &safe_name);
            if std::fs::write(&dest, []).is_ok() {
                local_path = Some(dest.to_string_lossy().to_string());
                transfer_state = Some("completed".to_string());
                transfer_progress = 1.0;
            } else {
                transfer_state = Some("failed".to_string());
            }
        } else {
            let part_path = downloads_dir.join(format!("{}.part", envelope.message_id));
            transfer_state = Some("receiving".to_string());
            if let Ok(mut map) = inbound_files.lock() {
                map.insert(
                    envelope.message_id.clone(),
                    InboundFileAssembly {
                        part_path,
                        downloads_dir: downloads_dir.to_path_buf(),
                        file_name: safe_name,
                        expected_size: meta.file_size,
                        expected_sha256: meta.sha256,
                        chunk_size: meta.chunk_size.max(1),
                        total_chunks: meta.total_chunks.max(1),
                        received_chunks: 0,
                        received_bytes: 0,
                    },
                );
            }
        }
    } else if msg_kind == MessageKind::FileShare
        && let Some(meta) = envelope.share_meta
    {
        let safe_name = sanitize_file_name(&meta.display_name);
        file_name = Some(safe_name.clone());
        file_size = Some(meta.size_bytes as i64);
        share_id = Some(meta.share_id.clone());
        incoming_share = Some(FileShare {
            id: meta.share_id,
            conversation_id: conversation_id.clone(),
            owner_peer_id: peer_id.to_string(),
            owner_name: if envelope.sender_name.trim().is_empty() {
                peer_id.to_string()
            } else {
                envelope.sender_name.clone()
            },
            is_local: false,
            root_path: None,
            display_name: safe_name,
            is_dir: meta.is_dir,
            size_bytes: meta.size_bytes,
            access_mode: ShareAccessMode::parse(&meta.access_mode),
            protocol: meta.protocol,
            urls: meta.urls,
            token: String::new(),
            created_at: envelope.created_at,
            expires_at: meta.expires_at,
            revoked: false,
        });
    }

    let conv = Conversation {
        id: conversation_id.clone(),
        kind,
        title,
        member_peer_ids: members,
        created_at: envelope.created_at,
        updated_at: envelope.created_at,
        unread_count: 0,
        last_message_preview: String::new(),
    };
    let msg = ChatMessage {
        id: envelope.message_id.clone(),
        conversation_id: conversation_id.clone(),
        sender_peer_id: peer_id.to_string(),
        sender_name: envelope.sender_name,
        is_outgoing: false,
        kind: msg_kind,
        body: envelope.body,
        file_name,
        file_size,
        file_sha256,
        local_path,
        transfer_state,
        transfer_progress,
        share_id: share_id.clone(),
        created_at: envelope.created_at,
        delivery_state: "delivered".to_string(),
    };

    if let Ok(guard) = storage.lock() {
        let _ = guard.upsert_conversation(&conv);
        if let Some(ref share) = incoming_share {
            let _ = guard.save_file_share(share);
        }
        let _ = guard.save_chat_message(&msg, true);
    }

    if let Some(id) = share_id {
        notify_chat(chat_listener, ChatSyncEvent::ShareUpdated { share_id: id });
    }
    notify_chat(
        chat_listener,
        ChatSyncEvent::MessageReceived {
            conversation_id,
            message_id: envelope.message_id,
        },
    );
}

fn record_listening_ipv4(hosts: &Arc<Mutex<Vec<String>>>, multiaddr: &str) {
    let mut parts = multiaddr.split('/');
    let mut ipv4: Option<Ipv4Addr> = None;
    while let Some(seg) = parts.next() {
        if seg == "ip4" {
            if let Some(raw_ip) = parts.next()
                && let Ok(parsed) = raw_ip.parse::<Ipv4Addr>()
            {
                ipv4 = Some(parsed);
            }
            break;
        }
    }
    let Some(ip) = ipv4 else {
        return;
    };
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || matches!(ip.octets(), [198, 18 | 19, ..])
    {
        return;
    }
    let ip_str = ip.to_string();
    if let Ok(mut list) = hosts.lock()
        && !list.contains(&ip_str)
    {
        list.push(ip_str);
        list.sort_by_key(|addr| ipv4_priority(addr));
    }
}

fn resolve_advertised_hosts(hosts: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    if let Ok(raw) = std::env::var("MANIS_POCKET_SHARE_HOST") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return vec![trimmed.to_string()];
        }
    }
    let list = hosts.lock().map(|g| g.clone()).unwrap_or_default();
    if list.is_empty() {
        vec!["127.0.0.1".to_string()]
    } else {
        list
    }
}

fn ipv4_priority(addr: &str) -> (u8, String) {
    let Ok(ip) = addr.parse::<Ipv4Addr>() else {
        return (9, addr.to_string());
    };
    let octets = ip.octets();
    let rank = match octets {
        [192, 168, ..] => 0,
        [172, b, ..] if (16..=31).contains(&b) => 1,
        [10, ..] => 2,
        _ => 3,
    };
    (rank, addr.to_string())
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_group_sync(
    storage: &Arc<Mutex<Storage>>,
    local_peer_id: &str,
    peer_id: &str,
    conversation_id: String,
    title: String,
    member_peer_ids: Vec<String>,
    created_at: i64,
    chat_listener: &Arc<Mutex<Option<ChatListener>>>,
) {
    let mut members: Vec<String> = member_peer_ids
        .into_iter()
        .filter(|id| !id.trim().is_empty() && id != local_peer_id)
        .collect();
    if !members.iter().any(|id| id == peer_id) {
        members.push(peer_id.to_string());
    }
    let conv = Conversation {
        id: conversation_id.clone(),
        kind: ConversationKind::Group,
        title: if title.trim().is_empty() {
            "多端群聊".to_string()
        } else {
            title
        },
        member_peer_ids: members,
        created_at,
        updated_at: created_at,
        unread_count: 0,
        last_message_preview: String::new(),
    };
    if let Ok(guard) = storage.lock() {
        let _ = guard.upsert_conversation(&conv);
    }
    notify_chat(
        chat_listener,
        ChatSyncEvent::GroupSynced { conversation_id },
    );
}

fn handle_incoming_chat_file_chunk(
    storage: &Arc<Mutex<Storage>>,
    inbound_files: &Arc<Mutex<HashMap<String, InboundFileAssembly>>>,
    message_id: &str,
    chunk_index: u32,
    total_chunks: u32,
    data_b64: &str,
    chat_listener: &Arc<Mutex<Option<ChatListener>>>,
) {
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data_b64) else {
        return;
    };

    let finish_info = {
        let Ok(mut map) = inbound_files.lock() else {
            return;
        };
        let Some(assembly) = map.get_mut(message_id) else {
            return;
        };
        let offset = u64::from(chunk_index) * u64::from(assembly.chunk_size);
        let write_ok = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&assembly.part_path)
            .and_then(|mut file| {
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(&bytes)
            })
            .is_ok();

        if !write_ok {
            let part = assembly.part_path.clone();
            map.remove(message_id);
            let _ = std::fs::remove_file(part);
            Some(Err("write failed"))
        } else {
            assembly.received_chunks += 1;
            assembly.received_bytes =
                (assembly.received_bytes + bytes.len() as u64).min(assembly.expected_size);
            let target_chunks = assembly.total_chunks.max(total_chunks);
            if assembly.received_chunks >= target_chunks {
                let done = map.remove(message_id).expect("assembly present");
                Some(Ok((done, 1.0)))
            } else {
                let progress = if assembly.expected_size == 0 {
                    1.0
                } else {
                    (assembly.received_bytes as f64 / assembly.expected_size as f64)
                        .clamp(0.0, 0.99)
                };
                if let Ok(guard) = storage.lock() {
                    let _ = guard.update_message_transfer(message_id, None, "receiving", progress);
                }
                None
            }
        }
    };

    if let Some(result) = finish_info {
        match result {
            Ok((done, _)) => {
                let hash_matches = sha256_file(&done.part_path)
                    .map(|actual| done.expected_sha256.is_empty() || actual == done.expected_sha256)
                    .unwrap_or(false);
                if hash_matches {
                    let final_path = unique_download_path(&done.downloads_dir, &done.file_name);
                    if std::fs::rename(&done.part_path, &final_path).is_ok() {
                        let path_str = final_path.to_string_lossy().to_string();
                        if let Ok(guard) = storage.lock() {
                            let _ = guard.update_message_transfer(
                                message_id,
                                Some(&path_str),
                                "completed",
                                1.0,
                            );
                        }
                    } else {
                        let _ = std::fs::remove_file(&done.part_path);
                        if let Ok(guard) = storage.lock() {
                            let _ = guard.update_message_transfer(message_id, None, "failed", 0.0);
                        }
                    }
                } else {
                    let _ = std::fs::remove_file(&done.part_path);
                    if let Ok(guard) = storage.lock() {
                        let _ = guard.update_message_transfer(message_id, None, "failed", 0.0);
                    }
                }
            }
            Err(_) => {
                if let Ok(guard) = storage.lock() {
                    let _ = guard.update_message_transfer(message_id, None, "failed", 0.0);
                }
            }
        }
    }

    notify_chat(
        chat_listener,
        ChatSyncEvent::TransferUpdated {
            message_id: message_id.to_string(),
        },
    );
}

/// Computes the lowercase hex SHA-256 digest of a file on disk in streaming chunks.
pub(crate) fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Picks a non-colliding path inside `dir` for a received attachment filename.
pub(crate) fn unique_download_path(dir: &Path, file_name: &str) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(file_name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    for n in 1..10_000 {
        let next_name = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let next = dir.join(next_name);
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{}-{file_name}", uuid::Uuid::new_v4()))
}

#[cfg(test)]
mod tests {
    use super::SyncEngine;
    use crate::model::{ClipboardContent, ClipboardItem};

    #[test]
    fn wire_item_contains_only_portable_text() {
        let item = ClipboardItem {
            id: "test-id".into(),
            application: None,
            first_copied_at: 1_700_000_000_000,
            last_copied_at: 1_700_000_000_000,
            number_of_copies: 1,
            pin: None,
            title: "hello".into(),
            contents: vec![
                ClipboardContent {
                    content_type: "public.file-url".into(),
                    value: Some(b"file:///private/path".to_vec()),
                },
                ClipboardContent {
                    content_type: "public.utf8-plain-text".into(),
                    value: Some(b"hello".to_vec()),
                },
            ],
            sync_timestamp: 1_700_000_000_000,
            sync_source: None,
            sync_deleted: false,
        };
        let json = SyncEngine::serialize_item(&item).unwrap();
        let wire: manis_pocket_sync::SyncItem = serde_json::from_str(&json).unwrap();
        assert_eq!(wire.contents.len(), 1);
        assert_eq!(wire.contents[0].content_type, "text/plain;charset=utf-8");
        assert!(!json.contains("private/path"));
    }
}
