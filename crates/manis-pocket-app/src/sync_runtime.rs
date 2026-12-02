//! Runs the P2P sync engine inside the app.
//!
//! The core owns the network protocol; this module bridges it to the two things
//! the app needs: history that reflects what peers send, and a stream of events
//! the UI can render (discovered peers, pairing requests, errors).
//!
//! The observer runs on libp2p's threads, so it never touches GPUI state — it
//! pushes into a channel that the UI polls on its own tick.

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use manis_pocket_core::chat::ChatSyncEvent;
use manis_pocket_core::history::HistoryManager;
use manis_pocket_core::model::ClipboardItem;
use manis_pocket_core::platform::ClipboardObserver;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::settings::Settings;

/// Something that happened in sync, surfaced to the UI.
#[derive(Clone, Debug)]
#[allow(dead_code)] // pairing fields are shown by the settings window next
pub enum SyncNotice {
    /// Items changed; the list should reload.
    HistoryChanged,
    PeersChanged,
    /// Multi-device chat conversations, messages, or file transfer progress updated.
    ChatUpdated {
        conversation_id: Option<String>,
    },
    /// Serverless direct P2P screen-share offer received from a `SelfDevice` peer.
    ScreenShareOffered {
        peer_id: String,
        session_id: String,
        host_name: String,
        urls: Vec<String>,
        fps: u8,
    },
    /// Active P2P screen-share session was stopped by the remote host.
    ScreenShareStopped {
        session_id: String,
    },
    PairingRequest {
        peer_id: String,
        display_name: String,
        pin: String,
    },
    Listening(String),
    Error(String),
}

/// A device seen on the local network, paired or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredPeer {
    pub(crate) peer_id: String,
    pub(crate) display_name: String,
    pub(crate) is_connected: bool,
    /// Best reachable LAN IPv4 extracted from libp2p multiaddrs (for Phase 4 KVM / screen share).
    pub(crate) lan_host: Option<String>,
}

/// A pairing request waiting for the user (or the remote peer) to confirm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingPairing {
    pub(crate) peer_id: String,
    pub(crate) display_name: String,
    pub(crate) pin: String,
    /// `true` when this device initiated the pairing (already auto-confirmed
    /// locally, waiting for the remote peer to accept); `false` when the remote
    /// peer initiated and expects us to click Accept/Reject.
    pub(crate) outgoing: bool,
}

/// What the engine last reported, so the settings window can say whether sync is
/// actually running instead of leaving it to the log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SyncStatus {
    pub(crate) listening: Option<String>,
    pub(crate) last_error: Option<String>,
}

static STATUS: Mutex<SyncStatus> = Mutex::new(SyncStatus {
    listening: None,
    last_error: None,
});

/// Process-wide guard ensuring the sync engine is started once instead of once
/// per popup window open.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Active UI window subscribers receiving [`SyncNotice`] events from the single
/// process-wide sync engine.
static SUBSCRIBERS: Mutex<Vec<UnboundedSender<SyncNotice>>> = Mutex::new(Vec::new());

/// Subscribes a UI view to notices from the process-wide sync engine.
pub fn subscribe() -> UnboundedReceiver<SyncNotice> {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    if let Ok(mut subs) = SUBSCRIBERS.lock() {
        subs.push(tx);
    }
    rx
}

fn broadcast(notice: SyncNotice) {
    if let Ok(mut subs) = SUBSCRIBERS.lock() {
        subs.retain(|tx| tx.unbounded_send(notice.clone()).is_ok());
    }
}

fn is_fake_ip_tun_ipv4(ip: std::net::Ipv4Addr) -> bool {
    matches!(ip.octets(), [198, 18 | 19, ..])
}

fn listening_addr_rank(address: &str) -> u8 {
    let mut parts = address.split('/');
    while let Some(seg) = parts.next() {
        if seg == "ip4" {
            if let Some(raw_ip) = parts.next()
                && let Ok(ip) = raw_ip.parse::<std::net::Ipv4Addr>()
            {
                if ip.is_unspecified() || ip.is_link_local() || ip.is_loopback() {
                    return 9;
                }
                if is_fake_ip_tun_ipv4(ip) {
                    return 8;
                }
                return match ip.octets() {
                    [192, 168, ..] => 0,
                    [172, b, ..] if (16..=31).contains(&b) => 1,
                    [10, ..] => 2,
                    _ => 3,
                };
            }
            break;
        }
    }
    7
}

