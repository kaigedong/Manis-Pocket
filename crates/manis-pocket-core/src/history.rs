use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use manis_pocket_sync::{
    CHAT_FILE_CHUNK_BYTES, ChatEnvelope, ChatFileMeta, ChatShareMeta, ShareGrant, build_share_url,
};

use crate::chat::{
    ChatMessage, Conversation, ConversationKind, FileShare, MessageKind, ShareAccessMode,
    TrustTier, dm_conversation_id, sanitize_file_name,
};
use crate::model::{ClipboardContent, ClipboardItem, CoreError, SearchMode, SearchResult, SortBy};
use crate::platform::{ClipboardObserver, HubEventObserver};
use crate::search::SearchEngine;
use crate::sort::sort_items;
use crate::storage::Storage;
use crate::sync::{ChatListener, SyncEngine, SyncEngineConfig, sha256_file};

/// Maximum image payload sent inline inside a single chat message (4 MiB).
const MAX_INLINE_IMAGE_BYTES: u64 = 4 * 1024 * 1024;

/// Central coordinator for clipboard history management.
/// Owns persistence (Storage), sync (SyncEngine), and search/sort.
///
/// # Sync Group & Permissions
///
/// Devices that pair form a **group**. Rules:
/// - Only one admin per group. The first device to pair becomes admin.
/// - Admin can transfer admin role to any member (promote_to_admin).
/// - Admin can remove members; regular members cannot remove anyone.
/// - A device belongs to at most one group; must leave before joining another.
#[derive(uniffi::Object)]
pub struct HistoryManager {
    storage: Arc<Mutex<Storage>>,
    sync_engine: Mutex<Option<SyncEngine>>,
    clipboard_state_path: Option<PathBuf>,
    downloads_dir: PathBuf,
    chat_listener: Arc<Mutex<Option<ChatListener>>>,
}

#[uniffi::export]
impl HistoryManager {
    #[uniffi::constructor]
    /// Opens the history at `db_path`, creating and migrating it as needed.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the database cannot be opened or migrated.
    pub fn new(db_path: String) -> Result<Self, CoreError> {
        let storage = Storage::open(&db_path)?;
        let (clipboard_state_path, downloads_dir) = if db_path.is_empty() || db_path == ":memory:" {
            let dir = std::env::temp_dir()
                .join(format!("manis-pocket-downloads-{}", uuid::Uuid::new_v4()));
            (None, dir)
        } else {
            let db = PathBuf::from(&db_path);
            let dir = db
                .parent()
                .map(|p| p.join("downloads"))
                .unwrap_or_else(|| PathBuf::from("downloads"));
            (Some(db.with_extension("clipboard-state.json")), dir)
        };
        Ok(HistoryManager {
            storage: Arc::new(Mutex::new(storage)),
            sync_engine: Mutex::new(None),
            clipboard_state_path,
            downloads_dir,
            chat_listener: Arc::new(Mutex::new(None)),
        })
    }

    // ── Persistence ───────────────────────────────────────────────

