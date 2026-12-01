//! Headless P2P E2E probe exercising `HistoryManager` + `SyncEngine` across
//! two real machines (e.g. macOS <-> Omarchy2) using isolated `/tmp` databases.
//!
//! Usage:
//!   # On receiver (Omarchy2):
//!   MANIS_POCKET_SYNC_PORT=39774 cargo run -p manis-pocket-core --example p2p_chat_probe -- \
//!     listen --db /tmp/manis-e2e/rx.db --name Omarchy2 --expect-file payload-26m.bin
//!
//!   # On sender (Mac):
//!   MANIS_POCKET_SYNC_PORT=39775 cargo run -p manis-pocket-core --example p2p_chat_probe -- \
//!     send --db /tmp/manis-e2e/tx.db --name MacBook \
//!     --dial /ip4/192.168.3.12/tcp/39774 --peer <RECEIVER_PEER_ID> --file /tmp/manis-e2e/payload-26m.bin

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use manis_pocket_core::chat::{ChatSyncEvent, TrustTier};
use manis_pocket_core::history::HistoryManager;
use manis_pocket_core::model::{ClipboardContent, ClipboardItem};
use manis_pocket_core::platform::ClipboardObserver;

struct ProbeObserver {
    history: Arc<HistoryManager>,
    auto_accept_pairing: bool,
    connected_peers: Arc<Mutex<Vec<String>>>,
    clipboard_events: Arc<AtomicUsize>,
    listening_addr: Arc<Mutex<Option<String>>>,
    paired_ok: Arc<AtomicBool>,
}

impl std::fmt::Debug for ProbeObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeObserver")
    }
}

impl ClipboardObserver for ProbeObserver {
    fn on_item_received(&self, item: ClipboardItem) {
        self.clipboard_events.fetch_add(1, Ordering::SeqCst);
        println!("EVENT item_received title={}", item.title);
    }

    fn on_item_deleted(&self, item_id: String) {
        println!("EVENT item_deleted id={item_id}");
    }

    fn on_item_updated(&self, item: ClipboardItem) {
        println!("EVENT item_updated id={}", item.id);
    }

    fn on_peer_discovered(
        &self,
        peer_id: String,
        display_name: String,
        _addresses: Vec<String>,
        is_connected: bool,
    ) {
        if is_connected
            && let Ok(mut list) = self.connected_peers.lock()
            && !list.iter().any(|p| p == &peer_id)
        {
            list.push(peer_id.clone());
        }
        println!(
            "EVENT peer_discovered peer={peer_id} name={display_name} connected={is_connected}"
        );
    }

    fn on_peer_lost(&self, peer_id: String) {
        println!("EVENT peer_lost peer={peer_id}");
    }

    fn on_pairing_request(&self, peer_id: String, display_name: String, pin: String) {
        println!("EVENT pairing_request peer={peer_id} name={display_name} pin={pin}");
        if self.auto_accept_pairing {
            self.history.sync_accept_pairing(peer_id, pin);
        }
    }

    fn on_pairing_complete(&self, peer_id: String, success: bool) {
        println!("EVENT pairing_complete peer={peer_id} success={success}");
        if success {
            self.history
                .save_paired_peer(peer_id.clone(), peer_id, false);
            self.paired_ok.store(true, Ordering::SeqCst);
        }
    }

    fn on_error(&self, code: i32, message: String) {
        eprintln!("EVENT sync_error code={code} msg={message}");
    }

    fn on_listening(&self, address: String) {
        if let Ok(mut slot) = self.listening_addr.lock()
            && slot.is_none()
        {
            *slot = Some(address.clone());
        }
        println!("LISTEN {address}");
    }

    fn on_file_chunk(
        &self,
        _request_id: String,
        _file_name: String,
        _file_size: i64,
        _chunk_index: i32,
        _total_chunks: i32,
        _data: Vec<u8>,
    ) {
    }