/// The engine's current state, as the settings window shows it.
pub(crate) fn status() -> SyncStatus {
    STATUS
        .lock()
        .map(|status| status.clone())
        .unwrap_or_default()
}

fn remember_listening(address: &str) {
    if let Ok(mut status) = STATUS.lock() {
        let new_rank = listening_addr_rank(address);
        let should_replace = match status.listening.as_deref() {
            None => true,
            Some(current) => new_rank <= listening_addr_rank(current),
        };
        if should_replace {
            status.listening = Some(address.to_string());
        }
        status.last_error = None;
    }
}

fn remember_error(message: &str) {
    if let Ok(mut status) = STATUS.lock() {
        status.last_error = Some(message.to_string());
    }
}

fn clear_error() {
    if let Ok(mut status) = STATUS.lock() {
        status.last_error = None;
    }
}

/// What mDNS has reported since launch. Replaced wholesale on every update so the
/// UI always sees a consistent snapshot.
static DISCOVERED: Mutex<Vec<DiscoveredPeer>> = Mutex::new(Vec::new());
/// Pairing requests nobody has answered yet.
static PENDING: Mutex<Vec<PendingPairing>> = Mutex::new(Vec::new());

/// The devices currently visible on the network.
pub(crate) fn discovered_peers() -> Vec<DiscoveredPeer> {
    DISCOVERED
        .lock()
        .map(|peers| peers.clone())
        .unwrap_or_default()
}

/// The pairing requests waiting for an answer.
pub(crate) fn pending_pairings() -> Vec<PendingPairing> {
    PENDING.lock().map(|list| list.clone()).unwrap_or_default()
}

/// Drops a pairing request once it has been accepted or rejected.
pub(crate) fn forget_pairing(peer_id: &str) {
    if let Ok(mut list) = PENDING.lock() {
        list.retain(|pending| pending.peer_id != peer_id);
    }
}

/// Returns the best discovered LAN IPv4 address for `peer_id`, if known.
pub(crate) fn peer_lan_host(peer_id: &str) -> Option<String> {
    DISCOVERED
        .lock()
        .ok()?
        .iter()
        .find(|peer| peer.peer_id == peer_id)
        .and_then(|peer| peer.lan_host.clone())
}

/// Extracts the highest-priority non-loopback IPv4 host from a slice of libp2p multiaddrs.
pub(crate) fn extract_preferred_lan_ipv4(addresses: &[String]) -> Option<String> {
    let mut best: Option<(u8, String)> = None;
    for addr in addresses {
        let mut parts = addr.split('/');
        while let Some(seg) = parts.next() {
            if seg == "ip4" {
                if let Some(raw_ip) = parts.next()
                    && let Ok(ip) = raw_ip.parse::<std::net::Ipv4Addr>()
                    && !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_link_local()
                    && !is_fake_ip_tun_ipv4(ip)
                {
                    let octets = ip.octets();
                    let rank = match octets {
                        [192, 168, ..] => 0,
                        [172, b, ..] if (16..=31).contains(&b) => 1,
                        [10, ..] => 2,
                        _ => 3,
                    };
                    let candidate = (rank, ip.to_string());
                    if best.as_ref().is_none_or(|cur| candidate.0 < cur.0) {
                        best = Some(candidate);
                    }
                }
                break;
            }
        }
    }
    best.map(|(_, ip)| ip)
}

/// Records a discovered peer. `upsert` keeps the display name and connection state
/// of a device that mDNS reports repeatedly.
fn remember_discovered(peer: DiscoveredPeer) {
    if let Ok(mut peers) = DISCOVERED.lock() {
        match peers.iter_mut().find(|known| known.peer_id == peer.peer_id) {
            Some(known) => {
                if !peer.display_name.is_empty() {
                    known.display_name = peer.display_name;
                }
                if peer.lan_host.is_some() {
                    known.lan_host = peer.lan_host;
                }
                known.is_connected = peer.is_connected;
            }
            None => peers.push(peer),
        }
    }
}