    /// Load all items from storage, payloads included.
    pub fn load(&self) -> Result<Vec<ClipboardItem>, CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .get_all_items()
    }

    /// Load every item without payloads.
    ///
    /// UIs list the whole history but only need payloads for what they render
    /// or copy, so this keeps startup independent of how much content is stored.
    pub fn load_metadata(&self) -> Result<Vec<ClipboardItem>, CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .get_all_metadata()
    }

    /// Fetch one item's payloads on demand.
    pub fn contents(&self, id: String) -> Result<Vec<ClipboardContent>, CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .get_contents(&id)
    }

    /// Add a new clipboard item. Handles deduplication and size limiting.
    /// Rejects items that have no meaningful content.
    pub fn add(
        &self,
        item: ClipboardItem,
        max_size: i32,
        is_unlimited: bool,
    ) -> Result<ClipboardItem, CoreError> {
        // Reject items with no content
        if item.title.is_empty() && item.contents.is_empty() {
            return Err(CoreError::InvalidArg {
                msg: "empty item".into(),
            });
        }
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;

        // Deduplication goes through the content fingerprint index: only
        // entries sharing a payload are loaded, never the whole history.
        let shareable: Vec<&ClipboardContent> = item
            .contents
            .iter()
            .filter(|content| !is_transient(&content.content_type))
            .collect();
        let similar = if shareable.is_empty() {
            None
        } else {
            storage.find_by_contents(&shareable)?
        };
        if let Some(similar) = similar {
            let mut updated = similar.clone();
            updated.last_copied_at = item.last_copied_at;
            updated.number_of_copies += 1;
            for new_content in &item.contents {
                let has_type = updated
                    .contents
                    .iter()
                    .any(|c| c.content_type == new_content.content_type);
                if !has_type {
                    updated.contents.push(new_content.clone());
                }
            }
            for new_content in &item.contents {
                if let Some(existing) = updated
                    .contents
                    .iter_mut()
                    .find(|c| c.content_type == new_content.content_type)
                {
                    existing.value = new_content.value.clone();
                }
            }
            storage.update_item(&updated)?;
            return Ok(updated);
        }

        if !is_unlimited && max_size > 0 {
            let count = storage.count_items()?;
            if count >= max_size as i64 {
                let excess = (count - max_size as i64 + 1) as usize;
                for id in storage.oldest_unpinned_ids(excess)? {
                    storage.delete_item(&id)?;
                }
            }
        }

        storage.insert_item(&item)?;
        Ok(item)
    }

    /// Deletes one entry and its payloads.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the database rejects the delete.
    pub fn delete(&self, id: String) -> Result<(), CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .delete_item(&id)
    }

    /// Deletes every unpinned entry and reports how many went.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the database rejects the delete.
    pub fn clear_unpinned(&self) -> Result<u64, CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .delete_unpinned()
    }

    /// Deletes everything, pins included, and reports how many went.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the database rejects the delete.
    pub fn clear_all(&self) -> Result<u64, CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .delete_all()
    }

    /// Pins an entry with the next free letter, or unpins it.
    ///
    /// # Errors
    /// [`CoreError::NotFound`] when the id is unknown, and [`CoreError::Storage`]
    /// when the update fails.
    pub fn toggle_pin(
        &self,
        id: String,
        available_pins: Vec<String>,
    ) -> Result<ClipboardItem, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let mut item = storage
            .get_item(&id)?
            .ok_or(CoreError::NotFound { id: id.clone() })?;
        if item.pin.is_some() {
            item.pin = None;
        } else {
            item.pin = available_pins.first().cloned();
        }
        storage.update_item(&item)?;
        Ok(item)
    }

    /// Replaces the text of an entry with what a peer sent.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn update_item_text(
        &self,
        id: String,
        new_text: String,
    ) -> Result<ClipboardItem, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let mut item = storage
            .get_item(&id)?
            .ok_or(CoreError::NotFound { id: id.clone() })?;
        let text_type = "public.utf8-plain-text";
        if let Some(content) = item
            .contents
            .iter_mut()
            .find(|c| c.content_type == text_type)
        {
            content.value = Some(new_text.as_bytes().to_vec());
        }
        item.title = new_text;
        storage.update_item(&item)?;
        Ok(item)
    }

    /// Matches `query` against `pool`, in the order the caller asked for.
    ///
    /// # Errors
    /// Never fails today; the signature keeps the search engine swappable.
    pub fn search(
        &self,
        query: &str,
        items: Vec<ClipboardItem>,
        mode: SearchMode,
    ) -> Vec<SearchResult> {
        SearchEngine::search(query, &items, mode)
    }

    /// Orders entries for display, honouring pins and the chosen sort.
    ///
    /// # Errors
    /// Never fails today.
    pub fn sort(
        &self,
        items: Vec<ClipboardItem>,
        sort_by: SortBy,
        pin_to_top: bool,
    ) -> Vec<ClipboardItem> {
        sort_items(items, sort_by, pin_to_top)
    }

    /// Size of the database file in bytes, or zero when it cannot be read.
    pub fn storage_size_bytes(&self, db_path: String) -> i64 {
        self.storage
            .lock()
            .map(|s| s.db_size_bytes(&db_path))
            .unwrap_or(0)
    }

    /// How many entries the history holds.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the database cannot be queried.
    pub fn count(&self) -> Result<i64, CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .count_items()
    }

    /// Imports the history of the SwiftUI build, which kept it in a SwiftData
    /// store. Callers should treat a failure as advisory: a store written by a
    /// different schema must not stop the app from starting.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the store cannot be opened, or when its tables
    /// are not the ones the SwiftUI build wrote.
    pub fn migrate_from_swiftdata(&self, swiftdata_path: String) -> Result<u64, CoreError> {
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .migrate_from_swiftdata(&swiftdata_path)
    }

    /// Imports the history the GTK build kept as a JSON array of strings, newest
    /// first.
    ///
    /// Entries are spaced a second apart so the newest stays newest; an empty or
    /// missing file imports nothing.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the file cannot be read or is not a JSON array
    /// of strings.
    pub fn import_json_history(&self, path: &str) -> Result<u64, CoreError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => {
                return Err(CoreError::Storage {
                    msg: format!("could not read {path}: {error}"),
                });
            }
        };
        let entries: Vec<String> =
            serde_json::from_str(&text).map_err(|error| CoreError::Storage {
                msg: format!("{path} is not a history file: {error}"),
            })?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or_default();
        let mut imported = 0;
        for (index, entry) in entries.iter().enumerate() {
            if entry.trim().is_empty() {
                continue;
            }
            let timestamp = now - (index as i64 * 1000);
            let item = ClipboardItem {
                id: uuid::Uuid::new_v4().to_string(),
                application: None,
                first_copied_at: timestamp,
                last_copied_at: timestamp,
                number_of_copies: 1,
                pin: None,
                title: entry.clone(),
                contents: vec![ClipboardContent {
                    content_type: "public.utf8-plain-text".into(),
                    value: Some(entry.as_bytes().to_vec()),
                }],
                sync_timestamp: timestamp,
                sync_source: None,
                sync_deleted: false,
            };
            if self.add(item, i32::MAX, true).is_ok() {
                imported += 1;
            }
        }
        Ok(imported)
    }

    // ── Sync ──────────────────────────────────────────────────────

    /// Start the P2P sync engine. The observer receives all sync events.
    pub fn start_sync(
        &self,
        device_name: String,
        device_id: String,
        observer: Arc<dyn ClipboardObserver>,
    ) -> Result<(), CoreError> {
        // Stop any existing engine before binding a fresh swarm so re-starting
        // never leaks sockets or leaves duplicate libp2p swarms competing on
        // the same listen port.
        {
            let mut guard = self
                .sync_engine
                .lock()
                .map_err(|e| CoreError::Sync { msg: e.to_string() })?;
            if let Some(prev) = guard.take() {
                prev.stop();
            }
        }
        let (stored_keypair, paired_records) = {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            let keypair = storage.get_config("libp2p_keypair");
            let peers = storage.get_paired_peers_with_trust().unwrap_or_default();
            (keypair, peers)
        };
        // Load persisted paired peer IDs so the engine restores both the general
        // paired set (chat/files/redial) and the clipboard-authorized subset (`self_device` only).
        let initial_paired_peer_ids: Vec<String> =
            paired_records.iter().map(|p| p.peer_id.clone()).collect();
        let initial_clipboard_peer_ids: Vec<String> = paired_records
            .iter()
            .filter(|p| p.trust_tier.allows_clipboard_sync())
            .map(|p| p.peer_id.clone())
            .collect();
        let initial_peer_routes: Vec<(String, Option<String>, Vec<String>, bool)> = paired_records
            .iter()
            .map(|p| {
                (
                    p.peer_id.clone(),
                    p.last_good_addr.clone(),
                    p.addresses.clone(),
                    p.auto_connect,
                )
            })
            .collect();
        let (engine, keypair_bytes) = SyncEngine::start(SyncEngineConfig {
            device_name,
            device_id,
            observer,
            stored_keypair,
            initial_paired_peer_ids,
            initial_clipboard_peer_ids,
            initial_peer_routes,
            clipboard_store: self.clipboard_state_path.clone(),
            storage: self.storage.clone(),
            downloads_dir: self.downloads_dir.clone(),
            chat_listener: self.chat_listener.clone(),
        })?;
        self.storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?
            .set_config("libp2p_keypair", &keypair_bytes)?;
        let mut guard = self
            .sync_engine
            .lock()
            .map_err(|e| CoreError::Sync { msg: e.to_string() })?;
        *guard = Some(engine);
        Ok(())
    }

    /// Stop the sync engine.
    pub fn stop_sync(&self) -> Result<(), CoreError> {
        let mut guard = self
            .sync_engine
            .lock()
            .map_err(|e| CoreError::Sync { msg: e.to_string() })?;
        if let Some(engine) = guard.take() {
            engine.stop();
        }
        Ok(())
    }

    /// Dials an address entered by hand, for networks where mDNS is silent.
    pub fn sync_add_peer_address(&self, address: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.add_peer_address(&address);
        }
    }

    /// Starts local discovery. The current engine reports readiness at build time,
    /// so this is a no-op kept for the platform layer.
    pub fn sync_start_discovery(&self) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.start_discovery();
        }
    }

    /// Stops local discovery; the counterpart of [`Self::sync_start_discovery`].
    pub fn sync_stop_discovery(&self) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.stop_discovery();
        }
    }

    /// Restart discovery to find new peers.
    pub fn sync_refresh_discovery(&self) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.stop_discovery();
            e.start_discovery();
        }
    }

    /// Asks a discovered peer to pair; the peer answers with a six-digit code.
    pub fn sync_request_pairing(&self, peer_id: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.request_pairing(&peer_id);
        }
    }

    /// Accepts a pairing request after the user compared the code.
    pub fn sync_accept_pairing(&self, peer_id: String, pin: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.accept_pairing(&peer_id, &pin);
        }
    }

    /// Declines a pairing request.
    pub fn sync_reject_pairing(&self, peer_id: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.reject_pairing(&peer_id);
        }
    }

    /// Drops a paired peer from the running engine and from the register.
    pub fn sync_unpair(&self, peer_id: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.unpair(&peer_id);
        }
    }

    /// Broadcast a newly copied item to synced peers.
    pub fn sync_broadcast_item(&self, item: ClipboardItem) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.broadcast_item(&item);
        }
    }

    /// Report the actual system clipboard.
    ///
    /// `None` means the clipboard is empty. Callers must not call this for
    /// content the protocol cannot share: that would clear the peer.
    pub fn sync_observe_local_clipboard(&self, content: Option<ClipboardContent>) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref engine) = *guard
        {
            engine.observe_local_clipboard(content);
        }
    }

    /// Complete a remote clipboard update only after the platform clipboard write.
    pub fn sync_confirm_current_clipboard(&self, event_id: String, success: bool) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref engine) = *guard
        {
            engine.confirm_current_clipboard(&event_id, success);
        }
    }

    /// Whether a clipboard event came from this device, in which case applying it
    /// would overwrite what the user just copied.
    pub fn sync_should_apply_current_clipboard(&self, event_id: String) -> bool {
        self.sync_engine
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .map(|engine| engine.should_apply_current_clipboard(&event_id))
            })
            .unwrap_or(false)
    }

    /// Broadcast a deletion to synced peers.
    pub fn sync_broadcast_deletion(&self, item_id: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.broadcast_deletion(&item_id);
        }
    }

    /// Broadcast an update to synced peers.
    pub fn sync_broadcast_update(&self, item: ClipboardItem) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.broadcast_update(&item);
        }
    }

    // ── File transfer ─────────────────────────────────────────

    /// Request a file download from a peer.
    pub fn request_file(&self, peer_id: String, file_path: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(ref e) = *guard
        {
            e.request_file(&peer_id, &file_path);
        }
    }

    // ── Peer management (persisted in Rust, UI just displays) ─

    /// Get all paired peers with their metadata (ID, name, admin status, online status, trust tier).
    /// Returns JSON strings — each is
    /// `{"peerId":..., "displayName":..., "isAdmin":..., "isOnline":..., "trustTier":...}`.
    pub fn get_paired_peers(&self) -> Vec<String> {
        // The storage behind the lock is plain SQLite state, so a poisoned lock is
        // still safe to read; taking the app down over it would lose the session.
        let storage = self
            .storage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let db_peers = storage.get_paired_peers_with_trust().unwrap_or_default();
        // Online status comes from live NetworkManager state, not cached DB column
        drop(storage);
        db_peers
            .into_iter()
            .map(|peer| {
                let is_online = if let Ok(guard) = self.sync_engine.lock() {
                    guard
                        .as_ref()
                        .map(|e| e.is_peer_connected(&peer.peer_id))
                        .unwrap_or(false)
                } else {
                    false
                };
                serde_json::to_string(&serde_json::json!({
                    "peerId": peer.peer_id,
                    "displayName": peer.display_name,
                    "isAdmin": peer.is_admin,
                    "isOnline": is_online,
                    "trustTier": peer.trust_tier.as_str(),
                    "addresses": peer.addresses,
                    "lastGoodAddr": peer.last_good_addr,
                    "autoConnect": peer.auto_connect,
                }))
                .unwrap_or_default()
            })
            .collect()
    }
    /// Records a peer that has just finished pairing.
    pub fn save_paired_peer(&self, peer_id: String, display_name: String, is_admin: bool) {
        match self.storage.lock() {
            Ok(s) => {
                if let Err(e) = s.save_paired_peer(&peer_id, &display_name, is_admin) {
                    log::error!("Failed to save paired peer {}: {}", peer_id, e);
                }
            }
            Err(e) => log::error!("Failed to lock storage for save_paired_peer: {}", e),
        }
    }

    /// Forget a device: tell the running engine to drop it and delete the record,
    /// so a later start does not resurrect it from the database.
    pub fn unpair(&self, peer_id: String) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.unpair(&peer_id);
        }
        self.remove_paired_peer(peer_id);
    }

    /// Remove a paired peer.
    pub fn remove_paired_peer(&self, peer_id: String) {
        match self.storage.lock() {
            Ok(s) => {
                if let Err(e) = s.remove_paired_peer(&peer_id) {
                    log::error!("Failed to remove paired peer {}: {}", peer_id, e);
                }
            }
            Err(e) => log::error!("Failed to lock storage for remove_paired_peer: {}", e),
        }
    }

    // ── Multi-Device Hub & Bluetooth-style Peer Lifecycle (UniFFI) ──

    /// Registers a foreign observer (Android/iOS) to receive JSON-serialized
    /// multi-device hub events (chat, shares, serverless screen offers).
    pub fn set_hub_event_observer(&self, observer: Arc<dyn HubEventObserver>) {
        self.set_chat_listener(Arc::new(move |event| {
            if let Ok(json) = serde_json::to_string(&event) {
                observer.on_hub_event(json);
            }
        }));
    }

    /// Bluetooth-style manual connect: clears manual disconnect pause and probes
    /// every saved multi-NIC route of `peer_id` sequentially until one succeeds.
    pub fn sync_connect_peer(&self, peer_id: String) -> Result<(), CoreError> {
        self.connect_peer(&peer_id)
    }

    /// Bluetooth-style manual disconnect: closes the P2P session and pauses auto-reconnect.
    pub fn sync_disconnect_peer(&self, peer_id: String) -> Result<(), CoreError> {
        self.disconnect_peer(&peer_id)
    }

    /// Persists and applies whether `peer_id` automatically reconnects on startup/discovery.
    pub fn sync_set_peer_auto_connect(
        &self,
        peer_id: String,
        enabled: bool,
    ) -> Result<(), CoreError> {
        self.set_peer_auto_connect(&peer_id, enabled)
    }

    /// Sets a paired peer's trust tier (`"self_device"` vs `"friend"`).
    pub fn sync_set_peer_trust_tier(&self, peer_id: String, tier: String) -> Result<(), CoreError> {
        self.set_peer_trust_tier(&peer_id, TrustTier::parse(&tier))
    }

    /// Lists all direct and group conversations as a JSON array.
    pub fn hub_list_conversations_json(&self) -> Result<String, CoreError> {
        let convs = self.list_conversations()?;
        serde_json::to_string(&convs).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Finds or creates a 1:1 DM conversation with `peer_id` and returns it as JSON.
    pub fn hub_ensure_dm_conversation_json(
        &self,
        peer_id: String,
        display_name: String,
    ) -> Result<String, CoreError> {
        let conv = self.ensure_dm_conversation(&peer_id, &display_name)?;
        serde_json::to_string(&conv).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Creates a multi-device group conversation and returns it as JSON.
    pub fn hub_create_group_conversation_json(
        &self,
        title: String,
        member_peer_ids: Vec<String>,
    ) -> Result<String, CoreError> {
        let conv = self.create_group_conversation(&title, member_peer_ids)?;
        serde_json::to_string(&conv).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Lists chronological chat messages for `conversation_id` as a JSON array.
    pub fn hub_list_messages_json(
        &self,
        conversation_id: String,
        limit: u32,
    ) -> Result<String, CoreError> {
        let msgs = self.list_chat_messages(&conversation_id, limit as usize)?;
        serde_json::to_string(&msgs).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Sends a plain-text chat message to `conversation_id` and returns the stored message JSON.
    pub fn hub_send_chat_text_json(
        &self,
        conversation_id: String,
        sender_name: String,
        body: String,
    ) -> Result<String, CoreError> {
        let msg = self.send_chat_text(&conversation_id, &sender_name, &body)?;
        serde_json::to_string(&msg).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Streams a local file copy to `conversation_id` and returns the stored message JSON.
    pub fn hub_send_chat_file_json(
        &self,
        conversation_id: String,
        sender_name: String,
        file_path: String,
    ) -> Result<String, CoreError> {
        let msg = self.send_chat_file(&conversation_id, &sender_name, Path::new(&file_path))?;
        serde_json::to_string(&msg).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Clears the unread badge for `conversation_id`.
    pub fn hub_mark_conversation_read(&self, conversation_id: String) -> Result<(), CoreError> {
        self.mark_conversation_read(&conversation_id)
    }

    /// Lists all active and historical network file shares as a JSON array.
    pub fn hub_list_file_shares_json(&self) -> Result<String, CoreError> {
        let shares = self.list_file_shares()?;
        serde_json::to_string(&shares).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Shares a local file or directory over HTTP Range + WebDAV (zero download) and posts a card.
    pub fn hub_share_path_json(
        &self,
        conversation_id: String,
        sender_name: String,
        local_path: String,
        read_write: bool,
    ) -> Result<String, CoreError> {
        let mode = if read_write {
            ShareAccessMode::ReadWrite
        } else {
            ShareAccessMode::ReadOnly
        };
        let (share, _msg) = self.share_path_in_conversation(
            &conversation_id,
            &sender_name,
            Path::new(&local_path),
            mode,
            None,
        )?;
        serde_json::to_string(&share).map_err(|e| CoreError::Storage { msg: e.to_string() })
    }

    /// Updates a local network share between ReadOnly and ReadWrite.
    pub fn hub_set_share_access_mode(
        &self,
        share_id: String,
        read_write: bool,
    ) -> Result<(), CoreError> {
        let mode = if read_write {
            ShareAccessMode::ReadWrite
        } else {
            ShareAccessMode::ReadOnly
        };
        self.set_file_share_access_mode(&share_id, mode)
    }

    /// Immediately revokes a local network share (`410 Gone`).
    pub fn hub_revoke_file_share(&self, share_id: String) -> Result<(), CoreError> {
        self.revoke_file_share(&share_id)
    }

    /// Requests a serverless direct P2P screen-sharing session from a paired `SelfDevice`.
    pub fn hub_request_screen_share(
        &self,
        peer_id: String,
        requester_name: String,
    ) -> Result<String, CoreError> {
        self.request_peer_screen_share(&peer_id, &requester_name)
    }

    /// Stops an active serverless P2P screen-sharing session and notifies `peer_id`.
    pub fn hub_stop_screen_share(&self, session_id: String, peer_id: Option<String>) {
        self.stop_screen_share(&session_id, peer_id.as_deref());
    }
}

/// Rust-only APIs for multi-device chat, groups, file copies, and trust-tier isolation.
impl HistoryManager {
    /// Registers a listener invoked whenever incoming chat messages or transfer
    /// progress change in the background sync engine.
    pub fn set_chat_listener(&self, listener: ChatListener) {
        if let Ok(mut slot) = self.chat_listener.lock() {
            *slot = Some(listener);
        }
    }

    /// Returns the local device's libp2p peer ID when available from either the
    /// running sync engine or the persisted Ed25519 keypair in SQLite.
    pub fn local_peer_id(&self) -> Option<String> {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            return Some(engine.local_peer_id().to_string());
        }
        let keypair_bytes = self
            .storage
            .lock()
            .ok()
            .and_then(|s| s.get_config("libp2p_keypair"))?;
        let keypair = libp2p::identity::Keypair::from_protobuf_encoding(&keypair_bytes).ok()?;
        Some(libp2p::PeerId::from(keypair.public()).to_string())
    }

    /// Returns the directory where received chat attachments and file copies are saved.
    pub fn downloads_dir(&self) -> &Path {
        &self.downloads_dir
    }

    /// Updates a paired peer's trust tier (`self_device` vs `friend`) in SQLite and
    /// immediately applies the clipboard-isolation boundary in the running sync engine.
    pub fn set_peer_trust_tier(&self, peer_id: &str, tier: TrustTier) -> Result<(), CoreError> {
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.set_peer_trust_tier(peer_id, tier)?;
        }
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.set_clipboard_sync_allowed(peer_id, tier.allows_clipboard_sync());
        }
        Ok(())
    }

    /// Reads the persisted trust tier of `peer_id`.
    pub fn get_peer_trust_tier(&self, peer_id: &str) -> Result<TrustTier, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(storage.get_peer_trust_tier(peer_id))
    }

    /// Bluetooth-style manual connect: clears manual disconnect pause and probes
    /// all saved multi-NIC addresses of `peer_id` sequentially until one succeeds.
    pub fn connect_peer(&self, peer_id: &str) -> Result<(), CoreError> {
        let addresses = {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage
                .get_paired_peers_with_trust()?
                .into_iter()
                .find(|p| p.peer_id == peer_id)
                .map(|p| {
                    let mut list = Vec::new();
                    if let Some(last) = p.last_good_addr {
                        list.push(last);
                    }
                    for addr in p.addresses {
                        if !list.contains(&addr) {
                            list.push(addr);
                        }
                    }
                    list
                })
                .unwrap_or_default()
        };
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.connect_peer(peer_id.to_string(), addresses);
        }
        Ok(())
    }

    /// Bluetooth-style manual disconnect: closes the P2P connection and pauses auto-reconnect
    /// until the user clicks Connect again.
    pub fn disconnect_peer(&self, peer_id: &str) -> Result<(), CoreError> {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.disconnect_peer(peer_id.to_string());
        }
        Ok(())
    }

    /// Persists and applies whether `peer_id` auto-connects on startup and discovery.
    pub fn set_peer_auto_connect(&self, peer_id: &str, enabled: bool) -> Result<(), CoreError> {
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.set_peer_auto_connect(peer_id, enabled)?;
        }
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.set_peer_auto_connect(peer_id.to_string(), enabled);
        }
        Ok(())
    }

    /// Requests a serverless P2P direct screen-sharing stream from a paired `SelfDevice`.
    /// Returns the newly generated `session_id`.
    pub fn request_peer_screen_share(
        &self,
        peer_id: &str,
        requester_name: &str,
    ) -> Result<String, CoreError> {
        if self.get_peer_trust_tier(peer_id)? != TrustTier::SelfDevice {
            return Err(CoreError::InvalidArg {
                msg: "出于安全隔离，仅支持连接「我的设备」的屏幕".to_string(),
            });
        }
        let session_id = format!("scr:{}", uuid::Uuid::new_v4());
        let guard = self
            .sync_engine
            .lock()
            .map_err(|e| CoreError::Sync { msg: e.to_string() })?;
        let Some(engine) = guard.as_ref() else {
            return Err(CoreError::Sync {
                msg: "请先开启设备同步后再发起屏幕共享".to_string(),
            });
        };
        engine.request_screen_share(
            peer_id.to_string(),
            session_id.clone(),
            requester_name.to_string(),
        );
        Ok(session_id)
    }

    /// Stops an active P2P screen-sharing session and notifies `peer_id` to revoke its token.
    pub fn stop_screen_share(&self, session_id: &str, peer_id: Option<&str>) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.stop_screen_share(session_id.to_string(), peer_id.map(str::to_string));
        }
    }

    /// Sends a WebRTC signaling envelope (SDP offer/answer or ICE candidate) over libp2p.
    pub fn send_screen_share_signal(
        &self,
        peer_id: &str,
        session_id: &str,
        kind: &str,
        payload: &str,
    ) {
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.send_screen_share_signal(
                peer_id.to_string(),
                session_id.to_string(),
                kind.to_string(),
                payload.to_string(),
            );
        }
    }

    /// Lists all direct and group conversations ordered by most recent activity first.
    pub fn list_conversations(&self) -> Result<Vec<Conversation>, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        storage.list_conversations()
    }

    /// Loads a single conversation by ID.
    pub fn get_conversation(&self, id: &str) -> Result<Option<Conversation>, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        storage.get_conversation(id)
    }

    /// Finds or creates the deterministic 1:1 direct conversation with `remote_peer_id`.
    pub fn ensure_dm_conversation(
        &self,
        remote_peer_id: &str,
        remote_name: &str,
    ) -> Result<Conversation, CoreError> {
        let trimmed_peer = remote_peer_id.trim();
        if trimmed_peer.is_empty() {
            return Err(CoreError::InvalidArg {
                msg: "remote_peer_id cannot be empty".into(),
            });
        }
        let local_id = self.local_peer_id().unwrap_or_else(|| "local".to_string());
        let id = dm_conversation_id(&local_id, trimmed_peer);
        let now = chrono::Utc::now().timestamp_millis();
        let title = if remote_name.trim().is_empty() {
            trimmed_peer.to_string()
        } else {
            remote_name.trim().to_string()
        };
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        if let Some(existing) = storage.get_conversation(&id)? {
            return Ok(existing);
        }
        let conv = Conversation {
            id: id.clone(),
            kind: ConversationKind::Direct,
            title,
            member_peer_ids: vec![trimmed_peer.to_string()],
            created_at: now,
            updated_at: now,
            unread_count: 0,
            last_message_preview: String::new(),
        };
        storage.upsert_conversation(&conv)?;
        Ok(conv)
    }

    /// Creates a multi-device group conversation, persists it locally, and announces it
    /// to every selected member peer when the sync engine is running.
    pub fn create_group_conversation(
        &self,
        title: &str,
        member_peer_ids: Vec<String>,
    ) -> Result<Conversation, CoreError> {
        let clean_title = title.trim();
        if clean_title.is_empty() {
            return Err(CoreError::InvalidArg {
                msg: "group title cannot be empty".into(),
            });
        }
        let local_id = self.local_peer_id();
        let mut unique_members: Vec<String> = Vec::new();
        for peer in member_peer_ids {
            let trimmed = peer.trim();
            if trimmed.is_empty() || local_id.as_deref() == Some(trimmed) {
                continue;
            }
            if !unique_members.iter().any(|existing| existing == trimmed) {
                unique_members.push(trimmed.to_string());
            }
        }
        if unique_members.is_empty() {
            return Err(CoreError::InvalidArg {
                msg: "group requires at least one remote peer".into(),
            });
        }
        let now = chrono::Utc::now().timestamp_millis();
        let conv = Conversation {
            id: format!("grp:{}", uuid::Uuid::new_v4()),
            kind: ConversationKind::Group,
            title: clean_title.to_string(),
            member_peer_ids: unique_members.clone(),
            created_at: now,
            updated_at: now,
            unread_count: 0,
            last_message_preview: String::new(),
        };
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.upsert_conversation(&conv)?;
        }
        self.broadcast_group_metadata(&conv);
        Ok(conv)
    }

    /// Renames an existing group conversation locally and broadcasts the updated
    /// group metadata to every member peer when the sync engine is running.
    pub fn rename_group_conversation(
        &self,
        conversation_id: &str,
        new_title: &str,
    ) -> Result<Conversation, CoreError> {
        let clean_title = new_title.trim();
        if clean_title.is_empty() {
            return Err(CoreError::InvalidArg {
                msg: "group title cannot be empty".into(),
            });
        }
        let mut conv =
            self.get_conversation(conversation_id)?
                .ok_or_else(|| CoreError::InvalidArg {
                    msg: format!("unknown conversation: {conversation_id}"),
                })?;
        if conv.kind != ConversationKind::Group {
            return Err(CoreError::InvalidArg {
                msg: "only group conversations can be renamed".into(),
            });
        }
        conv.title = clean_title.to_string();
        conv.updated_at = chrono::Utc::now().timestamp_millis();
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.upsert_conversation(&conv)?;
        }
        self.broadcast_group_metadata(&conv);
        Ok(conv)
    }

    /// Adds one or more remote peers to an existing group conversation and broadcasts
    /// the updated roster and title to all group members.
    pub fn add_group_members(
        &self,
        conversation_id: &str,
        new_member_peer_ids: &[String],
    ) -> Result<Conversation, CoreError> {
        let mut conv =
            self.get_conversation(conversation_id)?
                .ok_or_else(|| CoreError::InvalidArg {
                    msg: format!("unknown conversation: {conversation_id}"),
                })?;
        if conv.kind != ConversationKind::Group {
            return Err(CoreError::InvalidArg {
                msg: "only group conversations can add members".into(),
            });
        }
        let local_id = self.local_peer_id();
        let mut added = 0usize;
        for peer in new_member_peer_ids {
            let trimmed = peer.trim();
            if trimmed.is_empty() || local_id.as_deref() == Some(trimmed) {
                continue;
            }
            if !conv
                .member_peer_ids
                .iter()
                .any(|existing| existing == trimmed)
            {
                conv.member_peer_ids.push(trimmed.to_string());
                added += 1;
            }
        }
        if added == 0 {
            return Err(CoreError::InvalidArg {
                msg: "no new remote peers to add".into(),
            });
        }
        conv.updated_at = chrono::Utc::now().timestamp_millis();
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.upsert_conversation(&conv)?;
        }
        self.broadcast_group_metadata(&conv);
        Ok(conv)
    }

    fn broadcast_group_metadata(&self, conv: &Conversation) {
        let local_id = self.local_peer_id();
        let mut wire_members = conv.member_peer_ids.clone();
        if let Some(local) = local_id
            && !wire_members.iter().any(|m| m == &local)
        {
            wire_members.push(local);
        }
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.send_group_sync(
                conv.member_peer_ids.clone(),
                conv.id.clone(),
                conv.title.clone(),
                wire_members,
                conv.created_at,
            );
        }
    }

    /// Resets the unread counter on `conversation_id` to zero.
    pub fn mark_conversation_read(&self, conversation_id: &str) -> Result<(), CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        storage.mark_conversation_read(conversation_id)
    }

    /// Lists up to `limit` most recent messages in `conversation_id` in chronological order.
    pub fn list_chat_messages(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        storage.list_chat_messages(conversation_id, limit)
    }

    /// Persists and sends a plain-text message to all members of `conversation_id`.
    pub fn send_chat_text(
        &self,
        conversation_id: &str,
        sender_name: &str,
        text: &str,
    ) -> Result<ChatMessage, CoreError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidArg {
                msg: "message text cannot be empty".into(),
            });
        }
        let conv =
            self.get_conversation(conversation_id)?
                .ok_or_else(|| CoreError::InvalidArg {
                    msg: format!("unknown conversation: {conversation_id}"),
                })?;
        let now = chrono::Utc::now().timestamp_millis();
        let local_peer = self.local_peer_id();
        let message_id = uuid::Uuid::new_v4().to_string();
        let has_engine = self
            .sync_engine
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        let msg = ChatMessage {
            id: message_id.clone(),
            conversation_id: conv.id.clone(),
            sender_peer_id: local_peer.clone().unwrap_or_else(|| "local".to_string()),
            sender_name: sender_name.to_string(),
            is_outgoing: true,
            kind: MessageKind::Text,
            body: trimmed.to_string(),
            file_name: None,
            file_size: None,
            file_sha256: None,
            local_path: None,
            transfer_state: None,
            transfer_progress: 0.0,
            share_id: None,
            created_at: now,
            delivery_state: if has_engine { "sent" } else { "pending" }.to_string(),
        };
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.save_chat_message(&msg, false)?;
        }
        let envelope = build_wire_envelope(&conv, local_peer.as_deref(), &msg, None, None);
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.send_chat_message(conv.member_peer_ids.clone(), envelope, None);
        }
        Ok(msg)
    }

    /// Persists and sends an image attachment. Images up to 4 MiB are sent inline
    /// for instant preview; larger images automatically fall back to chunked file copy.
    pub fn send_chat_image(
        &self,
        conversation_id: &str,
        sender_name: &str,
        image_path: &Path,
    ) -> Result<ChatMessage, CoreError> {
        let meta = std::fs::metadata(image_path).map_err(|e| CoreError::InvalidArg {
            msg: format!("cannot read image {}: {e}", image_path.display()),
        })?;
        if meta.len() > MAX_INLINE_IMAGE_BYTES {
            return self.send_chat_file(conversation_id, sender_name, image_path);
        }
        let conv =
            self.get_conversation(conversation_id)?
                .ok_or_else(|| CoreError::InvalidArg {
                    msg: format!("unknown conversation: {conversation_id}"),
                })?;
        let bytes = std::fs::read(image_path).map_err(|e| CoreError::InvalidArg {
            msg: format!("cannot read image {}: {e}", image_path.display()),
        })?;
        let sha256 = sha256_file(image_path).map_err(|e| CoreError::InvalidArg {
            msg: format!("cannot hash image {}: {e}", image_path.display()),
        })?;
        let raw_name = image_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image.png");
        let safe_name = sanitize_file_name(raw_name);
        let now = chrono::Utc::now().timestamp_millis();
        let local_peer = self.local_peer_id();
        let message_id = uuid::Uuid::new_v4().to_string();
        let has_engine = self
            .sync_engine
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        let file_meta = ChatFileMeta {
            file_name: safe_name.clone(),
            file_size: bytes.len() as u64,
            sha256: sha256.clone(),
            total_chunks: 1,
            chunk_size: bytes.len().min(u32::MAX as usize) as u32,
        };
        let msg = ChatMessage {
            id: message_id,
            conversation_id: conv.id.clone(),
            sender_peer_id: local_peer.clone().unwrap_or_else(|| "local".to_string()),
            sender_name: sender_name.to_string(),
            is_outgoing: true,
            kind: MessageKind::Image,
            body: safe_name.clone(),
            file_name: Some(safe_name),
            file_size: Some(bytes.len() as i64),
            file_sha256: Some(sha256),
            local_path: Some(image_path.to_string_lossy().to_string()),
            transfer_state: Some("completed".to_string()),
            transfer_progress: 1.0,
            share_id: None,
            created_at: now,
            delivery_state: if has_engine { "sent" } else { "pending" }.to_string(),
        };
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.save_chat_message(&msg, false)?;
        }
        let envelope =
            build_wire_envelope(&conv, local_peer.as_deref(), &msg, Some(file_meta), None);
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.send_chat_message(conv.member_peer_ids.clone(), envelope, Some(bytes));
        }
        Ok(msg)
    }

    /// Persists and streams a full P2P file copy in 256 KiB chunks with SHA-256
    /// integrity verification to every member of `conversation_id`.
    pub fn send_chat_file(
        &self,
        conversation_id: &str,
        sender_name: &str,
        file_path: &Path,
    ) -> Result<ChatMessage, CoreError> {
        let meta = std::fs::metadata(file_path).map_err(|e| CoreError::InvalidArg {
            msg: format!("cannot stat file {}: {e}", file_path.display()),
        })?;
        if !meta.is_file() {
            return Err(CoreError::InvalidArg {
                msg: format!("not a regular file: {}", file_path.display()),
            });
        }
        let conv =
            self.get_conversation(conversation_id)?
                .ok_or_else(|| CoreError::InvalidArg {
                    msg: format!("unknown conversation: {conversation_id}"),
                })?;
        let file_size = meta.len();
        let sha256 = sha256_file(file_path).map_err(|e| CoreError::InvalidArg {
            msg: format!("cannot hash file {}: {e}", file_path.display()),
        })?;
        let raw_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment");
        let safe_name = sanitize_file_name(raw_name);
        let chunk_size = CHAT_FILE_CHUNK_BYTES as u64;
        let total_chunks = if file_size == 0 {
            0
        } else {
            file_size.div_ceil(chunk_size).min(u32::MAX as u64) as u32
        };
        let now = chrono::Utc::now().timestamp_millis();
        let local_peer = self.local_peer_id();
        let message_id = uuid::Uuid::new_v4().to_string();
        let has_engine = self
            .sync_engine
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        let file_meta = ChatFileMeta {
            file_name: safe_name.clone(),
            file_size,
            sha256: sha256.clone(),
            total_chunks,
            chunk_size: CHAT_FILE_CHUNK_BYTES as u32,
        };
        let msg = ChatMessage {
            id: message_id,
            conversation_id: conv.id.clone(),
            sender_peer_id: local_peer.clone().unwrap_or_else(|| "local".to_string()),
            sender_name: sender_name.to_string(),
            is_outgoing: true,
            kind: MessageKind::FileCopy,
            body: safe_name.clone(),
            file_name: Some(safe_name),
            file_size: Some(file_size as i64),
            file_sha256: Some(sha256),
            local_path: Some(file_path.to_string_lossy().to_string()),
            transfer_state: Some(
                if has_engine {
                    if file_size == 0 {
                        "completed"
                    } else {
                        "sending"
                    }
                } else {
                    "pending"
                }
                .to_string(),
            ),
            transfer_progress: if file_size == 0 && has_engine {
                1.0
            } else {
                0.0
            },
            share_id: None,
            created_at: now,
            delivery_state: if has_engine { "sent" } else { "pending" }.to_string(),
        };
        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.save_chat_message(&msg, false)?;
        }
        let envelope =
            build_wire_envelope(&conv, local_peer.as_deref(), &msg, Some(file_meta), None);
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.send_chat_file(
                conv.member_peer_ids.clone(),
                envelope,
                file_path.to_path_buf(),
            );
        }
        Ok(msg)
    }

    // ── Zero-download network file shares (Phase 3) ───────────────

    /// Returns the bound TCP port of the embedded HTTP Range + WebDAV share server,
    /// or `None` if sync has not been started.
    pub fn sync_share_port(&self) -> Option<u16> {
        let guard = self.sync_engine.lock().ok()?;
        let port = guard.as_ref()?.share_port();
        (port > 0).then_some(port)
    }

    /// Lists all local and remote network shares (active first, newest first).
    pub fn list_file_shares(&self) -> Result<Vec<FileShare>, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        storage.list_file_shares()
    }

    /// Looks up a single network share by its ID.
    pub fn get_file_share(&self, share_id: &str) -> Result<Option<FileShare>, CoreError> {
        let storage = self
            .storage
            .lock()
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        storage.get_file_share(share_id)
    }

    /// Shares a local file or directory over the embedded HTTP Range + WebDAV server
    /// without copying its bytes over libp2p, and posts a share card to `conversation_id`.
    pub fn share_path_in_conversation(
        &self,
        conversation_id: &str,
        sender_name: &str,
        path: &Path,
        access_mode: ShareAccessMode,
        ttl_secs: Option<u64>,
    ) -> Result<(FileShare, ChatMessage), CoreError> {
        let canonical = std::fs::canonicalize(path).map_err(|e| CoreError::InvalidArg {
            msg: format!("cannot access shared path {}: {e}", path.display()),
        })?;
        let meta = std::fs::metadata(&canonical).map_err(|e| CoreError::InvalidArg {
            msg: format!("cannot stat shared path {}: {e}", canonical.display()),
        })?;
        let is_dir = meta.is_dir();
        if !is_dir && !meta.is_file() {
            return Err(CoreError::InvalidArg {
                msg: format!(
                    "only regular files or directories can be shared: {}",
                    canonical.display()
                ),
            });
        }
        let size_bytes = if is_dir { 0 } else { meta.len() };
        let conv =
            self.get_conversation(conversation_id)?
                .ok_or_else(|| CoreError::InvalidArg {
                    msg: format!("unknown conversation: {conversation_id}"),
                })?;

        let (share_port, advertised_hosts, local_peer_id) = {
            let guard = self
                .sync_engine
                .lock()
                .map_err(|e| CoreError::Sync { msg: e.to_string() })?;
            let Some(engine) = guard.as_ref() else {
                return Err(CoreError::Sync {
                    msg: "请先开启设备同步后再发起网络共享".to_string(),
                });
            };
            let port = engine.share_port();
            if port == 0 {
                return Err(CoreError::Sync {
                    msg: "内嵌网络共享服务未就绪".to_string(),
                });
            }
            (
                port,
                engine.advertised_hosts(),
                engine.local_peer_id().to_string(),
            )
        };

        let raw_name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(if is_dir {
                "shared-folder"
            } else {
                "shared-file"
            });
        let display_name = sanitize_file_name(raw_name);
        let share_id = format!("shr:{}", uuid::Uuid::new_v4());
        let token = uuid::Uuid::new_v4().simple().to_string();
        let now = chrono::Utc::now().timestamp_millis();
        let expires_at = ttl_secs.map(|s| now.saturating_add(s.saturating_mul(1000) as i64));

        let urls: Vec<String> = advertised_hosts
            .iter()
            .map(|host| build_share_url(host, share_port, &share_id, &token, &display_name, is_dir))
            .collect();

        let grant = ShareGrant {
            share_id: share_id.clone(),
            token: token.clone(),
            canonical_root: canonical.clone(),
            display_name: display_name.clone(),
            is_dir,
            read_write: access_mode.is_read_write(),
            expires_at,
            revoked: false,
        };

        let share = FileShare {
            id: share_id.clone(),
            conversation_id: conv.id.clone(),
            owner_peer_id: local_peer_id.clone(),
            owner_name: sender_name.to_string(),
            is_local: true,
            root_path: Some(canonical.to_string_lossy().to_string()),
            display_name: display_name.clone(),
            is_dir,
            size_bytes,
            access_mode,
            protocol: "http_webdav".to_string(),
            urls: urls.clone(),
            token,
            created_at: now,
            expires_at,
            revoked: false,
        };

        let message_id = uuid::Uuid::new_v4().to_string();
        let msg = ChatMessage {
            id: message_id,
            conversation_id: conv.id.clone(),
            sender_peer_id: local_peer_id.clone(),
            sender_name: sender_name.to_string(),
            is_outgoing: true,
            kind: MessageKind::FileShare,
            body: display_name.clone(),
            file_name: Some(display_name.clone()),
            file_size: Some(size_bytes as i64),
            file_sha256: None,
            local_path: Some(canonical.to_string_lossy().to_string()),
            transfer_state: Some("sharing".to_string()),
            transfer_progress: 1.0,
            share_id: Some(share_id.clone()),
            created_at: now,
            delivery_state: "sent".to_string(),
        };

        let share_meta = ChatShareMeta {
            share_id,
            display_name,
            is_dir,
            size_bytes,
            access_mode: access_mode.as_str().to_string(),
            protocol: "http_webdav".to_string(),
            urls,
            expires_at,
        };

        {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            storage.save_file_share(&share)?;
            storage.save_chat_message(&msg, false)?;
        }

        let envelope =
            build_wire_envelope(&conv, Some(&local_peer_id), &msg, None, Some(share_meta));
        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.register_local_share(grant);
            engine.send_chat_message(conv.member_peer_ids.clone(), envelope, None);
        }

        Ok((share, msg))
    }

    /// Immediately revokes a network share locally (410 Gone on HTTP/WebDAV) and notifies conversation peers.
    pub fn revoke_file_share(&self, share_id: &str) -> Result<(), CoreError> {
        let existing = {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            let found = storage.get_file_share(share_id)?;
            storage.revoke_file_share(share_id)?;
            found
        };

        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.revoke_local_share(share_id);
            if let Some(share) = existing
                && share.is_local
                && let Ok(Some(conv)) = self.get_conversation(&share.conversation_id)
            {
                engine.send_share_revoked(conv.member_peer_ids, share.id, share.conversation_id);
            }
        }
        Ok(())
    }

    /// Switches a local network share between [`ShareAccessMode::ReadOnly`] and [`ShareAccessMode::ReadWrite`].
    pub fn set_file_share_access_mode(
        &self,
        share_id: &str,
        mode: ShareAccessMode,
    ) -> Result<(), CoreError> {
        let existing = {
            let storage = self
                .storage
                .lock()
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            let found = storage.get_file_share(share_id)?;
            storage.update_file_share_access_mode(share_id, mode)?;
            found
        };

        if let Ok(guard) = self.sync_engine.lock()
            && let Some(engine) = guard.as_ref()
        {
            engine.set_local_share_read_write(share_id, mode.is_read_write());
            if let Some(share) = existing
                && share.is_local
                && let Ok(Some(conv)) = self.get_conversation(&share.conversation_id)
            {
                engine.send_share_access_changed(
                    conv.member_peer_ids,
                    share.id,
                    share.conversation_id,
                    mode.as_str().to_string(),
                );
            }
        }
        Ok(())
    }
}