    fn on_file_download_complete(&self, _request_id: String, _file_path: String, _success: bool) {}
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("");
    let db_path = arg_value(&args, "--db").expect("missing --db <path>");
    let name = arg_value(&args, "--name").unwrap_or_else(|| "Probe".into());
    let timeout_secs: u64 = arg_value(&args, "--timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(45);

    if let Some(parent) = PathBuf::from(&db_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let history = Arc::new(HistoryManager::new(db_path).expect("open history db"));
    let connected_peers = Arc::new(Mutex::new(Vec::new()));
    let clipboard_events = Arc::new(AtomicUsize::new(0));
    let listening_addr = Arc::new(Mutex::new(None));
    let paired_ok = Arc::new(AtomicBool::new(false));
    let chat_ticks = Arc::new(AtomicUsize::new(0));

    {
        let ticks = chat_ticks.clone();
        history.set_chat_listener(Arc::new(move |ev| {
            ticks.fetch_add(1, Ordering::SeqCst);
            match ev {
                ChatSyncEvent::MessageReceived {
                    conversation_id,
                    message_id,
                } => println!("CHAT message_received conv={conversation_id} msg={message_id}"),
                ChatSyncEvent::GroupSynced { conversation_id } => {
                    println!("CHAT group_synced conv={conversation_id}");
                }
                ChatSyncEvent::DeliveryUpdated {
                    message_id,
                    delivered,
                } => println!("CHAT delivery_updated msg={message_id} delivered={delivered}"),
                ChatSyncEvent::TransferUpdated { message_id } => {
                    println!("CHAT transfer_updated msg={message_id}");
                }
            }
        }));
    }

    let observer = Arc::new(ProbeObserver {
        history: history.clone(),
        auto_accept_pairing: true,
        connected_peers: connected_peers.clone(),
        clipboard_events: clipboard_events.clone(),
        listening_addr: listening_addr.clone(),
        paired_ok: paired_ok.clone(),
    });

    history
        .start_sync(name.clone(), format!("probe-{name}"), observer)
        .expect("start sync");

    let local_peer = history.local_peer_id().expect("local peer id");
    println!("PEER_ID {local_peer}");
    let _ = std::io::Write::flush(&mut std::io::stdout());

    match mode {
        "listen" => run_listen(
            &history,
            &args,
            &clipboard_events,
            Duration::from_secs(timeout_secs),
        ),
        "send" => run_send(
            &history,
            &name,
            &args,
            &connected_peers,
            &paired_ok,
            Duration::from_secs(timeout_secs),
        ),
        _ => {
            eprintln!("Usage: p2p_chat_probe <listen|send> --db <path> ...");
            std::process::exit(2);
        }
    }
}

fn run_listen(
    history: &Arc<HistoryManager>,
    args: &[String],
    clipboard_events: &Arc<AtomicUsize>,
    timeout: Duration,
) {
    let expect_file = arg_value(args, "--expect-file").unwrap_or_else(|| "payload-26m.bin".into());
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(convs) = history.list_conversations() {
            for conv in &convs {
                if let Ok(msgs) = history.list_chat_messages(&conv.id, 50) {
                    let has_text = msgs
                        .iter()
                        .any(|m| !m.is_outgoing && m.body.contains("MacBook"));
                    let completed_file = msgs.iter().find(|m| {
                        !m.is_outgoing
                            && m.file_name.as_deref() == Some(expect_file.as_str())
                            && m.transfer_state.as_deref() == Some("completed")
                    });
                    if has_text && let Some(file_msg) = completed_file {
                        let clips = clipboard_events.load(Ordering::SeqCst);
                        println!(
                            "RESULT_OK conv={} title={} text_and_file=ok local_path={} size={} sha256={} clipboard_leaks={clips}",
                            conv.id,
                            conv.title,
                            file_msg.local_path.as_deref().unwrap_or(""),
                            file_msg.file_size.unwrap_or(0),
                            file_msg.file_sha256.as_deref().unwrap_or(""),
                        );
                        let _ = history.stop_sync();
                        return;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("LISTEN_TIMEOUT waiting for text + file {expect_file}");
    let _ = history.stop_sync();
    std::process::exit(1);
}

fn run_send(
    history: &Arc<HistoryManager>,
    name: &str,
    args: &[String],
    connected_peers: &Arc<Mutex<Vec<String>>>,
    paired_ok: &Arc<AtomicBool>,
    timeout: Duration,
) {
    let dial = arg_value(args, "--dial").expect("missing --dial <multiaddr>");
    let remote_peer = arg_value(args, "--peer").expect("missing --peer <peer_id>");
    let file_path = PathBuf::from(arg_value(args, "--file").expect("missing --file <path>"));

    history.sync_add_peer_address(dial);

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if connected_peers
            .lock()
            .map(|l| l.iter().any(|p| p == &remote_peer))
            .unwrap_or(false)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        connected_peers
            .lock()
            .map(|l| l.iter().any(|p| p == &remote_peer))
            .unwrap_or(false),
        "failed to connect to {remote_peer}"
    );

    // Let gossipsub finish exchanging topic subscriptions on the freshly opened link.
    std::thread::sleep(Duration::from_millis(800));

    // Run real live pairing handshake across the LAN!
    history.sync_request_pairing(remote_peer.clone());
    let pair_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < pair_deadline && !paired_ok.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        paired_ok.load(Ordering::SeqCst),
        "pairing handshake did not complete"
    );

    // Switch remote peer to Friend tier -> clipboard sync MUST be isolated!
    history
        .set_peer_trust_tier(&remote_peer, TrustTier::Friend)
        .expect("set friend tier");

    // Attempt to broadcast a local clipboard item (must NOT reach Friend!).
    let secret = ClipboardItem {
        id: uuid::Uuid::new_v4().to_string(),
        application: None,
        first_copied_at: chrono::Utc::now().timestamp_millis(),
        last_copied_at: chrono::Utc::now().timestamp_millis(),
        number_of_copies: 1,
        pin: None,
        title: "SECRET_CLIPBOARD_MUST_NOT_LEAK".into(),
        contents: vec![ClipboardContent {
            content_type: "public.utf8-plain-text".into(),
            value: Some(b"SECRET_CLIPBOARD_MUST_NOT_LEAK".to_vec()),
        }],
        sync_timestamp: chrono::Utc::now().timestamp_millis(),
        sync_source: None,
        sync_deleted: false,
    };
    history.sync_broadcast_item(secret);

    // Create a group conversation and send text + 26 MiB file copy.
    let group = history
        .create_group_conversation("Mac-Omarchy2 联调群", vec![remote_peer])
        .expect("create group");
    let text_msg = history
        .send_chat_text(&group.id, name, "你好 Omarchy2，来自 MacBook 的 P2P 消息！")
        .expect("send text");
    let file_msg = history
        .send_chat_file(&group.id, name, &file_path)
        .expect("send file");
    println!(
        "SENT group={} text_id={} file_id={} size={} sha256={}",
        group.id,
        text_msg.id,
        file_msg.id,
        file_msg.file_size.unwrap_or(0),
        file_msg.file_sha256.as_deref().unwrap_or("")
    );

    let xfer_deadline = Instant::now() + timeout;
    while Instant::now() < xfer_deadline {
        if let Ok(msgs) = history.list_chat_messages(&group.id, 50) {
            let text_delivered = msgs
                .iter()
                .any(|m| m.id == text_msg.id && m.delivery_state == "delivered");
            let file_done = msgs
                .iter()
                .any(|m| m.id == file_msg.id && m.transfer_state.as_deref() == Some("completed"));
            if text_delivered && file_done {
                println!("SEND_OK text_delivered=true file_completed=true");
                let _ = history.stop_sync();
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("SEND_TIMEOUT waiting for delivery + file transfer completion");
    let _ = history.stop_sync();
    std::process::exit(1);
}