fn forget_discovered(peer_id: &str) {
    if let Ok(mut peers) = DISCOVERED.lock() {
        peers.retain(|peer| peer.peer_id != peer_id);
    }
}

/// Peers this instance asked to pair with.
///
/// The protocol needs an explicit confirmation from *both* sides. A user who
/// pressed "pair" has already consented, so the request is remembered here and
/// confirmed automatically when its own pairing event comes back.
static REQUESTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Marks a peer as "we asked to pair", so its event is auto-confirmed.
pub fn remember_pairing(peer_id: &str) {
    remember_request(peer_id);
}

fn remember_request(peer_id: &str) {
    if let Ok(mut slot) = REQUESTED.lock() {
        slot.get_or_insert_with(HashSet::new)
            .insert(peer_id.to_string());
    }
}

fn take_request(peer_id: &str) -> bool {
    REQUESTED
        .lock()
        .ok()
        .and_then(|mut slot| slot.as_mut().map(|set| set.remove(peer_id)))
        .unwrap_or(false)
}

/// Applies peer traffic to the local history and forwards events.
pub struct AppObserver {
    history: Arc<HistoryManager>,
    max_size: i32,
    unlimited: bool,
    tx: Option<UnboundedSender<SyncNotice>>,
}

impl std::fmt::Debug for AppObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AppObserver")
    }
}

impl AppObserver {
    fn notify(&self, notice: SyncNotice) {
        // Keep the last address and error so the settings window can report the
        // engine's state without a log.
        match &notice {
            SyncNotice::Listening(address) => remember_listening(address),
            SyncNotice::Error(message) => remember_error(message),
            _ => {}
        }
        if let Some(tx) = &self.tx {
            let _ = tx.unbounded_send(notice);
        } else {
            broadcast(notice);
        }
    }
}

impl ClipboardObserver for AppObserver {
    fn on_item_received(&self, item: ClipboardItem) {
        let from_peer = item.sync_source.is_some();
        let event_id = item.id.clone();
        let content = item.contents.first().cloned();

        // Peers send entries the same way the local clipboard produces them, so
        // the normal add path (dedup, size limit) applies.
        if self
            .history
            .add(item, self.max_size, self.unlimited)
            .is_ok()
        {
            self.notify(SyncNotice::HistoryChanged);
        }

        if from_peer {
            // The engine holds the update until the platform says it landed on
            // the clipboard; without this confirmation every later update is
            // answered with Retry and sync jams after the first entry.
            let applied = content
                .as_ref()
                .map(crate::clipboard::apply_remote)
                .unwrap_or(false);
            self.history
                .sync_confirm_current_clipboard(event_id, applied);
        }
    }

    fn on_item_deleted(&self, item_id: String) {
        if self.history.delete(item_id).is_ok() {
            self.notify(SyncNotice::HistoryChanged);
        }
    }

    fn on_item_updated(&self, item: ClipboardItem) {
        // Updates replace the stored text of an existing entry.
        let text = item
            .contents
            .iter()
            .find(|content| content.content_type.starts_with("text/"))
            .and_then(|content| content.value.as_ref())
            .and_then(|value| String::from_utf8(value.clone()).ok());
        if let Some(text) = text {
            let _ = self.history.update_item_text(item.id, text);
            self.notify(SyncNotice::HistoryChanged);
        }
    }

    fn on_peer_discovered(
        &self,
        peer_id: String,
        display_name: String,
        addresses: Vec<String>,
        is_connected: bool,
    ) {
        // Pairing is driven by peer id, which is the one thing a terminal needs
        // to see, so it is printed as well as shown in the settings window.
        eprintln!(
            "[sync] peer {display_name} ({peer_id}) connected={is_connected} addrs={}",
            addresses.join(",")
        );
        let lan_host = extract_preferred_lan_ipv4(&addresses);
        if is_connected {
            // A live connection supersedes any earlier transient dial error.
            clear_error();
        }
        remember_discovered(DiscoveredPeer {
            peer_id,
            display_name,
            is_connected,
            lan_host,
        });
        self.notify(SyncNotice::PeersChanged);
    }

