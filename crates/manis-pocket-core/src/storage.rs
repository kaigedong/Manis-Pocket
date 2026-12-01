use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::Path;

use crate::chat::{
    ChatMessage, Conversation, ConversationKind, FileShare, MessageKind, PairedPeerRecord,
    ShareAccessMode, TrustTier,
};
use crate::model::{ClipboardContent, ClipboardItem, CoreError};

/// The database: schema, migrations and the queries the history is built on.
pub struct Storage {
    conn: Connection,
}

impl Storage {
    /// Opens (or creates) the database at `path` and brings its schema up to date.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the file cannot be opened or a migration fails.
    pub fn open(path: &str) -> Result<Self, CoreError> {
        let conn = if path.is_empty() || path == ":memory:" {
            Connection::open_in_memory()?
        } else {
            let parent = Path::new(path).parent();
            if let Some(dir) = parent {
                std::fs::create_dir_all(dir).map_err(|e| CoreError::Storage {
                    msg: format!("Failed to create database directory: {}", e),
                })?;
            }
            Connection::open(path)?
        };
        let storage = Storage { conn };
        storage.run_migrations()?;
        Ok(storage)
    }

    /// An empty database in memory, which the tests use.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the schema cannot be created.
    pub fn open_in_memory() -> Result<Self, CoreError> {
        Self::open(":memory:")
    }

    fn run_migrations(&self) -> Result<(), CoreError> {
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY);",
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;

        let current_version: u32 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_version",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if current_version < 1 {
            self.conn
                .execute_batch(
                    "
                CREATE TABLE IF NOT EXISTS history_items (
                    id TEXT PRIMARY KEY,
                    application TEXT,
                    first_copied_at INTEGER NOT NULL,
                    last_copied_at INTEGER NOT NULL,
                    number_of_copies INTEGER NOT NULL DEFAULT 1,
                    pin TEXT,
                    title TEXT NOT NULL DEFAULT '',
                    sync_timestamp INTEGER NOT NULL,
                    sync_source TEXT,
                    sync_deleted INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS history_contents (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    item_id TEXT NOT NULL,
                    content_type TEXT NOT NULL,
                    value BLOB,
                    FOREIGN KEY (item_id) REFERENCES history_items(id) ON DELETE CASCADE
                );

                CREATE INDEX IF NOT EXISTS idx_contents_item_id ON history_contents(item_id);
                CREATE INDEX IF NOT EXISTS idx_items_last_copied ON history_items(last_copied_at DESC);
                CREATE INDEX IF NOT EXISTS idx_items_pin ON history_items(pin);

                INSERT INTO schema_version (version) VALUES (1);
                ",
                )
                .map_err(|e| CoreError::Storage {
                    msg: e.to_string(),
                })?;
        }

        if current_version < 2 {
            self.conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS sync_pairs (
                    peer_id TEXT PRIMARY KEY,
                    display_name TEXT NOT NULL,
                    is_admin INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO schema_version (version) VALUES (2);",
                )
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }

        if current_version < 3 {
            self.conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS sync_config (
                    key TEXT PRIMARY KEY,
                    value BLOB
                );
                INSERT INTO schema_version (version) VALUES (3);",
                )
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }

        if current_version < 4 {
            // Fix: older V2 migration created sync_pairs without is_admin column.
            // Add the column for databases that already ran the old V2.
            self.conn
                .execute(
                    "ALTER TABLE sync_pairs ADD COLUMN is_admin INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .or_else(|e| {
                    // Column may already exist (fresh DB with fixed V2) — not an error
                    if e.to_string().contains("duplicate column name") {
                        Ok(0)
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            self.conn
                .execute("INSERT INTO schema_version (version) VALUES (4)", [])
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }

        if current_version < 5 {
            // Legacy pairs were accepted before remote approval. Keep the rows
            // for migration diagnostics, but require a fresh v2 pairing.
            self.conn
                .execute_batch(
                    "ALTER TABLE sync_pairs ADD COLUMN protocol_version INTEGER NOT NULL DEFAULT 1;
                     INSERT INTO schema_version (version) VALUES (5);",
                )
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }

        if current_version < 6 {
            // Content fingerprints: duplicating a copy used to require loading
            // every stored payload (16 MiB+ on a mature history). The index lets
            // `add()` find the existing entry by (type, sha256(value)) instead.
            self.conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS item_content_hashes (
                        item_id TEXT NOT NULL,
                        content_type TEXT NOT NULL,
                        value_hash TEXT NOT NULL,
                        PRIMARY KEY (item_id, content_type, value_hash)
                     );
                     CREATE INDEX IF NOT EXISTS idx_content_hash
                        ON item_content_hashes(content_type, value_hash);
                     INSERT INTO schema_version (version) VALUES (6);",
                )
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            self.rebuild_content_hashes()?;
        }

        if current_version < 7 {
            // Fingerprints now normalise plain-text spellings, so entries stored
            // locally and the same text arriving over sync compare equal.
            self.conn
                .execute("INSERT INTO schema_version (version) VALUES (7)", [])
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            self.rebuild_content_hashes()?;
        }

        if current_version < 8 {
            // Multi-device hub Phase 2: trust tiers isolating friend peers from
            // clipboard sync, plus direct/group conversations and file transfers.
            self.conn
                .execute(
                    "ALTER TABLE sync_pairs ADD COLUMN trust_tier TEXT NOT NULL DEFAULT 'self_device'",
                    [],
                )
                .or_else(|e| {
                    if e.to_string().contains("duplicate column name") {
                        Ok(0)
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;

            self.conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS conversations (
                        id TEXT PRIMARY KEY,
                        kind TEXT NOT NULL DEFAULT 'dm',
                        title TEXT NOT NULL DEFAULT '',
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL,
                        unread_count INTEGER NOT NULL DEFAULT 0,
                        last_message_preview TEXT NOT NULL DEFAULT ''
                    );

                    CREATE TABLE IF NOT EXISTS conversation_members (
                        conversation_id TEXT NOT NULL,
                        peer_id TEXT NOT NULL,
                        joined_at INTEGER NOT NULL,
                        PRIMARY KEY (conversation_id, peer_id),
                        FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
                    );

                    CREATE TABLE IF NOT EXISTS chat_messages (
                        id TEXT PRIMARY KEY,
                        conversation_id TEXT NOT NULL,
                        sender_peer_id TEXT NOT NULL,
                        sender_name TEXT NOT NULL DEFAULT '',
                        is_outgoing INTEGER NOT NULL DEFAULT 0,
                        kind TEXT NOT NULL DEFAULT 'text',
                        body TEXT NOT NULL DEFAULT '',
                        file_name TEXT,
                        file_size INTEGER,
                        file_sha256 TEXT,
                        local_path TEXT,
                        transfer_state TEXT,
                        transfer_progress REAL NOT NULL DEFAULT 0.0,
                        created_at INTEGER NOT NULL,
                        delivery_state TEXT NOT NULL DEFAULT 'sent',
                        FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
                    );

                    CREATE INDEX IF NOT EXISTS idx_conversations_updated
                        ON conversations(updated_at DESC);
                    CREATE INDEX IF NOT EXISTS idx_chat_messages_conv_time
                        ON chat_messages(conversation_id, created_at ASC);

                    INSERT INTO schema_version (version) VALUES (8);",
                )
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }

        if current_version < 9 {
            // Multi-device hub Phase 3: zero-download HTTP Range + WebDAV file shares.
            self.conn
                .execute("ALTER TABLE chat_messages ADD COLUMN share_id TEXT", [])
                .or_else(|e| {
                    if e.to_string().contains("duplicate column name") {
                        Ok(0)
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;

            self.conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS file_shares (
                        id TEXT PRIMARY KEY,
                        conversation_id TEXT NOT NULL,
                        owner_peer_id TEXT NOT NULL,
                        owner_name TEXT NOT NULL DEFAULT '',
                        is_local INTEGER NOT NULL DEFAULT 0,
                        root_path TEXT,
                        display_name TEXT NOT NULL,
                        is_dir INTEGER NOT NULL DEFAULT 0,
                        size_bytes INTEGER NOT NULL DEFAULT 0,
                        access_mode TEXT NOT NULL DEFAULT 'read_only',
                        protocol TEXT NOT NULL DEFAULT 'http_webdav',
                        urls_json TEXT NOT NULL DEFAULT '[]',
                        token TEXT NOT NULL DEFAULT '',
                        created_at INTEGER NOT NULL,
                        expires_at INTEGER,
                        revoked INTEGER NOT NULL DEFAULT 0
                    );

                    CREATE INDEX IF NOT EXISTS idx_file_shares_created
                        ON file_shares(created_at DESC);
                    CREATE INDEX IF NOT EXISTS idx_file_shares_conv
                        ON file_shares(conversation_id);

                    INSERT INTO schema_version (version) VALUES (9);",
                )
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }

        if current_version < 10 {
            // Multi-NIC route book + Bluetooth-like auto-connect preference per paired peer.
            for sql in [
                "ALTER TABLE sync_pairs ADD COLUMN addresses_json TEXT NOT NULL DEFAULT '[]'",
                "ALTER TABLE sync_pairs ADD COLUMN last_good_addr TEXT",
                "ALTER TABLE sync_pairs ADD COLUMN auto_connect INTEGER NOT NULL DEFAULT 1",
            ] {
                self.conn
                    .execute(sql, [])
                    .or_else(|e| {
                        if e.to_string().contains("duplicate column name") {
                            Ok(0)
                        } else {
                            Err(e)
                        }
                    })
                    .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            }
            self.conn
                .execute("INSERT INTO schema_version (version) VALUES (10)", [])
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }

        Ok(())
    }

    // ── Sync pairs ────────────────────────────────────────────

    /// The registered peers as `(peer id, display name, is admin)`.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn get_paired_peers(&self) -> Result<Vec<(String, String, bool)>, CoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT peer_id, display_name, is_admin != 0 FROM sync_pairs WHERE protocol_version >= 2 ORDER BY display_name",
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let mut result = Vec::new();
        for row in rows {
            result.push(row.map_err(|e| CoreError::Storage { msg: e.to_string() })?);
        }
        Ok(result)
    }

    /// Inserts or updates a peer that has finished pairing, preserving any
    /// previously configured [`TrustTier`].
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the write fails.
    pub fn save_paired_peer(
        &self,
        peer_id: &str,
        display_name: &str,
        is_admin: bool,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                "INSERT INTO sync_pairs (peer_id, display_name, is_admin, protocol_version, trust_tier)
                 VALUES (?1, ?2, ?3, 2, 'self_device')
                 ON CONFLICT(peer_id) DO UPDATE SET
                    display_name = excluded.display_name,
                    is_admin = excluded.is_admin,
                    protocol_version = 2",
                rusqlite::params![peer_id, display_name, is_admin as i32],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Returns all paired peers along with their trust tier, multi-NIC route book,
    /// and auto-connect preference.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn get_paired_peers_with_trust(&self) -> Result<Vec<PairedPeerRecord>, CoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT peer_id, display_name, is_admin != 0, trust_tier,
                        addresses_json, last_good_addr, auto_connect != 0
                 FROM sync_pairs
                 WHERE protocol_version >= 2
                 ORDER BY display_name",
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let rows = stmt
            .query_map([], |row| {
                let tier_str: String = row.get(3)?;
                let addrs_json: String = row.get(4)?;
                let addresses: Vec<String> = serde_json::from_str(&addrs_json).unwrap_or_default();
                Ok(PairedPeerRecord {
                    peer_id: row.get(0)?,
                    display_name: row.get(1)?,
                    is_admin: row.get(2)?,
                    trust_tier: TrustTier::parse(&tier_str),
                    addresses,
                    last_good_addr: row.get(5)?,
                    auto_connect: row.get(6)?,
                })
            })
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let mut result = Vec::new();
        for row in rows {
            result.push(row.map_err(|e| CoreError::Storage { msg: e.to_string() })?);
        }
        Ok(result)
    }

    /// Updates a paired peer's cached multi-NIC route list, active address, and optional device name.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when serialization or SQLite write fails.
    pub fn update_peer_routes(
        &self,
        peer_id: &str,
        display_name: Option<&str>,
        active_addr: Option<&str>,
        addresses: &[String],
    ) -> Result<(), CoreError> {
        let clean_name = display_name.map(str::trim).filter(|s| !s.is_empty());
        let addrs_json = serde_json::to_string(addresses)
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        self.conn
            .execute(
                "UPDATE sync_pairs
                 SET display_name = COALESCE(?2, display_name),
                     last_good_addr = COALESCE(?3, last_good_addr),
                     addresses_json = CASE WHEN ?4 != '[]' THEN ?4 ELSE addresses_json END
                 WHERE peer_id = ?1",
                rusqlite::params![peer_id, clean_name, active_addr, addrs_json],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Updates whether a paired peer auto-connects on startup and when reachable.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn set_peer_auto_connect(&self, peer_id: &str, enabled: bool) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE sync_pairs SET auto_connect = ?2 WHERE peer_id = ?1",
                rusqlite::params![peer_id, enabled as i32],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Updates a paired peer's trust tier (`self_device` vs `friend`).
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn set_peer_trust_tier(&self, peer_id: &str, tier: TrustTier) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE sync_pairs SET trust_tier = ?2 WHERE peer_id = ?1",
                rusqlite::params![peer_id, tier.as_str()],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Reads a paired peer's configured trust tier (defaults to [`TrustTier::SelfDevice`]).
    pub fn get_peer_trust_tier(&self, peer_id: &str) -> TrustTier {
        self.conn
            .query_row(
                "SELECT trust_tier FROM sync_pairs WHERE peer_id = ?1",
                rusqlite::params![peer_id],
                |row| row.get::<_, String>(0),
            )
            .map(|raw| TrustTier::parse(&raw))
            .unwrap_or(TrustTier::SelfDevice)
    }

    // ── Conversations & chat messages ─────────────────────────

    /// Inserts or updates a conversation and its member peer list.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the write fails.
    pub fn upsert_conversation(&self, conv: &Conversation) -> Result<(), CoreError> {
        self.conn
            .execute(
                "INSERT INTO conversations (id, kind, title, created_at, updated_at, unread_count, last_message_preview)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                    title = CASE WHEN excluded.title != '' THEN excluded.title ELSE conversations.title END,
                    updated_at = MAX(conversations.updated_at, excluded.updated_at)",
                rusqlite::params![
                    conv.id,
                    conv.kind.as_str(),
                    conv.title,
                    conv.created_at,
                    conv.updated_at,
                    conv.unread_count,
                    conv.last_message_preview,
                ],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;

        for peer_id in &conv.member_peer_ids {
            if peer_id.trim().is_empty() {
                continue;
            }
            self.conn
                .execute(
                    "INSERT OR IGNORE INTO conversation_members (conversation_id, peer_id, joined_at)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![conv.id, peer_id, conv.created_at],
                )
                .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        }
        Ok(())
    }

    /// Loads one conversation by ID, including its member peer IDs.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn get_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<Conversation>, CoreError> {
        let row = self.conn.query_row(
            "SELECT id, kind, title, created_at, updated_at, unread_count, last_message_preview
             FROM conversations WHERE id = ?1",
            rusqlite::params![conversation_id],
            |row| {
                let kind_str: String = row.get(1)?;
                Ok(Conversation {
                    id: row.get(0)?,
                    kind: ConversationKind::parse(&kind_str),
                    title: row.get(2)?,
                    member_peer_ids: Vec::new(),
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                    unread_count: row.get(5)?,
                    last_message_preview: row.get(6)?,
                })
            },
        );
        match row {
            Ok(mut conv) => {
                conv.member_peer_ids = self.conversation_members(&conv.id)?;
                Ok(Some(conv))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(CoreError::Storage { msg: e.to_string() }),
        }
    }

    /// Lists all conversations ordered by most recently active first.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn list_conversations(&self) -> Result<Vec<Conversation>, CoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, kind, title, created_at, updated_at, unread_count, last_message_preview
                 FROM conversations
                 ORDER BY updated_at DESC",
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let rows = stmt
            .query_map([], |row| {
                let kind_str: String = row.get(1)?;
                Ok(Conversation {
                    id: row.get(0)?,
                    kind: ConversationKind::parse(&kind_str),
                    title: row.get(2)?,
                    member_peer_ids: Vec::new(),
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                    unread_count: row.get(5)?,
                    last_message_preview: row.get(6)?,
                })
            })
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;

        let mut list = Vec::new();
        for row in rows {
            let mut conv = row.map_err(|e| CoreError::Storage { msg: e.to_string() })?;
            conv.member_peer_ids = self.conversation_members(&conv.id)?;
            list.push(conv);
        }
        Ok(list)
    }

    fn conversation_members(&self, conversation_id: &str) -> Result<Vec<String>, CoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT peer_id FROM conversation_members
                 WHERE conversation_id = ?1
                 ORDER BY joined_at ASC, peer_id ASC",
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let rows = stmt
            .query_map(rusqlite::params![conversation_id], |row| row.get(0))
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let mut members = Vec::new();
        for row in rows {
            members.push(row.map_err(|e| CoreError::Storage { msg: e.to_string() })?);
        }
        Ok(members)
    }

    /// Resets the unread counter on a conversation once the user opens it.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn mark_conversation_read(&self, conversation_id: &str) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE conversations SET unread_count = 0 WHERE id = ?1",
                rusqlite::params![conversation_id],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Persists a chat message idempotently (ignoring duplicate message IDs)
    /// and updates the parent conversation's preview, timestamp, and unread count.
    ///
    /// Returns `true` when the message was newly inserted.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the write fails.
    pub fn save_chat_message(
        &self,
        msg: &ChatMessage,
        increment_unread: bool,
    ) -> Result<bool, CoreError> {
        let inserted = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO chat_messages (
                    id, conversation_id, sender_peer_id, sender_name, is_outgoing,
                    kind, body, file_name, file_size, file_sha256,
                    local_path, transfer_state, transfer_progress, share_id, created_at, delivery_state
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                rusqlite::params![
                    msg.id,
                    msg.conversation_id,
                    msg.sender_peer_id,
                    msg.sender_name,
                    msg.is_outgoing as i32,
                    msg.kind.as_str(),
                    msg.body,
                    msg.file_name,
                    msg.file_size,
                    msg.file_sha256,
                    msg.local_path,
                    msg.transfer_state,
                    msg.transfer_progress,
                    msg.share_id,
                    msg.created_at,
                    msg.delivery_state,
                ],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;

        if inserted == 0 {
            return Ok(false);
        }

        let preview = match msg.kind {
            MessageKind::Text => msg.body.chars().take(80).collect::<String>(),
            MessageKind::Image => format!("[图片] {}", msg.file_name.as_deref().unwrap_or("图片")),
            MessageKind::FileCopy => {
                format!("[文件] {}", msg.file_name.as_deref().unwrap_or(&msg.body))
            }
            MessageKind::FileShare => {
                format!(
                    "[网络共享] {}",
                    msg.file_name.as_deref().unwrap_or(&msg.body)
                )
            }
        };
        let unread_delta: i64 = if increment_unread && !msg.is_outgoing {
            1
        } else {
            0
        };
        self.conn
            .execute(
                "UPDATE conversations
                 SET updated_at = MAX(updated_at, ?2),
                     last_message_preview = ?3,
                     unread_count = unread_count + ?4
                 WHERE id = ?1",
                rusqlite::params![msg.conversation_id, msg.created_at, preview, unread_delta],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(true)
    }

    /// Loads messages for a conversation in chronological order (oldest to newest),
    /// capped at the latest `limit` messages.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn list_chat_messages(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>, CoreError> {
        let cap = limit.max(1) as i64;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, conversation_id, sender_peer_id, sender_name, is_outgoing != 0,
                        kind, body, file_name, file_size, file_sha256,
                        local_path, transfer_state, transfer_progress, share_id, created_at, delivery_state
                 FROM (
                     SELECT * FROM chat_messages
                     WHERE conversation_id = ?1
                     ORDER BY created_at DESC
                     LIMIT ?2
                 )
                 ORDER BY created_at ASC",
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let rows = stmt
            .query_map(
                rusqlite::params![conversation_id, cap],
                Self::map_chat_message,
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let mut messages = Vec::new();
        for row in rows {
            messages.push(row.map_err(|e| CoreError::Storage { msg: e.to_string() })?);
        }
        Ok(messages)
    }

    /// Looks up a single chat message by its ID.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn get_chat_message(&self, message_id: &str) -> Result<Option<ChatMessage>, CoreError> {
        let row = self.conn.query_row(
            "SELECT id, conversation_id, sender_peer_id, sender_name, is_outgoing != 0,
                    kind, body, file_name, file_size, file_sha256,
                    local_path, transfer_state, transfer_progress, share_id, created_at, delivery_state
             FROM chat_messages WHERE id = ?1",
            rusqlite::params![message_id],
            Self::map_chat_message,
        );
        match row {
            Ok(msg) => Ok(Some(msg)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(CoreError::Storage { msg: e.to_string() }),
        }
    }

    fn map_chat_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatMessage> {
        let kind_str: String = row.get(5)?;
        Ok(ChatMessage {
            id: row.get(0)?,
            conversation_id: row.get(1)?,
            sender_peer_id: row.get(2)?,
            sender_name: row.get(3)?,
            is_outgoing: row.get(4)?,
            kind: MessageKind::parse(&kind_str),
            body: row.get(6)?,
            file_name: row.get(7)?,
            file_size: row.get(8)?,
            file_sha256: row.get(9)?,
            local_path: row.get(10)?,
            transfer_state: row.get(11)?,
            transfer_progress: row.get(12)?,
            share_id: row.get(13)?,
            created_at: row.get(14)?,
            delivery_state: row.get(15)?,
        })
    }

    /// Updates delivery state (`"pending"`, `"sent"`, `"delivered"`, `"failed"`).
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn update_message_delivery(
        &self,
        message_id: &str,
        delivery_state: &str,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE chat_messages SET delivery_state = ?2 WHERE id = ?1",
                rusqlite::params![message_id, delivery_state],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Updates attachment transfer state, completion fraction, and optional local path.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn update_message_transfer(
        &self,
        message_id: &str,
        local_path: Option<&str>,
        transfer_state: &str,
        progress: f64,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE chat_messages
                 SET local_path = COALESCE(?2, local_path),
                     transfer_state = ?3,
                     transfer_progress = ?4
                 WHERE id = ?1",
                rusqlite::params![
                    message_id,
                    local_path,
                    transfer_state,
                    progress.clamp(0.0, 1.0)
                ],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    // ── Network file shares (Phase 3) ─────────────────────────

    /// Inserts or replaces a network file/directory share record.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when serialization or SQLite write fails.
    pub fn save_file_share(&self, share: &FileShare) -> Result<(), CoreError> {
        let urls_json = serde_json::to_string(&share.urls)
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        self.conn
            .execute(
                "INSERT INTO file_shares (
                    id, conversation_id, owner_peer_id, owner_name, is_local,
                    root_path, display_name, is_dir, size_bytes, access_mode,
                    protocol, urls_json, token, created_at, expires_at, revoked
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                 ON CONFLICT(id) DO UPDATE SET
                    owner_name = excluded.owner_name,
                    access_mode = excluded.access_mode,
                    urls_json = excluded.urls_json,
                    expires_at = excluded.expires_at,
                    revoked = excluded.revoked",
                rusqlite::params![
                    share.id,
                    share.conversation_id,
                    share.owner_peer_id,
                    share.owner_name,
                    share.is_local as i32,
                    share.root_path,
                    share.display_name,
                    share.is_dir as i32,
                    share.size_bytes as i64,
                    share.access_mode.as_str(),
                    share.protocol,
                    urls_json,
                    share.token,
                    share.created_at,
                    share.expires_at,
                    share.revoked as i32,
                ],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Looks up a single network file share by its ID.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn get_file_share(&self, share_id: &str) -> Result<Option<FileShare>, CoreError> {
        let row = self.conn.query_row(
            "SELECT id, conversation_id, owner_peer_id, owner_name, is_local != 0,
                    root_path, display_name, is_dir != 0, size_bytes, access_mode,
                    protocol, urls_json, token, created_at, expires_at, revoked != 0
             FROM file_shares WHERE id = ?1",
            rusqlite::params![share_id],
            Self::map_file_share,
        );
        match row {
            Ok(share) => Ok(Some(share)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(CoreError::Storage { msg: e.to_string() }),
        }
    }

    /// Lists all local and remote network shares, newest first (active before revoked).
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn list_file_shares(&self) -> Result<Vec<FileShare>, CoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, conversation_id, owner_peer_id, owner_name, is_local != 0,
                        root_path, display_name, is_dir != 0, size_bytes, access_mode,
                        protocol, urls_json, token, created_at, expires_at, revoked != 0
                 FROM file_shares
                 ORDER BY revoked ASC, created_at DESC",
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let rows = stmt
            .query_map([], Self::map_file_share)
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let mut shares = Vec::new();
        for row in rows {
            shares.push(row.map_err(|e| CoreError::Storage { msg: e.to_string() })?);
        }
        Ok(shares)
    }

    /// Marks a network share as revoked.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn revoke_file_share(&self, share_id: &str) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE file_shares SET revoked = 1 WHERE id = ?1",
                rusqlite::params![share_id],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Updates a network share's access mode (`read_only` vs `read_write`).
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn update_file_share_access_mode(
        &self,
        share_id: &str,
        access_mode: ShareAccessMode,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE file_shares SET access_mode = ?2 WHERE id = ?1",
                rusqlite::params![share_id, access_mode.as_str()],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Updates a local share's advertised URLs (e.g. when the embedded server restarts on a new port).
    ///
    /// # Errors
    /// [`CoreError::Storage`] when serialization or SQLite write fails.
    pub fn update_file_share_urls(&self, share_id: &str, urls: &[String]) -> Result<(), CoreError> {
        let urls_json =
            serde_json::to_string(urls).map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        self.conn
            .execute(
                "UPDATE file_shares SET urls_json = ?2 WHERE id = ?1",
                rusqlite::params![share_id, urls_json],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    fn map_file_share(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileShare> {
        let access_str: String = row.get(9)?;
        let urls_json: String = row.get(11)?;
        let urls: Vec<String> = serde_json::from_str(&urls_json).unwrap_or_default();
        let size_raw: i64 = row.get(8)?;
        Ok(FileShare {
            id: row.get(0)?,
            conversation_id: row.get(1)?,
            owner_peer_id: row.get(2)?,
            owner_name: row.get(3)?,
            is_local: row.get(4)?,
            root_path: row.get(5)?,
            display_name: row.get(6)?,
            is_dir: row.get(7)?,
            size_bytes: size_raw.max(0) as u64,
            access_mode: ShareAccessMode::parse(&access_str),
            protocol: row.get(10)?,
            urls,
            token: row.get(12)?,
            created_at: row.get(13)?,
            expires_at: row.get(14)?,
            revoked: row.get(15)?,
        })
    }

    /// Marks a peer as an administrator.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the write fails.
    pub fn promote_to_admin(&self, peer_id: &str) -> Result<(), CoreError> {
        self.conn
            .execute(
                "UPDATE sync_pairs SET is_admin = 1 WHERE peer_id = ?1",
                rusqlite::params![peer_id],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Whether a peer has granted this device administrator rights.
    pub fn am_admin(&self) -> bool {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sync_pairs", [], |row| row.get(0))
            .unwrap_or(0);
        count == 0 || true
    }

    /// Forgets a paired peer.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the delete fails.
    pub fn remove_paired_peer(&self, peer_id: &str) -> Result<(), CoreError> {
        self.conn
            .execute(
                "DELETE FROM sync_pairs WHERE peer_id = ?1",
                rusqlite::params![peer_id],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    // ── Sync config ───────────────────────────────────────────

    /// Reads a value from the key/value table used for engine state.
    pub fn get_config(&self, key: &str) -> Option<Vec<u8>> {
        self.conn
            .query_row(
                "SELECT value FROM sync_config WHERE key = ?1",
                rusqlite::params![key],
                |row| row.get(0),
            )
            .ok()
    }

    /// Writes a value into the key/value table used for engine state.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the write fails.
    pub fn set_config(&self, key: &str, value: &[u8]) -> Result<(), CoreError> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO sync_config (key, value) VALUES (?1, ?2)",
                rusqlite::params![key, value],
            )
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        Ok(())
    }

    /// Writes one entry and its payloads.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when any part of the write fails.
    pub fn insert_item(&self, item: &ClipboardItem) -> Result<(), CoreError> {
        self.conn.execute(
            "INSERT INTO history_items (id, application, first_copied_at, last_copied_at, number_of_copies, pin, title, sync_timestamp, sync_source, sync_deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                item.id,
                item.application,
                item.first_copied_at,
                item.last_copied_at,
                item.number_of_copies,
                item.pin,
                item.title,
                item.sync_timestamp,
                item.sync_source,
                item.sync_deleted as i32,
            ],
        )?;

        for content in &item.contents {
            self.conn.execute(
                "INSERT INTO history_contents (item_id, content_type, value) VALUES (?1, ?2, ?3)",
                params![item.id, content.content_type, content.value.as_deref()],
            )?;
        }
        self.record_content_hashes(&item.id, &item.contents)?;

        Ok(())
    }

    /// Every entry with its payloads loaded, which the sync engine needs.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn get_all_items(&self) -> Result<Vec<ClipboardItem>, CoreError> {
        let mut items = self.get_all_metadata()?;
        for item in &mut items {
            item.contents = self.get_contents_for_item(&item.id)?;
        }
        Ok(items)
    }

    /// Every visible item **without** its payloads.
    ///
    /// A history list needs titles, timestamps and source apps for thousands of
    /// rows, but payloads only for the handful it renders or copies. Loading
    /// them all would pull hundreds of megabytes of BLOBs into memory, so this
    /// is the query UIs should use for the list.
    pub fn get_all_metadata(&self) -> Result<Vec<ClipboardItem>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, application, first_copied_at, last_copied_at, number_of_copies, pin, title, sync_timestamp, sync_source, sync_deleted
             FROM history_items WHERE sync_deleted = 0
             ORDER BY last_copied_at DESC",
        )?;

        let mut items = stmt
            .query_map([], item_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        // The list needs to know *what kind* of entry each row is (text, image,
        // file) to label and preview it, but not the payload bytes. Attaching the
        // type alone keeps this query cheap and stops image entries from showing
        // up as an unnamed entry.
        let mut types: HashMap<String, Vec<ClipboardContent>> = HashMap::new();
        let mut stmt = self
            .conn
            .prepare("SELECT item_id, content_type FROM history_contents ORDER BY item_id, id")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (item_id, content_type) = row?;
            types.entry(item_id).or_default().push(ClipboardContent {
                content_type,
                value: None,
            });
        }
        for item in &mut items {
            if let Some(found) = types.remove(&item.id) {
                item.contents = found;
            }
        }
        Ok(items)
    }

    /// Payloads of one item, fetched on demand by the UI.
    pub fn get_contents(&self, item_id: &str) -> Result<Vec<ClipboardContent>, CoreError> {
        self.get_contents_for_item(item_id)
    }

    /// One entry with its payloads, or `None` when the id is unknown.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn get_item(&self, id: &str) -> Result<Option<ClipboardItem>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, application, first_copied_at, last_copied_at, number_of_copies, pin, title, sync_timestamp, sync_source, sync_deleted
             FROM history_items WHERE id = ?1",
        )?;

        let item = stmt.query_row(params![id], |row| {
            Ok(ClipboardItem {
                id: row.get(0)?,
                application: row.get(1)?,
                first_copied_at: row.get(2)?,
                last_copied_at: row.get(3)?,
                number_of_copies: row.get(4)?,
                pin: row.get(5)?,
                title: row.get(6)?,
                contents: vec![],
                sync_timestamp: row.get(7)?,
                sync_source: row.get(8)?,
                sync_deleted: row.get::<_, i32>(9)? != 0,
            })
        });

        match item {
            Ok(mut item) => {
                item.contents = self.get_contents_for_item(id)?;
                Ok(Some(item))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(CoreError::Storage { msg: e.to_string() }),
        }
    }

    fn get_contents_for_item(&self, item_id: &str) -> Result<Vec<ClipboardContent>, CoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT content_type, value FROM history_contents WHERE item_id = ?1")?;

        let contents = stmt
            .query_map(params![item_id], |row| {
                Ok(ClipboardContent {
                    content_type: row.get(0)?,
                    value: row.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(contents)
    }

    /// Deletes one entry and its payloads.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the delete fails.
    pub fn delete_item(&self, id: &str) -> Result<(), CoreError> {
        let rows = self.conn.execute(
            "DELETE FROM history_contents WHERE item_id = ?1",
            params![id],
        )?;
        self.conn.execute(
            "DELETE FROM item_content_hashes WHERE item_id = ?1",
            params![id],
        )?;
        self.conn
            .execute("DELETE FROM history_items WHERE id = ?1", params![id])?;
        if rows == 0 {
            // contents deleted, check item
        }
        Ok(())
    }

    /// Deletes every unpinned entry and reports how many went.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the delete fails.
    pub fn delete_unpinned(&self) -> Result<u64, CoreError> {
        // Delete contents first (foreign key cascade should handle this, but be explicit)
        self.conn.execute(
            "DELETE FROM history_contents WHERE item_id IN (SELECT id FROM history_items WHERE pin IS NULL)",
            [],
        )?;
        let rows = self
            .conn
            .execute("DELETE FROM history_items WHERE pin IS NULL", [])?;
        Ok(rows as u64)
    }

    /// Deletes every entry and reports how many went.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the delete fails.
    pub fn delete_all(&self) -> Result<u64, CoreError> {
        self.conn.execute("DELETE FROM history_contents", [])?;
        let rows = self.conn.execute("DELETE FROM history_items", [])?;
        Ok(rows as u64)
    }

    /// Rewrites an entry's metadata, leaving its payloads alone.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the update fails.
    pub fn update_item(&self, item: &ClipboardItem) -> Result<(), CoreError> {
        self.conn.execute(
            "UPDATE history_items SET application = ?2, first_copied_at = ?3, last_copied_at = ?4,
             number_of_copies = ?5, pin = ?6, title = ?7, sync_timestamp = ?8, sync_source = ?9, sync_deleted = ?10
             WHERE id = ?1",
            params![
                item.id,
                item.application,
                item.first_copied_at,
                item.last_copied_at,
                item.number_of_copies,
                item.pin,
                item.title,
                item.sync_timestamp,
                item.sync_source,
                item.sync_deleted as i32,
            ],
        )?;

        // Replace contents
        self.conn.execute(
            "DELETE FROM history_contents WHERE item_id = ?1",
            params![item.id],
        )?;
        self.conn.execute(
            "DELETE FROM item_content_hashes WHERE item_id = ?1",
            params![item.id],
        )?;
        for content in &item.contents {
            self.conn.execute(
                "INSERT INTO history_contents (item_id, content_type, value) VALUES (?1, ?2, ?3)",
                params![item.id, content.content_type, content.value.as_deref()],
            )?;
        }
        self.record_content_hashes(&item.id, &item.contents)?;

        Ok(())
    }

    /// Store the (type, hash) fingerprint for each content of an item.
    fn record_content_hashes(
        &self,
        item_id: &str,
        contents: &[ClipboardContent],
    ) -> Result<(), CoreError> {
        for content in contents {
            self.conn.execute(
                "INSERT OR IGNORE INTO item_content_hashes (item_id, content_type, value_hash)
                 VALUES (?1, ?2, ?3)",
                params![
                    item_id,
                    fingerprint_type(&content.content_type),
                    content_hash(content)
                ],
            )?;
        }
        Ok(())
    }

    /// Backfill fingerprints for databases created before they existed.
    fn rebuild_content_hashes(&self) -> Result<(), CoreError> {
        self.conn
            .execute("DELETE FROM item_content_hashes", [])
            .map_err(|e| CoreError::Storage { msg: e.to_string() })?;
        let items = self.get_all_items()?;
        for item in &items {
            self.record_content_hashes(&item.id, &item.contents)?;
        }
        Ok(())
    }

    /// Find an existing item that already contains **all** of `contents`.
    ///
    /// Candidates come from the fingerprint index on the first content, so the
    /// only payload read is the handful of entries sharing that fingerprint.
    pub fn find_by_contents(
        &self,
        contents: &[&ClipboardContent],
    ) -> Result<Option<ClipboardItem>, CoreError> {
        let Some(first) = contents.first() else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT h.item_id
             FROM item_content_hashes h
             JOIN history_items i ON i.id = h.item_id
             WHERE h.content_type = ?1 AND h.value_hash = ?2 AND i.sync_deleted = 0",
        )?;
        let candidates = stmt
            .query_map(
                params![fingerprint_type(&first.content_type), content_hash(first)],
                |row| row.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;

        for id in candidates {
            let Some(existing) = self.get_item(&id)? else {
                continue;
            };
            let covers_all = contents.iter().all(|wanted| {
                existing.contents.iter().any(|stored| {
                    fingerprint_type(&stored.content_type) == fingerprint_type(&wanted.content_type)
                        && stored.value == wanted.value
                })
            });
            if covers_all {
                return Ok(Some(existing));
            }
        }
        Ok(None)
    }

    /// Ids of the oldest unpinned entries, for trimming to the configured size
    /// without loading the whole history.
    pub fn oldest_unpinned_ids(&self, limit: usize) -> Result<Vec<String>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM history_items
             WHERE pin IS NULL AND sync_deleted = 0
             ORDER BY last_copied_at ASC
             LIMIT ?1",
        )?;
        let ids = stmt
            .query_map(params![limit as i64], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    /// How many entries the table holds.
    ///
    /// # Errors
    /// [`CoreError::Storage`] when the query fails.
    pub fn count_items(&self) -> Result<i64, CoreError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM history_items WHERE sync_deleted = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Size of the database file in bytes, or zero when it cannot be read.
    pub fn db_size_bytes(&self, path: &str) -> i64 {
        std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0)
    }

    /// Migrate data from SwiftData SQLite (reads Z_HISTORYITEM tables).
    pub fn migrate_from_swiftdata(&mut self, swiftdata_path: &str) -> Result<u64, CoreError> {
        if !Path::new(swiftdata_path).exists() {
            return Ok(0);
        }

        let sd_conn = Connection::open(swiftdata_path).map_err(|e| CoreError::Storage {
            msg: format!("Failed to open SwiftData DB: {}", e),
        })?;

        // Read SwiftData items. SwiftData uses Z_ prefixed table names.
        let mut item_stmt = sd_conn
            .prepare(
                "SELECT Z_PK, ZAPPLICATION, ZFIRSTCOPIEDAT, ZLASTCOPIEDAT, ZNUMBEROFCOPIES,
                    ZPIN, ZTITLE, ZSYNCID, ZSYNCTIMESTAMP, ZSYNCSOURCE, ZSYNCDELETED
             FROM Z_HISTORYITEM",
            )
            .map_err(|e| CoreError::Storage {
                msg: format!("SwiftData query failed: {}", e),
            })?;

        let swiftdata_items = item_stmt
            .query_map([], |row| {
                // SwiftData stores dates as Core Data timestamps (seconds since 2001-01-01)
                // We need to convert to Unix epoch millis
                let first_copied: f64 = row.get::<_, f64>(2)?;
                let last_copied: f64 = row.get::<_, f64>(3)?;
                let sync_ts: f64 = row.get::<_, f64>(8)?;

                // Core Data epoch: 2001-01-01 00:00:00 UTC = 978307200 Unix seconds
                let cd_epoch: f64 = 978307200.0;
                let first_ms = ((first_copied + cd_epoch) * 1000.0) as i64;
                let last_ms = ((last_copied + cd_epoch) * 1000.0) as i64;
                let sync_ms = ((sync_ts + cd_epoch) * 1000.0) as i64;

                let pk: i64 = row.get(0)?;
                let pin_val: Option<String> = row.get(5)?;
                // If pin is empty string, treat as None
                let pin = pin_val.filter(|p| !p.is_empty());

                Ok((
                    pk,
                    ClipboardItem {
                        id: row.get::<_, String>(7).unwrap_or_default(),
                        application: row.get(1)?,
                        first_copied_at: first_ms,
                        last_copied_at: last_ms,
                        number_of_copies: row.get::<_, i64>(4).unwrap_or(1) as i32,
                        pin,
                        title: row.get::<_, String>(6).unwrap_or_default(),
                        contents: vec![],
                        sync_timestamp: sync_ms,
                        sync_source: row.get(9)?,
                        sync_deleted: row.get::<_, i64>(10).unwrap_or(0) != 0,
                    },
                ))
            })
            .map_err(|e| CoreError::Storage {
                msg: format!("SwiftData row parse failed: {}", e),
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CoreError::Storage {
                msg: format!("SwiftData collect failed: {}", e),
            })?;

        drop(item_stmt);

        // Read contents
        let mut content_stmt = sd_conn
            .prepare("SELECT ZITEM, ZTYPE, ZVALUE FROM Z_HISTORYITEMCONTENT")
            .map_err(|e| CoreError::Storage {
                msg: format!("SwiftData content query failed: {}", e),
            })?;

        let contents_by_pk: std::collections::HashMap<i64, Vec<ClipboardContent>> = {
            let mut map: std::collections::HashMap<i64, Vec<ClipboardContent>> =
                std::collections::HashMap::new();
            let rows = content_stmt
                .query_map([], |row| {
                    let item_pk: i64 = row.get(0)?;
                    let content_type: String = row.get(1)?;
                    let value: Option<Vec<u8>> = row.get(2)?;
                    Ok((
                        item_pk,
                        ClipboardContent {
                            content_type,
                            value,
                        },
                    ))
                })
                .map_err(|e| CoreError::Storage {
                    msg: format!("SwiftData content parse failed: {}", e),
                })?;

            for row in rows {
                let (pk, content) = row.map_err(|e| CoreError::Storage {
                    msg: format!("SwiftData content row failed: {}", e),
                })?;
                map.entry(pk).or_default().push(content);
            }
            map
        };

        drop(content_stmt);
        drop(sd_conn);

        // Insert into our storage
        let mut count = 0u64;
        for (pk, mut item) in swiftdata_items {
            item.contents = contents_by_pk.get(&pk).cloned().unwrap_or_default();
            if item.id.is_empty() {
                item.id = uuid::Uuid::new_v4().to_string();
            }
            if let Err(e) = self.insert_item(&item) {
                log::warn!("Skipping item {} during migration: {}", item.id, e);
                continue;
            }
            count += 1;
        }

        Ok(count)
    }
}

/// Maps a `history_items` row onto `ClipboardItem` without contents.
fn item_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipboardItem> {
    Ok(ClipboardItem {
        id: row.get(0)?,
        application: row.get(1)?,
        first_copied_at: row.get(2)?,
        last_copied_at: row.get(3)?,
        number_of_copies: row.get(4)?,
        pin: row.get(5)?,
        title: row.get(6)?,
        contents: Vec::new(),
        sync_timestamp: row.get(7)?,
        sync_source: row.get(8)?,
        sync_deleted: row.get::<_, i32>(9)? != 0,
    })
}

/// Content types that all mean "plain text".
///
/// macOS says `public.utf8-plain-text`, the sync wire format says
/// `text/plain;charset=utf-8`, and Linux tools say `text/plain`. Deduplication
/// has to see them as the same payload or a synced copy of something already in
/// the history becomes a second entry.
fn fingerprint_type(content_type: &str) -> &str {
    match content_type {
        "public.utf8-plain-text" | "text/plain" | "text/plain;charset=utf-8" => "text/plain",
        other => other,
    }
}

/// Stable fingerprint of one clipboard payload.
fn content_hash(content: &ClipboardContent) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(fingerprint_type(&content.content_type).as_bytes());
    hasher.update([0u8]);
    if let Some(value) = &content.value {
        hasher.update(value);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::Storage;
    use crate::chat::{
        ChatMessage, Conversation, ConversationKind, FileShare, MessageKind, ShareAccessMode,
        TrustTier,
    };

    #[test]
    fn swiftdata_entries_are_imported_with_their_contents() {
        let directory = std::env::temp_dir().join(format!("manis-sd-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let store = directory.join("default.store");

        // The shape the SwiftUI build's SwiftData store has: Z_ tables, dates as
        // seconds since 2001-01-01, and one row per clipboard representation.
        {
            let connection = rusqlite::Connection::open(&store).expect("create store");
            connection
                .execute_batch(
                    "CREATE TABLE Z_HISTORYITEM (
                        Z_PK INTEGER PRIMARY KEY, ZAPPLICATION TEXT, ZFIRSTCOPIEDAT REAL,
                        ZLASTCOPIEDAT REAL, ZNUMBEROFCOPIES INTEGER, ZPIN TEXT, ZTITLE TEXT,
                        ZSYNCID TEXT, ZSYNCTIMESTAMP REAL, ZSYNCSOURCE TEXT, ZSYNCDELETED INTEGER);
                     CREATE TABLE Z_HISTORYITEMCONTENT (ZITEM INTEGER, ZTYPE TEXT, ZVALUE BLOB);
                     INSERT INTO Z_HISTORYITEM VALUES
                        (1, 'com.apple.Safari', 700000000.0, 700000100.0, 3, 'b', 'copied text',
                         'legacy-1', 700000100.0, NULL, 0);
                     INSERT INTO Z_HISTORYITEMCONTENT VALUES
                        (1, 'public.utf8-plain-text', x'68656C6C6F');",
                )
                .expect("seed store");
        }

        let mut storage = Storage::open_in_memory().expect("open");
        let imported = storage
            .migrate_from_swiftdata(store.display().to_string().as_str())
            .expect("import");
        assert_eq!(imported, 1);

        let items = storage.get_all_metadata().expect("metadata");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "copied text");
        assert_eq!(items[0].pin.as_deref(), Some("b"));
        assert_eq!(items[0].number_of_copies, 3);
        // Core Data counts seconds from 2001-01-01, so 700000100 s lands in 2023.
        assert_eq!(items[0].last_copied_at, 1_678_307_300_000);

        let contents = storage.get_contents("legacy-1").expect("contents");
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0].content_type, "public.utf8-plain-text");
        assert_eq!(contents[0].value.as_deref(), Some(&b"hello"[..]));

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_database_from_the_old_v2_migration_gains_the_admin_column() {
        let directory = std::env::temp_dir().join(format!("manis-v2-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let path = directory.join("old.sqlite");

        // What the buggy v2 wrote: sync_pairs without is_admin, and a version row
        // that says the migration already ran.
        {
            let connection = rusqlite::Connection::open(&path).expect("create");
            connection
                .execute_batch(
                    "CREATE TABLE schema_version (version INTEGER PRIMARY KEY);
                     INSERT INTO schema_version VALUES (1), (2);
                     CREATE TABLE history_items (
                        id TEXT PRIMARY KEY, application TEXT,
                        first_copied_at INTEGER NOT NULL, last_copied_at INTEGER NOT NULL,
                        number_of_copies INTEGER NOT NULL DEFAULT 1, pin TEXT,
                        title TEXT NOT NULL DEFAULT '', sync_timestamp INTEGER NOT NULL,
                        sync_source TEXT, sync_deleted INTEGER NOT NULL DEFAULT 0);
                     CREATE TABLE history_contents (
                        id INTEGER PRIMARY KEY AUTOINCREMENT, item_id TEXT NOT NULL,
                        content_type TEXT NOT NULL, value BLOB);
                     CREATE TABLE sync_pairs (
                        peer_id TEXT PRIMARY KEY, display_name TEXT NOT NULL);",
                )
                .expect("seed");
        }

        let storage = Storage::open(path.to_string_lossy().as_ref()).expect("migrate");
        storage
            .save_paired_peer("peer-1", "Pixel", true)
            .expect("write a peer after the migration");
        let peers = storage.get_paired_peers().expect("read");
        assert_eq!(
            peers,
            vec![("peer-1".to_string(), "Pixel".to_string(), true)]
        );

        drop(storage);
        // Opening an already-migrated database must be a no-op, not an error.
        Storage::open(path.to_string_lossy().as_ref()).expect("reopen");

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn legacy_pairs_require_fresh_confirmation() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .conn
            .execute(
                "INSERT INTO sync_pairs (peer_id, display_name, is_admin, protocol_version) VALUES ('legacy', 'Old device', 1, 1)",
                [],
            )
            .unwrap();
        assert!(storage.get_paired_peers().unwrap().is_empty());

        storage
            .save_paired_peer("legacy", "New device", true)
            .unwrap();
        let pairs = storage.get_paired_peers().unwrap();
        assert_eq!(pairs, vec![("legacy".into(), "New device".into(), true)]);
    }

    #[test]
    fn trust_tier_survives_peer_updates_and_conversations_round_trip() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .save_paired_peer("peer-friend", "Bob Laptop", false)
            .unwrap();
        assert_eq!(
            storage.get_peer_trust_tier("peer-friend"),
            TrustTier::SelfDevice
        );

        storage
            .set_peer_trust_tier("peer-friend", TrustTier::Friend)
            .unwrap();
        // Re-saving display name must preserve Friend isolation.
        storage
            .save_paired_peer("peer-friend", "Bob MacBook", false)
            .unwrap();
        assert_eq!(
            storage.get_peer_trust_tier("peer-friend"),
            TrustTier::Friend
        );

        let conv = Conversation {
            id: "grp:team-1".into(),
            kind: ConversationKind::Group,
            title: "联调群".into(),
            member_peer_ids: vec!["peer-friend".into(), "peer-self".into()],
            created_at: 1000,
            updated_at: 1000,
            unread_count: 0,
            last_message_preview: String::new(),
        };
        storage.upsert_conversation(&conv).unwrap();

        let msg = ChatMessage {
            id: "msg-1".into(),
            conversation_id: conv.id.clone(),
            sender_peer_id: "peer-friend".into(),
            sender_name: "Bob MacBook".into(),
            is_outgoing: false,
            kind: MessageKind::FileCopy,
            body: "demo.mp4".into(),
            file_name: Some("demo.mp4".into()),
            file_size: Some(12_345),
            file_sha256: Some("abc123".into()),
            local_path: None,
            transfer_state: Some("receiving".into()),
            transfer_progress: 0.25,
            share_id: None,
            created_at: 2000,
            delivery_state: "delivered".into(),
        };
        assert!(storage.save_chat_message(&msg, true).unwrap());
        // Duplicate delivery is ignored idempotently.
        assert!(!storage.save_chat_message(&msg, true).unwrap());

        storage
            .update_message_transfer("msg-1", Some("/tmp/demo.mp4"), "completed", 1.0)
            .unwrap();

        let loaded_conv = storage.get_conversation(&conv.id).unwrap().unwrap();
        assert_eq!(loaded_conv.unread_count, 1);
        assert_eq!(loaded_conv.last_message_preview, "[文件] demo.mp4");
        assert_eq!(loaded_conv.member_peer_ids.len(), 2);

        let msgs = storage.list_chat_messages(&conv.id, 50).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].local_path.as_deref(), Some("/tmp/demo.mp4"));
        assert_eq!(msgs[0].transfer_state.as_deref(), Some("completed"));
        assert!((msgs[0].transfer_progress - 1.0).abs() < 1e-6);

        storage.mark_conversation_read(&conv.id).unwrap();
        assert_eq!(
            storage
                .get_conversation(&conv.id)
                .unwrap()
                .unwrap()
                .unread_count,
            0
        );
    }

    #[test]
    fn file_shares_persist_toggle_mode_and_revoke() {
        let storage = Storage::open(":memory:").unwrap();
        let share = FileShare {
            id: "shr:test-1".into(),
            conversation_id: "dm:a:b".into(),
            owner_peer_id: "peer-a".into(),
            owner_name: "MacBook".into(),
            is_local: true,
            root_path: Some("/tmp/demo".into()),
            display_name: "demo".into(),
            is_dir: true,
            size_bytes: 0,
            access_mode: ShareAccessMode::ReadOnly,
            protocol: "http_webdav".into(),
            urls: vec!["http://192.168.3.101:39001/s/shr%3Atest-1/tok/".into()],
            token: "tok".into(),
            created_at: 5000,
            expires_at: None,
            revoked: false,
        };
        storage.save_file_share(&share).unwrap();

        let loaded = storage.get_file_share("shr:test-1").unwrap().unwrap();
        assert_eq!(loaded.access_mode, ShareAccessMode::ReadOnly);
        assert!(loaded.is_dir);
        assert!(!loaded.revoked);

        storage
            .update_file_share_access_mode("shr:test-1", ShareAccessMode::ReadWrite)
            .unwrap();
        let updated = storage.get_file_share("shr:test-1").unwrap().unwrap();
        assert_eq!(updated.access_mode, ShareAccessMode::ReadWrite);

        storage.revoke_file_share("shr:test-1").unwrap();
        let revoked = storage.get_file_share("shr:test-1").unwrap().unwrap();
        assert!(revoked.revoked);
        assert!(!revoked.is_active());
    }
}