fn build_wire_envelope(
    conv: &Conversation,
    local_peer_id: Option<&str>,
    msg: &ChatMessage,
    file_meta: Option<ChatFileMeta>,
    share_meta: Option<ChatShareMeta>,
) -> ChatEnvelope {
    let mut wire_members = conv.member_peer_ids.clone();
    if let Some(local) = local_peer_id
        && !wire_members.iter().any(|m| m == local)
    {
        wire_members.push(local.to_string());
    }
    ChatEnvelope {
        message_id: msg.id.clone(),
        conversation_id: conv.id.clone(),
        conversation_kind: conv.kind.as_str().to_string(),
        conversation_title: conv.title.clone(),
        member_peer_ids: wire_members,
        sender_name: msg.sender_name.clone(),
        kind: msg.kind.as_str().to_string(),
        body: msg.body.clone(),
        file_meta,
        share_meta,
        created_at: msg.created_at,
    }
}

// ── Deduplication ─────────────────────────────────────────────────

/// Pasteboard types that change on every copy without changing what the user
/// actually copied (browser metadata, our own marker, ...). They must not
/// defeat deduplication.
fn is_transient(content_type: &str) -> bool {
    matches!(
        content_type,
        "com.apple.modified"
            | "com.manispocket.from-manispocket"
            | "com.apple.linkpresentation.metadata"
            | "com.apple.custom-webkit-pasteboard-data"
            | "com.apple.pasteboard.promised-file-url"
            | "org.chromium.source-url"
            | "org.chromium.source-web-custom-data"
            | "com.apple.NSItemProvider.Providers"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_item(id: &str, title: &str, types: &[(&str, &[u8])]) -> ClipboardItem {
        ClipboardItem {
            id: id.to_string(),
            application: None,
            first_copied_at: 1000,
            last_copied_at: 1000,
            number_of_copies: 1,
            pin: None,
            title: title.to_string(),
            contents: types
                .iter()
                .map(|(t, v)| ClipboardContent {
                    content_type: t.to_string(),
                    value: Some(v.to_vec()),
                })
                .collect(),
            sync_timestamp: 1000,
            sync_source: None,
            sync_deleted: false,
        }
    }

    #[test]
    fn a_json_history_is_imported_newest_first() {
        let directory = std::env::temp_dir().join(format!("manis-json-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let path = directory.join("history.json");
        std::fs::write(&path, r#"["newest","older","with \"quotes\"",""]"#).expect("write");

        let manager = HistoryManager::new(":memory:".to_string()).expect("open");
        let imported = manager
            .import_json_history(path.display().to_string().as_str())
            .expect("import");
        // The empty entry is skipped.
        assert_eq!(imported, 3);

        let items = manager.load_metadata().expect("metadata");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].title, "newest");
        assert_eq!(items[1].title, "older");
        assert_eq!(items[2].title, "with \"quotes\"");
        assert!(
            items[0].last_copied_at > items[2].last_copied_at,
            "the newest entry must stay the newest"
        );

        let contents = manager.contents(items[0].id.clone()).expect("contents");
        assert_eq!(contents[0].value.as_deref(), Some(&b"newest"[..]));

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_missing_or_broken_json_history_is_not_fatal() {
        let manager = HistoryManager::new(":memory:".to_string()).expect("open");
        assert_eq!(
            manager
                .import_json_history("/nonexistent/history.json")
                .expect("missing file is fine"),
            0
        );

        let directory = std::env::temp_dir().join(format!("manis-json-bad-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let path = directory.join("history.json");
        std::fs::write(&path, "not json at all").expect("write");
        assert!(
            manager
                .import_json_history(path.display().to_string().as_str())
                .is_err(),
            "a broken file must be reported"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn test_add_and_load() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        mgr.add(
            make_item("1", "Hello", &[("public.utf8-plain-text", b"Hello")]),
            100,
            false,
        )
        .unwrap();
        assert_eq!(mgr.load().unwrap().len(), 1);
    }

    #[test]
    fn dedup_ignores_transient_types_and_requires_all_contents() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        mgr.add(
            make_item("a", "Hello", &[("public.utf8-plain-text", b"Hello")]),
            1000,
            false,
        )
        .unwrap();

        // A transient marker alone must not defeat deduplication.
        let mut with_marker = make_item(
            "b",
            "Hello",
            &[
                ("public.utf8-plain-text", b"Hello"),
                ("com.apple.modified", b"123"),
            ],
        );
        with_marker.last_copied_at = 2000;
        let merged = mgr.add(with_marker, 1000, false).unwrap();
        assert_eq!(merged.id, "a");
        assert_eq!(merged.number_of_copies, 2);
        assert_eq!(mgr.load_metadata().unwrap().len(), 1);

        // An extra non-transient payload is a different item.
        let with_image = make_item(
            "c",
            "Hello",
            &[
                ("public.utf8-plain-text", b"Hello"),
                ("public.png", b"\x89PNG"),
            ],
        );
        let added = mgr.add(with_image, 1000, false).unwrap();
        assert_eq!(added.id, "c");
        assert_eq!(mgr.load_metadata().unwrap().len(), 2);
    }

    #[test]
    fn text_from_a_peer_merges_with_the_same_local_text() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        // Captured locally on macOS.
        mgr.add(
            make_item("local", "hi", &[("public.utf8-plain-text", b"hi")]),
            1000,
            false,
        )
        .unwrap();

        // The same text arriving from a peer, spelled the way the wire does.
        let mut from_peer = make_item("peer", "", &[("text/plain;charset=utf-8", b"hi")]);
        from_peer.sync_source = Some("12D3KooPeer".into());
        let merged = mgr.add(from_peer, 1000, false).unwrap();

        assert_eq!(merged.id, "local", "peer copy should merge, not duplicate");
        assert_eq!(merged.number_of_copies, 2);
        assert_eq!(mgr.load_metadata().unwrap().len(), 1);
    }

    #[test]
    fn trimming_drops_only_the_oldest_unpinned_entries() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        for (index, text) in ["one", "two", "three"].iter().enumerate() {
            let mut item = make_item(text, text, &[("public.utf8-plain-text", text.as_bytes())]);
            item.last_copied_at = 1000 + index as i64;
            mgr.add(item, 2, false).unwrap();
        }
        let titles: Vec<String> = mgr
            .load_metadata()
            .unwrap()
            .into_iter()
            .map(|item| item.title)
            .collect();
        assert_eq!(titles, vec!["three".to_string(), "two".to_string()]);
    }

    #[test]
    fn metadata_load_skips_payloads_and_contents_load_on_demand() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        mgr.add(
            make_item("1", "Hello", &[("public.utf8-plain-text", b"Hello")]),
            1000,
            false,
        )
        .unwrap();
        let blob = vec![7u8; 4096];
        mgr.add(
            make_item("2", "Blob", &[("public.png", &blob)]),
            1000,
            false,
        )
        .unwrap();

        let metadata = mgr.load_metadata().unwrap();
        assert_eq!(metadata.len(), 2);
        assert!(
            metadata
                .iter()
                .flat_map(|item| item.contents.iter())
                .all(|content| content.value.is_none()),
            "metadata must not carry payloads"
        );
        // The types still come along: the list needs them to tell an image row
        // from a text row without loading the payload.
        assert!(
            metadata
                .iter()
                .any(|item| item.contents.iter().any(|c| c.content_type == "public.png"))
        );
        // Listing and search only need titles, which metadata still provides.
        assert!(metadata.iter().any(|item| item.title == "Blob"));

        let contents = mgr.contents("2".to_string()).unwrap();
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0].value.as_deref(), Some(blob.as_slice()));
    }

    #[test]
    fn test_delete() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        mgr.add(
            make_item("1", "Hello", &[("public.utf8-plain-text", b"Hello")]),
            100,
            false,
        )
        .unwrap();
        mgr.delete("1".to_string()).unwrap();
        assert!(mgr.load().unwrap().is_empty());
    }

    #[test]
    fn test_deduplication() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        mgr.add(
            make_item("1", "Hello", &[("public.utf8-plain-text", b"Hello")]),
            100,
            false,
        )
        .unwrap();
        let mut item2 = make_item("2", "Hello", &[("public.utf8-plain-text", b"Hello")]);
        item2.last_copied_at = 2000;
        let result = mgr.add(item2, 100, false).unwrap();
        assert_eq!(result.id, "1");
        assert_eq!(result.number_of_copies, 2);
    }

    #[test]
    fn test_toggle_pin() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        mgr.add(
            make_item("1", "Hello", &[("public.utf8-plain-text", b"Hello")]),
            100,
            false,
        )
        .unwrap();
        let pinned = mgr
            .toggle_pin("1".to_string(), vec!["b".to_string()])
            .unwrap();
        assert_eq!(pinned.pin, Some("b".to_string()));
    }

    #[test]
    fn test_size_limit() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        for i in 0..5 {
            mgr.add(
                make_item(
                    &format!("{}", i),
                    &format!("Item {}", i),
                    &[("public.utf8-plain-text", b"text")],
                ),
                3,
                false,
            )
            .unwrap();
        }
        assert!(mgr.load().unwrap().len() <= 3);
    }

    #[test]
    fn trust_tier_and_chat_conversations_persist_cleanly() {
        let mgr = HistoryManager::new(":memory:".to_string()).unwrap();
        mgr.save_paired_peer("peer-linux".into(), "LinuxDesktop".into(), false);
        assert_eq!(
            mgr.get_peer_trust_tier("peer-linux").unwrap(),
            TrustTier::SelfDevice
        );

        mgr.set_peer_trust_tier("peer-linux", TrustTier::Friend)
            .unwrap();
        assert_eq!(
            mgr.get_peer_trust_tier("peer-linux").unwrap(),
            TrustTier::Friend
        );

        let peers_json = mgr.get_paired_peers();
        assert_eq!(peers_json.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(&peers_json[0]).unwrap();
        assert_eq!(parsed["trustTier"], "friend");

        let dm = mgr
            .ensure_dm_conversation("peer-linux", "LinuxDesktop")
            .unwrap();
        assert_eq!(dm.kind, ConversationKind::Direct);
        let dm_again = mgr
            .ensure_dm_conversation("peer-linux", "LinuxDesktop")
            .unwrap();
        assert_eq!(dm.id, dm_again.id);

        let sent = mgr
            .send_chat_text(&dm.id, "MacBook", "你好 LinuxDesktop")
            .unwrap();
        assert_eq!(sent.kind, MessageKind::Text);
        assert_eq!(sent.delivery_state, "pending");

        let dir = std::env::temp_dir().join(format!("manis-chat-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sample = dir.join("clip.bin");
        std::fs::write(&sample, vec![0x42u8; 300_000]).unwrap();
        let file_msg = mgr.send_chat_file(&dm.id, "MacBook", &sample).unwrap();
        assert_eq!(file_msg.kind, MessageKind::FileCopy);
        assert_eq!(file_msg.file_name.as_deref(), Some("clip.bin"));
        assert_eq!(file_msg.file_size, Some(300_000));
        assert!(file_msg.file_sha256.as_deref().unwrap_or("").len() == 64);

        let msgs = mgr.list_chat_messages(&dm.id, 50).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].body, "你好 LinuxDesktop");
        assert_eq!(msgs[1].file_name.as_deref(), Some("clip.bin"));

        let grp = mgr
            .create_group_conversation(
                "联调群",
                vec!["peer-linux".into(), "peer-mini".into(), "peer-linux".into()],
            )
            .unwrap();
        assert_eq!(grp.kind, ConversationKind::Group);
        assert_eq!(grp.member_peer_ids, vec!["peer-linux", "peer-mini"]);

        let renamed = mgr
            .rename_group_conversation(&grp.id, "  核心开发群  ")
            .unwrap();
        assert_eq!(renamed.title, "核心开发群");
        assert!(mgr.rename_group_conversation(&grp.id, "   ").is_err());
        assert!(mgr.rename_group_conversation(&dm.id, "非法改名").is_err());

        let expanded = mgr
            .add_group_members(
                &grp.id,
                &["peer-linux".into(), "peer-ipad".into(), "peer-ipad".into()],
            )
            .unwrap();
        assert_eq!(
            expanded.member_peer_ids,
            vec!["peer-linux", "peer-mini", "peer-ipad"]
        );
        assert!(
            mgr.add_group_members(&grp.id, &["peer-linux".into()])
                .is_err()
        );
        assert!(
            mgr.add_group_members(&dm.id, &["peer-ipad".into()])
                .is_err()
        );

        let convs = mgr.list_conversations().unwrap();
        assert_eq!(convs.len(), 2);
        let stored_grp = mgr.get_conversation(&grp.id).unwrap().unwrap();
        assert_eq!(stored_grp.title, "核心开发群");
        assert_eq!(stored_grp.member_peer_ids.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