    fn on_peer_lost(&self, peer_id: String) {
        eprintln!("[sync] peer lost: {peer_id}");
        forget_discovered(&peer_id);
        self.notify(SyncNotice::PeersChanged);
    }

    fn on_pairing_request(&self, peer_id: String, display_name: String, pin: String) {
        let outgoing = take_request(&peer_id);
        eprintln!(
            "[sync] pairing request ({}) with {display_name} ({peer_id}) pin={pin}",
            if outgoing { "outgoing" } else { "incoming" }
        );
        if outgoing {
            // We started this pairing, so confirm our own side immediately; the
            // peer still has to accept on its own.
            self.history
                .sync_accept_pairing(peer_id.clone(), pin.clone());
            eprintln!("[sync] auto-confirmed our side of the pairing with {peer_id}");
        }
        if let Ok(mut list) = PENDING.lock() {
            if let Some(existing) = list.iter_mut().find(|pending| pending.peer_id == peer_id) {
                if !display_name.is_empty() {
                    existing.display_name = display_name.clone();
                }
                existing.pin = pin.clone();
                existing.outgoing = outgoing;
            } else {
                list.push(PendingPairing {
                    peer_id: peer_id.clone(),
                    display_name: display_name.clone(),
                    pin: pin.clone(),
                    outgoing,
                });
            }
        }
        self.notify(SyncNotice::PairingRequest {
            peer_id,
            display_name,
            pin,
        });
    }

    fn on_pairing_complete(&self, peer_id: String, success: bool) {
        eprintln!("[sync] pairing with {peer_id} complete: {success}");
        let known_name = PENDING
            .lock()
            .ok()
            .and_then(|list| {
                list.iter()
                    .find(|p| p.peer_id == peer_id && !p.display_name.trim().is_empty())
                    .map(|p| p.display_name.clone())
            })
            .or_else(|| {
                DISCOVERED.lock().ok().and_then(|list| {
                    list.iter()
                        .find(|p| p.peer_id == peer_id && !p.display_name.trim().is_empty())
                        .map(|p| p.display_name.clone())
                })
            });
        forget_pairing(&peer_id);
        if success {
            // The engine holds pairs in memory only; without persisting it a
            // restart would silently drop the peer.
            let name = known_name.unwrap_or_else(|| peer_id.clone());
            self.history.save_paired_peer(peer_id, name, false);
        }
        self.notify(SyncNotice::PeersChanged);
    }

    fn on_listening(&self, address: String) {
        eprintln!("[sync] listening on {address}");
        self.notify(SyncNotice::Listening(address));
    }

    fn on_error(&self, _code: i32, message: String) {
        eprintln!("[sync] error: {message}");
        self.notify(SyncNotice::Error(message));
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
        // File transfer is not wired into the UI yet.
    }

    fn on_file_download_complete(&self, _request_id: String, _file_path: String, _success: bool) {
        // File transfer is not wired into the UI yet.
    }
}

/// On macOS 15+, ad-hoc signed updates change the app's Mach-O UUID. Until an
/// outbound unicast LAN socket triggers `nehelper`, kernel NECP silently drops
/// mDNS UDP 5353 packets on sockets opened at launch. A brief LAN probe before
/// starting libp2p lets `nehelper` refresh its cached UUID so discovery works
/// on the very first launch after an update.
#[cfg(target_os = "macos")]
fn warmup_macos_local_network() {
    use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
    use std::time::Duration;

    // Discover our primary private LAN IPv4 via a non-routed UDP connect trick
    // (does not emit packets on the wire).
    let local_lan_ip = UdpSocket::bind("0.0.0.0:0").ok().and_then(|sock| {
        sock.connect("192.168.1.1:80")
            .or_else(|_| sock.connect("10.0.0.1:80"))
            .ok()?;
        match sock.local_addr().ok()?.ip() {
            std::net::IpAddr::V4(ip)
                if !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_link_local()
                    && !is_fake_ip_tun_ipv4(ip) =>
            {
                Some(ip)
            }
            _ => None,
        }
    });
    let Some(ip) = local_lan_ip else {
        return;
    };
    let octets = ip.octets();
    let gateway = Ipv4Addr::new(octets[0], octets[1], octets[2], 1);
    let target = SocketAddr::from((gateway, 9));
    match TcpStream::connect_timeout(&target, Duration::from_millis(180)) {
        Ok(_) => {}
        Err(err) => {
            // `EHOSTUNREACH` / `EACCES` / `EPERM` on a local gateway right after
            // an ad-hoc update indicates `nehelper` just invalidated the stale
            // Mach-O UUID cache and is re-populating it (~500-600ms).
            let raw = err.raw_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::HostUnreachable
            ) || matches!(raw, Some(65 | 13 | 1))
            {
                std::thread::sleep(Duration::from_millis(750));
            }
        }
    }
}

