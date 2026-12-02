//! Headless P2P E2E probe exercising `HistoryManager` + `SyncEngine` across
//! two real machines (e.g. macOS <-> Linux) using isolated `/tmp` databases.
//!
//! Usage:
//!   # On receiver (Linux):
//!   MANIS_POCKET_SYNC_PORT=39774 cargo run -p manis-pocket-core --example p2p_chat_probe -- \
//!     listen --db /tmp/manis-e2e/rx.db --name LinuxDesktop --expect-file payload-26m.bin
//!
//!   # On sender (Mac):
//!   MANIS_POCKET_SYNC_PORT=39775 cargo run -p manis-pocket-core --example p2p_chat_probe -- \
//!     send --db /tmp/manis-e2e/tx.db --name MacBook \
//!     --dial /ip4/192.168.1.10/tcp/39774 --peer <RECEIVER_PEER_ID> --file /tmp/manis-e2e/payload-26m.bin

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use manis_pocket_core::chat::{ChatSyncEvent, ShareAccessMode, TrustTier};
use manis_pocket_core::history::HistoryManager;
use manis_pocket_core::model::{ClipboardContent, ClipboardItem};
use manis_pocket_core::platform::ClipboardObserver;
use sha2::{Digest, Sha256};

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
                ChatSyncEvent::ShareUpdated { share_id } => {
                    println!("CHAT share_updated share={share_id}");
                }
                ChatSyncEvent::ScreenShareRequested {
                    peer_id,
                    session_id,
                    ..
                } => {
                    println!("CHAT screen_requested peer={peer_id} session={session_id}");
                }
                ChatSyncEvent::ScreenShareOffered {
                    session_id, urls, ..
                } => {
                    println!(
                        "CHAT screen_offered session={session_id} url={}",
                        urls.first().map(String::as_str).unwrap_or("")
                    );
                }
                ChatSyncEvent::ScreenShareSignal {
                    session_id, kind, ..
                } => {
                    println!("CHAT screen_signal session={session_id} kind={kind}");
                }
                ChatSyncEvent::ScreenShareStopped { session_id } => {
                    println!("CHAT screen_stopped session={session_id}");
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
        "share-listen" => run_share_listen(&history, &args, Duration::from_secs(timeout_secs)),
        "share-host" => run_share_host(
            &history,
            &name,
            &args,
            &connected_peers,
            &paired_ok,
            Duration::from_secs(timeout_secs),
        ),
        _ => {
            eprintln!(
                "Usage: p2p_chat_probe <listen|send|share-listen|share-host> --db <path> ..."
            );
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
    // Let the remote peer finish processing our gossipsub Confirm before sending chat frames.
    std::thread::sleep(Duration::from_millis(600));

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
        .create_group_conversation("Mac-Linux 联调群", vec![remote_peer])
        .expect("create group");
    let text_msg = history
        .send_chat_text(
            &group.id,
            name,
            "你好 LinuxDesktop，来自 MacBook 的 P2P 消息！",
        )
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

fn run_share_listen(history: &Arc<HistoryManager>, args: &[String], timeout: Duration) {
    let expect_slice_sha256 =
        arg_value(args, "--expect-slice-sha256").expect("missing --expect-slice-sha256 <hex>");
    let deadline = Instant::now() + timeout;

    let (ro_share, rw_share) = loop {
        assert!(
            Instant::now() < deadline,
            "SHARE_LISTEN_TIMEOUT waiting for RO + RW shares"
        );
        if let Ok(shares) = history.list_file_shares() {
            let ro = shares.iter().find(|s| !s.is_local && !s.is_dir).cloned();
            let rw = shares
                .iter()
                .find(|s| !s.is_local && s.is_dir && s.access_mode == ShareAccessMode::ReadWrite)
                .cloned();
            if let (Some(ro), Some(rw)) = (ro, rw) {
                break (ro, rw);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let ro_url = ro_share
        .primary_url()
        .expect("RO share missing URL")
        .to_string();
    let rw_url = rw_share
        .primary_url()
        .expect("RW share missing URL")
        .to_string();
    println!("SHARE_RECEIVED ro_id={} ro_url={ro_url}", ro_share.id);
    println!("SHARE_RECEIVED rw_id={} rw_url={rw_url}", rw_share.id);
    let _ = std::io::stdout().flush();

    // 1) HTTP Range seek on 26 MiB file (1 MiB slice starting at 10 MiB mark).
    let (status, head, body) =
        http_request("GET", &ro_url, &[("Range", "bytes=10485760-11534335")], &[]);
    assert_eq!(
        status, 206,
        "expected 206 Partial Content, got {status}\n{head}"
    );
    assert_eq!(body.len(), 1_048_576, "expected 1 MiB slice");
    let got_sha = hex_sha256(&body);
    assert_eq!(
        got_sha, expect_slice_sha256,
        "1 MiB Range slice SHA-256 mismatch"
    );

    // 2) Mutating PUT against Read-Only share MUST fail with 403 Forbidden.
    let (put_ro_status, put_ro_head, _) = http_request("PUT", &ro_url, &[], b"forbidden");
    assert_eq!(
        put_ro_status, 403,
        "expected 403 Forbidden on RO PUT, got {put_ro_status}\n{put_ro_head}"
    );

    // 3) WebDAV PROPFIND Depth:1 against RW directory share.
    let (prop_status, prop_head, prop_body) =
        http_request("PROPFIND", &rw_url, &[("Depth", "1")], &[]);
    let prop_text = String::from_utf8_lossy(&prop_body);
    assert_eq!(
        prop_status, 207,
        "expected 207 Multi-Status, got {prop_status}\n{prop_head}"
    );
    assert!(
        prop_text.contains("<D:multistatus") && prop_text.contains("seed.txt"),
        "PROPFIND body missing expected entries: {prop_text}"
    );

    // 4) WebDAV PUT new file into RW directory share -> lands on host disk!
    let put_url = format!("{rw_url}from-peer.txt");
    let payload = b"written-over-lan-webdav-from-peer";
    let (put_rw_status, put_rw_head, _) = http_request("PUT", &put_url, &[], payload);
    assert!(
        put_rw_status == 201 || put_rw_status == 204,
        "expected 201/204 on RW PUT, got {put_rw_status}\n{put_rw_head}"
    );

    // 5) Wait for Mac to revoke RO share via libp2p ChatShareRevoked, then verify HTTP 410 Gone.
    let mut saw_revoked = false;
    while Instant::now() < deadline {
        if let Ok(Some(updated)) = history.get_file_share(&ro_share.id)
            && updated.revoked
        {
            saw_revoked = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(saw_revoked, "did not receive ChatShareRevoked over libp2p");

    let (revoked_status, revoked_head, _) = http_request("GET", &ro_url, &[], &[]);
    assert_eq!(
        revoked_status, 410,
        "expected 410 Gone after revocation, got {revoked_status}\n{revoked_head}"
    );

    println!(
        "SHARE_E2E_OK range_206=ok slice_sha256={got_sha} ro_403=ok dav_propfind_207=ok dav_put_201=ok revoke_410=ok"
    );
    let _ = history.stop_sync();
}

fn run_share_host(
    history: &Arc<HistoryManager>,
    name: &str,
    args: &[String],
    connected_peers: &Arc<Mutex<Vec<String>>>,
    paired_ok: &Arc<AtomicBool>,
    timeout: Duration,
) {
    let dial = arg_value(args, "--dial").expect("missing --dial <multiaddr>");
    let remote_peer = arg_value(args, "--peer").expect("missing --peer <peer_id>");
    let ro_file = PathBuf::from(arg_value(args, "--ro-file").expect("missing --ro-file <path>"));
    let rw_dir = PathBuf::from(arg_value(args, "--rw-dir").expect("missing --rw-dir <path>"));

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

    std::thread::sleep(Duration::from_millis(800));
    history.sync_request_pairing(remote_peer.clone());
    let pair_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < pair_deadline && !paired_ok.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        paired_ok.load(Ordering::SeqCst),
        "pairing handshake did not complete"
    );
    // Let the remote peer finish processing our gossipsub Confirm before sending chat frames.
    std::thread::sleep(Duration::from_millis(600));

    let dm = history
        .ensure_dm_conversation(&remote_peer, "LinuxDesktop")
        .expect("create DM");
    let (ro_share, _) = history
        .share_path_in_conversation(&dm.id, name, &ro_file, ShareAccessMode::ReadOnly, None)
        .expect("share RO file");
    let (rw_share, _) = history
        .share_path_in_conversation(&dm.id, name, &rw_dir, ShareAccessMode::ReadWrite, None)
        .expect("share RW dir");

    println!(
        "SHARE_HOSTED port={} ro_id={} ro_url={} rw_id={} rw_url={}",
        history.sync_share_port().unwrap_or(0),
        ro_share.id,
        ro_share.primary_url().unwrap_or(""),
        rw_share.id,
        rw_share.primary_url().unwrap_or("")
    );
    let _ = std::io::stdout().flush();

    // Wait for peer to write `from-peer.txt` via WebDAV PUT into our RW shared directory.
    let expected_written = rw_dir.join("from-peer.txt");
    let expected_content = "written-over-lan-webdav-from-peer";
    let wait_deadline = Instant::now() + timeout;
    loop {
        assert!(
            Instant::now() < wait_deadline,
            "SHARE_HOST_TIMEOUT waiting for WebDAV PUT from peer"
        );
        if let Ok(content) = std::fs::read_to_string(&expected_written)
            && content == expected_content
        {
            println!("HOST_VERIFIED_RW_WRITE bytes={}", content.len());
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Immediately revoke RO share -> libp2p sends ChatShareRevoked & ShareServer flips to 410 Gone.
    history
        .revoke_file_share(&ro_share.id)
        .expect("revoke RO share");
    println!("HOST_REVOKED_RO share_id={}", ro_share.id);
    let _ = std::io::stdout().flush();

    // Keep embedded ShareServer alive briefly so peer can verify 410 Gone.
    std::thread::sleep(Duration::from_secs(4));
    let _ = history.stop_sync();
}

fn http_request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let stripped = url.strip_prefix("http://").expect("only http:// URLs");
    let (host_port, path) = match stripped.find('/') {
        Some(idx) => (&stripped[..idx], &stripped[idx..]),
        None => (stripped, "/"),
    };
    let mut stream = TcpStream::connect(host_port)
        .unwrap_or_else(|e| panic!("TCP connect to {host_port} failed: {e}"));
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || method == "PUT" {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).expect("write HTTP header");
    if !body.is_empty() {
        stream.write_all(body).expect("write HTTP body");
    }
    stream.flush().ok();

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).expect("read HTTP response");
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response missing CRLFCRLF");
    let head = String::from_utf8_lossy(&resp[..split]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, head, resp[split + 4..].to_vec())
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}