/// Starts the process-wide sync engine once when `settings.sync_enabled` is true.
/// Calling it again while already running is a no-op so opening/closing popup
/// windows never spawns duplicate swarms or leaks sockets.
pub fn ensure_started(history: Arc<HistoryManager>, settings: &Settings) -> bool {
    if !settings.sync_enabled {
        return false;
    }
    if RUNNING.swap(true, Ordering::AcqRel) {
        return true;
    }

    let history_chat = history.clone();
    history.set_chat_listener(Arc::new(move |event| match event {
        ChatSyncEvent::MessageReceived {
            conversation_id, ..
        }
        | ChatSyncEvent::GroupSynced { conversation_id } => {
            broadcast(SyncNotice::ChatUpdated {
                conversation_id: Some(conversation_id),
            });
        }
        ChatSyncEvent::DeliveryUpdated { .. }
        | ChatSyncEvent::TransferUpdated { .. }
        | ChatSyncEvent::ShareUpdated { .. } => {
            broadcast(SyncNotice::ChatUpdated {
                conversation_id: None,
            });
        }
        ChatSyncEvent::ScreenShareRequested {
            peer_id,
            session_id,
            ..
        } => {
            let latest_settings = Settings::load(&crate::storage_path());
            let ice_config = crate::webrtc_screen::ScreenShareIceConfig::load(&latest_settings);
            crate::webrtc_screen::start_host_session(
                history_chat.clone(),
                peer_id,
                session_id,
                ice_config,
            );
        }
        ChatSyncEvent::ScreenShareOffered {
            peer_id,
            session_id,
            host_name,
            urls,
            fps,
            ..
        } => {
            broadcast(SyncNotice::ScreenShareOffered {
                peer_id,
                session_id,
                host_name,
                urls,
                fps,
            });
        }
        ChatSyncEvent::ScreenShareSignal {
            session_id,
            kind,
            payload,
            ..
        } => {
            crate::webrtc_screen::handle_incoming_signal(&session_id, &kind, &payload);
        }
        ChatSyncEvent::ScreenShareStopped { session_id } => {
            crate::webrtc_screen::stop_session(&session_id);
            broadcast(SyncNotice::ScreenShareStopped { session_id });
        }
    }));

    let observer = Arc::new(AppObserver {
        history: history.clone(),
        max_size: settings.history_size as i32,
        unlimited: settings.unlimited_history,
        tx: None,
    });
    let device_name = settings.sync_device_name.clone();
    let device_id = settings.sync_device_id.clone();

    #[cfg(target_os = "macos")]
    {
        std::thread::spawn(move || {
            warmup_macos_local_network();
            if !RUNNING.load(Ordering::Acquire) {
                return;
            }
            if let Err(error) = history.start_sync(device_name, device_id, observer) {
                RUNNING.store(false, Ordering::Release);
                eprintln!("sync disabled: could not start engine: {error:?}");
            }
        });
        true
    }

    #[cfg(not(target_os = "macos"))]
    match history.start_sync(device_name, device_id, observer) {
        Ok(()) => true,
        Err(error) => {
            RUNNING.store(false, Ordering::Release);
            // Sync is optional; the clipboard manager works without it.
            eprintln!("sync disabled: could not start engine: {error:?}");
            false
        }
    }
}

/// Restarts the sync engine (when enabled) so changes like a renamed device
/// propagate immediately via libp2p Identify.
pub fn restart(history: Arc<HistoryManager>, settings: &Settings) {
    stop(&history);
    if settings.sync_enabled {
        ensure_started(history, settings);
    }
}

/// Stops the process-wide sync engine and clears live peer/listening state.
pub fn stop(history: &HistoryManager) {
    if !RUNNING.swap(false, Ordering::AcqRel) {
        return;
    }
    let _ = history.stop_sync();
    if let Ok(mut status) = STATUS.lock() {
        status.listening = None;
    }
    if let Ok(mut peers) = DISCOVERED.lock() {
        peers.clear();
    }
    if let Ok(mut pending) = PENDING.lock() {
        pending.clear();
    }
    broadcast(SyncNotice::PeersChanged);
}

/// Applies `settings.sync_enabled` immediately to the running sync engine.
pub fn sync_with_settings(history: Arc<HistoryManager>, settings: &Settings) {
    if settings.sync_enabled {
        ensure_started(history, settings);
    } else {
        stop(&history);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manis_pocket_core::model::ClipboardContent;

    fn observer() -> (
        Arc<HistoryManager>,
        AppObserver,
        futures::channel::mpsc::UnboundedReceiver<SyncNotice>,
    ) {
        let history = Arc::new(HistoryManager::new(":memory:".to_string()).unwrap());
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let observer = AppObserver {
            history: history.clone(),
            max_size: 1000,
            unlimited: false,
            tx: Some(tx),
        };
        (history, observer, rx)
    }

    fn item(id: &str, text: &str) -> ClipboardItem {
        ClipboardItem {
            id: id.into(),
            application: None,
            first_copied_at: 1,
            last_copied_at: 1,
            number_of_copies: 1,
            pin: None,
            title: text.into(),
            contents: vec![ClipboardContent {
                content_type: "public.utf8-plain-text".into(),
                value: Some(text.as_bytes().to_vec()),
            }],
            sync_timestamp: 1,
            sync_source: None,
            sync_deleted: false,
        }
    }

    #[test]
    fn peer_items_land_in_history_and_notify_the_ui() {
        let (history, observer, mut rx) = observer();
        observer.on_item_received(item("peer-1", "from the phone"));

        let stored = history.load_metadata().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].title, "from the phone");
        assert!(matches!(rx.try_recv(), Ok(SyncNotice::HistoryChanged)));
    }

    #[test]
    fn peer_deletions_remove_the_entry() {
        let (history, observer, mut rx) = observer();
        observer.on_item_received(item("peer-1", "temporary"));
        let _ = rx.try_recv();

        observer.on_item_deleted("peer-1".to_string());
        assert!(history.load_metadata().unwrap().is_empty());
        assert!(matches!(rx.try_recv(), Ok(SyncNotice::HistoryChanged)));
    }

    #[test]
    fn pairing_requests_reach_the_ui_with_their_pin() {
        let (_history, observer, mut rx) = observer();
        observer.on_pairing_request("peer-9".into(), "Pixel".into(), "123456".into());
        match rx.try_recv() {
            Ok(SyncNotice::PairingRequest {
                peer_id,
                display_name,
                pin,
            }) => {
                assert_eq!(peer_id, "peer-9");
                assert_eq!(display_name, "Pixel");
                assert_eq!(pin, "123456");
            }
            other => panic!("unexpected notice: {other:?}"),
        }
    }

    #[test]
    fn a_discovered_peer_is_listed_once_and_updates_its_state() {
        let peer_id = "test-peer-once";
        remember_discovered(DiscoveredPeer {
            peer_id: peer_id.into(),
            display_name: String::new(),
            is_connected: false,
            lan_host: Some("192.168.1.10".into()),
        });
        remember_discovered(DiscoveredPeer {
            peer_id: peer_id.into(),
            display_name: "Pixel".into(),
            is_connected: true,
            lan_host: None,
        });
        let listed: Vec<DiscoveredPeer> = discovered_peers()
            .into_iter()
            .filter(|peer| peer.peer_id == peer_id)
            .collect();
        assert_eq!(listed.len(), 1, "mDNS reports a peer repeatedly");
        assert_eq!(listed[0].display_name, "Pixel");
        assert!(listed[0].is_connected);
        assert_eq!(listed[0].lan_host.as_deref(), Some("192.168.1.10"));

        assert_eq!(
            extract_preferred_lan_ipv4(&[
                "/ip4/127.0.0.1/tcp/31774".into(),
                "/ip4/10.0.0.10/tcp/31774".into(),
                "/ip4/192.168.1.10/tcp/31774".into(),
            ]),
            Some("192.168.1.10".into())
        );

        forget_discovered(peer_id);
        assert!(
            discovered_peers()
                .iter()
                .all(|peer| peer.peer_id != peer_id)
        );
    }

    #[test]
    fn the_status_reports_the_last_error_until_the_engine_listens_again() {
        if let Ok(mut guard) = STATUS.lock() {
            guard.listening = None;
            guard.last_error = None;
        }
        remember_error("connection refused");
        assert_eq!(
            status().last_error.as_deref(),
            Some("connection refused"),
            "a failure is kept for the settings window to show"
        );

        remember_listening("/ip4/0.0.0.0/tcp/31774");
        let status_after = status();
        assert_eq!(
            status_after.listening.as_deref(),
            Some("/ip4/0.0.0.0/tcp/31774")
        );
        assert!(
            status_after.last_error.is_none(),
            "a working listen address means the old error is stale"
        );

        // LAN IPv4 beats 0.0.0.0 / 127.0.0.1 and is never overwritten by proxy Fake-IP TUN (198.18.0.1).
        remember_listening("/ip4/192.168.1.20/tcp/31774");
        remember_listening("/ip4/198.18.0.1/tcp/31774");
        remember_listening("/ip4/127.0.0.1/tcp/31774");
        assert_eq!(
            status().listening.as_deref(),
            Some("/ip4/192.168.1.20/tcp/31774")
        );
        assert_eq!(
            extract_preferred_lan_ipv4(&[
                "/ip4/198.18.0.1/tcp/31774".into(),
                "/ip4/10.0.0.10/tcp/31774".into(),
            ]),
            Some("10.0.0.10".into())
        );
    }

    #[test]
    fn a_pairing_request_stays_until_it_is_answered() {
        let peer_id = "test-peer-pairing";
        if let Ok(mut list) = PENDING.lock() {
            list.push(PendingPairing {
                peer_id: peer_id.into(),
                display_name: "Phone".into(),
                pin: "123456".into(),
                outgoing: false,
            });
        }
        forget_pairing(peer_id);
        assert!(
            pending_pairings()
                .iter()
                .all(|pending| pending.peer_id != peer_id)
        );
    }

    #[test]
    fn outgoing_pairing_updates_pin_and_clears_on_completion() {
        let (history, observer, _rx) = observer();
        let peer_id = "test-peer-outgoing";
        forget_pairing(peer_id);
        remember_pairing(peer_id);
        observer.on_pairing_request(peer_id.into(), "LinuxDesktop".into(), "111111".into());
        let first = pending_pairings()
            .into_iter()
            .find(|p| p.peer_id == peer_id)
            .expect("pending outgoing pairing");
        assert!(first.outgoing);
        assert_eq!(first.pin, "111111");

        // A second request with a fresh PIN must replace the stale PIN instead of keeping 111111.
        remember_pairing(peer_id);
        observer.on_pairing_request(peer_id.into(), "LinuxDesktop".into(), "222222".into());
        let second = pending_pairings()
            .into_iter()
            .find(|p| p.peer_id == peer_id)
            .expect("updated pending pairing");
        assert!(second.outgoing);
        assert_eq!(second.pin, "222222");

        // Completion removes the pending banner and persists the real display name.
        observer.on_pairing_complete(peer_id.into(), true);
        assert!(pending_pairings().iter().all(|p| p.peer_id != peer_id));
        let paired = history.get_paired_peers();
        assert!(paired.iter().any(|row| row.contains("LinuxDesktop")));
    }
}
