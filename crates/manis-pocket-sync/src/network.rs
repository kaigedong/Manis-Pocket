// The `NetworkBehaviour` derive expands to a match with an unreachable arm. The
// warning is raised inside macro-generated code that we cannot annotate, so it is
// silenced for this file rather than left to look like a real defect.
#![allow(unreachable_code)]

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine;
use futures::StreamExt;
use libp2p::gossipsub::{self, IdentTopic, MessageAuthenticity, MessageId};
use libp2p::identity::Keypair;
use libp2p::mdns;
use libp2p::multiaddr::Protocol;
use libp2p::request_response::{self, OutboundRequestId, ProtocolSupport};
use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{Multiaddr, PeerId, SwarmBuilder};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::error::ErrorCode;
use crate::register::{self, ClipboardRegister, ClipboardUpdate, ClipboardValue, MergeResult};
use crate::state::{SharedState, SyncCommand, SyncState};
use crate::types::{
    ApplyStatus, CHAT_PROTOCOL, CLIPBOARD_PROTOCOL, ChatEnvelope, ChatWireRequest,
    ChatWireResponse, ClipboardRequest, ClipboardResponse, FILE_TRANSFER_PROTOCOL, FileChunk,
    FileRequest, LISTEN_PORT, PAIRING_PROTOCOL, PairingMessage, PeerInfo, SyncEvent, SyncItem,
    SyncItemContent,
};

const PAIRING_TOPIC: &str = "manis-pocket-sync-pairing-v2";
const PAIRING_TIMEOUT: Duration = Duration::from_secs(300);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

/// Images travel inside `Apply` requests, so the codec ceiling sits above the
/// 1 MiB default: a 10 MiB PNG becomes ~13.3 MiB of base64, and 20 MiB leaves room
/// for the envelope and the CBOR framing.
const MAX_CLIPBOARD_MESSAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Ceiling for one chat request frame (inline images <= 4 MiB or 256 KiB file chunks).
const MAX_CHAT_MESSAGE_BYTES: u64 = 8 * 1024 * 1024;

struct PendingPairing {
    session_id: String,
    pin: String,
    local_confirmed: bool,
    remote_confirmed: bool,
    created_at: Instant,
}

/// Tracks an active outbound chunked file transfer to one peer.
struct OutboundFileTransfer {
    message_id: String,
    conversation_id: String,
    source_path: PathBuf,
    file_size: u64,
    total_chunks: u32,
    chunk_size: u32,
    sent_bytes: u64,
}

/// Associates a libp2p outbound chat request ID with the UI delivery/transfer it drives.
enum OutboundChatContext {
    Message {
        message_id: String,
    },
    FileHeader {
        key: (String, PeerId),
    },
    FileChunk {
        key: (String, PeerId),
        chunk_index: u32,
        chunk_bytes: u64,
    },
}

#[derive(NetworkBehaviour)]
pub struct ManisPocketBehaviour {
    pub mdns: mdns::tokio::Behaviour,
    pub gossipsub: gossipsub::Behaviour,
    pub identify: libp2p::identify::Behaviour,
    pub clipboard_sync: request_response::cbor::Behaviour<ClipboardRequest, ClipboardResponse>,
    pub file_transfer: request_response::cbor::Behaviour<FileRequest, FileChunk>,
    pub chat: request_response::cbor::Behaviour<ChatWireRequest, ChatWireResponse>,
}

pub struct NetworkManager {
    swarm: libp2p::Swarm<ManisPocketBehaviour>,
    command_rx: mpsc::UnboundedReceiver<SyncCommand>,
    state: SharedState,
    discovered_peers: HashMap<PeerId, PeerInfo>,
    paired_peers: HashSet<PeerId>,
    /// Subset of `paired_peers` whose trust tier allows automatic clipboard sync
    /// (`self_device` peers; `friend` peers are isolated to chat & file transfers).
    clipboard_peers: HashSet<PeerId>,
    pending_pairings: HashMap<PeerId, PendingPairing>,
    outbound_chat: HashMap<OutboundRequestId, OutboundChatContext>,
    outbound_files: HashMap<(String, PeerId), OutboundFileTransfer>,
    clipboard: ClipboardRegister,
    clipboard_store: Option<PathBuf>,
    clipboard_ready: bool,
    pending_persist: bool,
    /// When each peer was last dialed, so reconnects back off instead of racing.
    last_dial: HashMap<PeerId, Instant>,
    /// Pairings we finished but keep re-announcing for a few seconds.
    recent_confirms: Vec<(PeerId, String, Instant)>,
    listen_port: u16,
    local_peer_id: PeerId,
    /// IP:port strings of our own listen addresses (collected from `NewListenAddr`).
    /// Used to avoid dialing ourselves when mDNS returns self-reflected addresses.
    local_addrs: HashSet<String>,
    /// Multi-NIC route book per peer: ordered by priority (last good NIC -> LAN -> `ZeroTier`).
    peer_addresses: HashMap<PeerId, Vec<Multiaddr>>,
    /// Sequential interface probe cursor per peer during failover dialing.
    peer_dial_cursor: HashMap<PeerId, usize>,
    /// The transport address currently active for a connected peer.
    active_peer_addrs: HashMap<PeerId, Multiaddr>,
    /// Paired peers whose `auto_connect` toggle is explicitly turned off.
    auto_connect_disabled: HashSet<PeerId>,
    /// Peers manually disconnected by the user (Bluetooth-style pause until manual connect).
    manually_disconnected: HashSet<PeerId>,
}

impl NetworkManager {
    /// A manager on the default port, keeping peer state in memory.
    ///
    /// # Errors
    /// [`ErrorCode::Init`] when mDNS cannot start or the stored register cannot
    /// be read, and [`ErrorCode::Network`] when the listening address is rejected.
    pub fn new(
        command_rx: mpsc::UnboundedReceiver<SyncCommand>,
        state: SharedState,
        local_key: Keypair,
    ) -> Result<Self, ErrorCode> {
        Self::build(command_rx, state, local_key, listen_port(), None)
    }

    /// A manager on the default port that persists its peer register at
    /// `store_path`.
    ///
    /// # Errors
    /// [`ErrorCode::Init`] when mDNS cannot start or the stored register cannot
    /// be read, and [`ErrorCode::Network`] when the listening address is rejected.
    pub fn new_with_storage(
        command_rx: mpsc::UnboundedReceiver<SyncCommand>,
        state: SharedState,
        local_key: Keypair,
        store_path: PathBuf,
    ) -> Result<Self, ErrorCode> {
        Self::build(
            command_rx,
            state,
            local_key,
            listen_port(),
            Some(store_path),
        )
    }

    /// A manager on an explicit port, keeping peer state in memory.
    ///
    /// # Errors
    /// [`ErrorCode::Init`] when mDNS cannot start or the stored register cannot
    /// be read, and [`ErrorCode::Network`] when the listening address is rejected.
    pub fn new_with_port(
        command_rx: mpsc::UnboundedReceiver<SyncCommand>,
        state: SharedState,
        local_key: Keypair,
        port: u16,
    ) -> Result<Self, ErrorCode> {
        Self::build(command_rx, state, local_key, port, None)
    }

    /// A manager on an explicit port that persists its peer register at
    /// `store_path`.
    ///
    /// # Errors
    /// [`ErrorCode::Init`] when mDNS cannot start or the stored register cannot
    /// be read, and [`ErrorCode::Network`] when the listening address is rejected.
    pub fn new_with_port_and_storage(
        command_rx: mpsc::UnboundedReceiver<SyncCommand>,
        state: SharedState,
        local_key: Keypair,
        port: u16,
        store_path: PathBuf,
    ) -> Result<Self, ErrorCode> {
        Self::build(command_rx, state, local_key, port, Some(store_path))
    }

    #[allow(clippy::too_many_lines)]
    fn build(
        command_rx: mpsc::UnboundedReceiver<SyncCommand>,
        state: SharedState,
        local_key: Keypair,
        listen_port: u16,
        clipboard_store: Option<PathBuf>,
    ) -> Result<Self, ErrorCode> {
        let local_peer_id = PeerId::from(local_key.public());
        // Printed so a failing handshake can be checked against the identity
        // peers advertise for us.
        log::info!("local peer id: {local_peer_id}");
        let clipboard = match clipboard_store.as_deref() {
            Some(path) => {
                register::load_register(path, &local_peer_id.to_string()).map_err(|error| {
                    log::error!("Cannot load clipboard state: {error}");
                    ErrorCode::Init
                })?
            }
            None => ClipboardRegister::default(),
        };

        let mdns_config = mdns::Config {
            query_interval: Duration::from_secs(5),
            ttl: Duration::from_secs(120),
            ..mdns::Config::default()
        };
        let mdns_behaviour =
            mdns::tokio::Behaviour::new(mdns_config, local_peer_id).map_err(|_| ErrorCode::Init)?;

        let gossipsub_config = gossipsub::ConfigBuilder::default()
            .heartbeat_interval(Duration::from_secs(1))
            // Pairing is a handful of tiny messages exchanged right after two
            // peers meet, before a mesh exists. Gossip would wait for the mesh
            // and silently drop them, which made pairing fail intermittently;
            // flooding delivers to every connected subscriber immediately.
            .flood_publish(true)
            .validation_mode(gossipsub::ValidationMode::Strict)
            .message_id_fn(|msg: &gossipsub::Message| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(&msg.data, &mut hasher);
                MessageId::from(std::hash::Hasher::finish(&hasher).to_string())
            })
            .build()
            .map_err(|_| ErrorCode::Init)?;

        let gossipsub_behaviour = gossipsub::Behaviour::new(
            MessageAuthenticity::Signed(local_key.clone()),
            gossipsub_config,
        )
        .map_err(|_| ErrorCode::Init)?;

        let identify = libp2p::identify::Behaviour::new(
            libp2p::identify::Config::new(PAIRING_PROTOCOL.to_string(), local_key.public())
                .with_agent_version(format!(
                    "manis-pocket-sync/0.1.0/{}",
                    lock_state(&state).device_name,
                )),
        );

        let file_transfer = request_response::cbor::Behaviour::new(
            [(
                libp2p::StreamProtocol::new(FILE_TRANSFER_PROTOCOL),
                ProtocolSupport::Full,
            )],
            request_response::Config::default(),
        );

        let clipboard_codec =
            request_response::cbor::codec::Codec::<ClipboardRequest, ClipboardResponse>::default()
                .set_request_size_maximum(MAX_CLIPBOARD_MESSAGE_BYTES)
                .set_response_size_maximum(MAX_CLIPBOARD_MESSAGE_BYTES);
        let clipboard_sync = request_response::Behaviour::with_codec(
            clipboard_codec,
            [(
                libp2p::StreamProtocol::new(CLIPBOARD_PROTOCOL),
                ProtocolSupport::Full,
            )],
            request_response::Config::default(),
        );

        let chat_codec =
            request_response::cbor::codec::Codec::<ChatWireRequest, ChatWireResponse>::default()
                .set_request_size_maximum(MAX_CHAT_MESSAGE_BYTES)
                .set_response_size_maximum(MAX_CHAT_MESSAGE_BYTES);
        let chat = request_response::Behaviour::with_codec(
            chat_codec,
            [(
                libp2p::StreamProtocol::new(CHAT_PROTOCOL),
                ProtocolSupport::Full,
            )],
            request_response::Config::default(),
        );

        let behaviour = ManisPocketBehaviour {
            mdns: mdns_behaviour,
            gossipsub: gossipsub_behaviour,
            identify,
            clipboard_sync,
            file_transfer,
            chat,
        };

        let swarm = SwarmBuilder::with_existing_identity(local_key)
            .with_tokio()
            .with_tcp(
                libp2p::tcp::Config::default(),
                libp2p::noise::Config::new,
                libp2p::yamux::Config::default,
            )
            .map_err(|_| ErrorCode::Init)?
            .with_behaviour(|_| behaviour)
            .map_err(|_| ErrorCode::Init)?
            .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(60)))
            .build();

        Ok(Self {
            swarm,
            command_rx,
            state,
            discovered_peers: HashMap::new(),
            paired_peers: HashSet::new(),
            clipboard_peers: HashSet::new(),
            pending_pairings: HashMap::new(),
            outbound_chat: HashMap::new(),
            outbound_files: HashMap::new(),
            clipboard,
            clipboard_ready: true,
            pending_persist: false,
            last_dial: HashMap::new(),
            recent_confirms: Vec::new(),
            clipboard_store,
            listen_port,
            local_peer_id,
            local_addrs: HashSet::new(),
            peer_addresses: HashMap::new(),
            peer_dial_cursor: HashMap::new(),
            active_peer_addrs: HashMap::new(),
            auto_connect_disabled: HashSet::new(),
            manually_disconnected: HashSet::new(),
        })
    }

    /// Finds a known peer whose advertised address matches `addr`.
    fn peer_id_for_addr(&self, addr: &Multiaddr) -> Option<PeerId> {
        let text = strip_p2p_protocol(addr).to_string();
        if let Some((peer, _)) = self
            .peer_addresses
            .iter()
            .find(|(_, addrs)| addrs.iter().any(|known| known.to_string() == text))
        {
            return Some(*peer);
        }
        self.discovered_peers
            .iter()
            .find(|(_, info)| info.addresses.iter().any(|known| known == &text))
            .map(|(peer, _)| *peer)
    }

    /// Restore the in-memory paired-peer set from the persisted DB on startup.
    /// Without this, the `paired_peers` gate (which controls whether incoming
    /// sync messages are handled) is empty after a restart, so already-paired
    /// peers silently can't sync until they pair again.
    pub fn set_initial_paired_peers(&mut self, peer_ids: Vec<String>) {
        for id in peer_ids {
            if let Ok(peer) = id.parse::<PeerId>() {
                self.paired_peers.insert(peer);
                self.clipboard_peers.insert(peer);
            }
        }
        log::info!(
            "Restored {} paired peer(s) from DB",
            self.paired_peers.len()
        );
    }

    /// Restricts automatic clipboard sync to the specified subset of paired peers
    /// (`self_device` peers), isolating `friend` peers to chat & file transfers.
    pub fn set_initial_clipboard_peers(&mut self, peer_ids: Vec<String>) {
        self.clipboard_peers.clear();
        for id in peer_ids {
            if let Ok(peer) = id.parse::<PeerId>()
                && self.paired_peers.contains(&peer)
            {
                self.clipboard_peers.insert(peer);
            }
        }
        log::info!(
            "Clipboard sync enabled for {} of {} paired peer(s)",
            self.clipboard_peers.len(),
            self.paired_peers.len()
        );
    }

    /// Seeds the multi-NIC route book and `auto_connect` flags from SQLite on startup.
    ///
    /// Each entry is `(peer_id, last_good_addr, addresses, auto_connect)`.
    pub fn set_initial_peer_routes(
        &mut self,
        routes: Vec<(String, Option<String>, Vec<String>, bool)>,
    ) {
        for (peer_id, last_good, addrs, auto_connect) in routes {
            let Ok(peer) = peer_id.parse::<PeerId>() else {
                continue;
            };
            if !auto_connect {
                self.auto_connect_disabled.insert(peer);
            }
            let active = last_good.as_deref().and_then(parse_transport_addr);
            let parsed: Vec<Multiaddr> = addrs
                .iter()
                .filter_map(|raw| parse_transport_addr(raw))
                .collect();
            let merged = merge_peer_multiaddrs(active.as_ref(), &[], &parsed, false);
            if !merged.is_empty() {
                self.peer_addresses.insert(peer, merged);
            }
        }
    }

    /// Drives the swarm: it subscribes to the pairing topic, listens on the
    /// configured port and then pumps events until a [`SyncCommand::Shutdown`].
    ///
    /// # Panics
    /// Panics if the listen address cannot be parsed, which can only happen if
    /// `listen_port` produced something that is not a port number.
    pub async fn run(&mut self) {
        let pairing_topic = IdentTopic::new(PAIRING_TOPIC);
        if let Err(e) = self
            .swarm
            .behaviour_mut()
            .gossipsub
            .subscribe(&pairing_topic)
        {
            log::error!("Failed to subscribe to pairing topic: {e:?}");
        }

        let Ok(listen_addr) =
            format!("/ip4/0.0.0.0/tcp/{}", self.listen_port).parse::<libp2p::Multiaddr>()
        else {
            self.emit_error(ErrorCode::InvalidArg, "Invalid listen port".into());
            return;
        };
        if self.swarm.listen_on(listen_addr).is_err() {
            self.emit_error(ErrorCode::Network, "Failed to listen on port".into());
            return;
        }

        let mut reconcile = tokio::time::interval(RECONCILE_INTERVAL);
        reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = self.swarm.select_next_some() => {
                    self.handle_swarm_event(event);
                }
                Some(command) = self.command_rx.recv() => {
                    if matches!(command, SyncCommand::Shutdown) {
                        break;
                    }
                    self.handle_command(command);
                }
                _ = reconcile.tick() => self.reconcile_all(),
            }
        }
    }

    fn state_emit(&self, event: &SyncEvent) {
        let state = lock_state(&self.state);
        state.emit(event);
    }

    fn emit_error(&self, code: ErrorCode, msg: String) {
        let state = lock_state(&self.state);
        state.emit_error(code, msg);
    }

    // ── Swarm events ──────────────────────────────────────────────

    // One arm per swarm event: the shape of the match mirrors the protocol, and
    // splitting it into helpers made the ordering harder to follow, not easier.
    #[allow(clippy::too_many_lines)]
    fn handle_swarm_event(&mut self, event: SwarmEvent<ManisPocketBehaviourEvent>) {
        match event {
            // mDNS: peer found on LAN — store but don't emit until Identify gives us a name
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::Mdns(mdns::Event::Discovered(
                peers,
            ))) => {
                for (peer_id, addr) in peers {
                    if peer_id == self.local_peer_id {
                        continue;
                    }
                    if is_fake_ip_tun_multiaddr(&addr) {
                        log::debug!(
                            "Skipping unroutable Fake-IP TUN mDNS addr for {peer_id}: {addr}"
                        );
                        continue;
                    }
                    // Skip self-dial only for NEW peers — known peers may have
                    // correct addresses from Identify that differ from the mDNS addr.
                    let is_known = self.discovered_peers.contains_key(&peer_id);
                    if !is_known && is_own_addr(&addr, &self.local_addrs) {
                        log::debug!("Skipping self-dial for new peer {peer_id}: {addr}");
                        continue;
                    }
                    let clean_addr = strip_p2p_protocol(&addr);
                    let existing = self
                        .peer_addresses
                        .get(&peer_id)
                        .cloned()
                        .unwrap_or_default();
                    let active = self.active_peer_addrs.get(&peer_id).cloned();
                    let merged = merge_peer_multiaddrs(
                        active.as_ref(),
                        &existing,
                        std::slice::from_ref(&clean_addr),
                        false,
                    );
                    self.peer_addresses.insert(peer_id, merged.clone());

                    let connected = self.swarm.is_connected(&peer_id);
                    let display_name = self
                        .discovered_peers
                        .get(&peer_id)
                        .map_or_default(|p| p.display_name.clone());
                    let info = PeerInfo {
                        peer_id: peer_id.to_string(),
                        display_name,
                        addresses: merged.iter().map(ToString::to_string).collect(),
                        is_connected: connected,
                    };
                    self.discovered_peers.insert(peer_id, info);
                    if connected {
                        // Dialing again makes libp2p replace the live connection;
                        // when the replacement handshake fails the peer is left
                        // with nothing and sync stops.
                        log::debug!("Already connected to {peer_id}, not dialing again");
                        continue;
                    }
                    if self.manually_disconnected.contains(&peer_id)
                        || (self.paired_peers.contains(&peer_id)
                            && self.auto_connect_disabled.contains(&peer_id))
                    {
                        log::debug!(
                            "Skipping mDNS auto-dial for {peer_id} (manual disconnect or auto-connect off)"
                        );
                        continue;
                    }
                    self.peer_dial_cursor.insert(peer_id, 0);
                    self.dial_next_interface(peer_id);
                }
            }
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::Mdns(mdns::Event::Expired(peers))) => {
                for (peer_id, _) in peers {
                    if let Some(info) = self.discovered_peers.remove(&peer_id) {
                        self.state_emit(&SyncEvent::PeerLost {
                            peer_id: info.peer_id,
                        });
                    }
                }
            }

            // Identify: now we know the device name & fresh multi-NIC listen addresses!
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::Identify(
                libp2p::identify::Event::Received { peer_id, info, .. },
            )) => {
                if peer_id == self.local_peer_id {
                    return; // Don't show ourselves
                }
                let device_name = info
                    .agent_version
                    .split('/')
                    .next_back()
                    .unwrap_or("Unknown")
                    .to_string();
                log::info!("Identified {peer_id} as {device_name}");
                let fresh_addrs: Vec<Multiaddr> =
                    info.listen_addrs.iter().map(strip_p2p_protocol).collect();
                let active = self.active_peer_addrs.get(&peer_id).cloned();
                // Replace stale NICs with the live listen addresses reported over this active link.
                let refreshed = merge_peer_multiaddrs(active.as_ref(), &[], &fresh_addrs, true);
                let addr_strings: Vec<String> = if refreshed.is_empty() {
                    let obs = strip_p2p_protocol(&info.observed_addr).to_string();
                    if obs.is_empty() {
                        Vec::new()
                    } else {
                        vec![obs]
                    }
                } else {
                    self.peer_addresses.insert(peer_id, refreshed.clone());
                    refreshed.iter().map(ToString::to_string).collect()
                };

                let connected = self.swarm.is_connected(&peer_id);
                let peer_info = PeerInfo {
                    peer_id: peer_id.to_string(),
                    display_name: device_name.clone(),
                    addresses: addr_strings.clone(),
                    is_connected: connected,
                };
                self.discovered_peers.insert(peer_id, peer_info.clone());
                self.state_emit(&SyncEvent::PeerDiscovered { peer: peer_info });
                self.state_emit(&SyncEvent::PeerRouteUpdated {
                    peer_id: peer_id.to_string(),
                    display_name: device_name,
                    active_addr: active.as_ref().map(ToString::to_string),
                    addresses: addr_strings,
                });
            }

            SwarmEvent::ConnectionEstablished {
                peer_id, endpoint, ..
            } => {
                let remote_addr = strip_p2p_protocol(endpoint.get_remote_address());
                log::info!("Connection established with {peer_id} via {remote_addr}");
                self.peer_dial_cursor.remove(&peer_id);
                self.manually_disconnected.remove(&peer_id);
                self.active_peer_addrs.insert(peer_id, remote_addr.clone());

                let existing = self
                    .peer_addresses
                    .get(&peer_id)
                    .cloned()
                    .unwrap_or_default();
                let merged = merge_peer_multiaddrs(Some(&remote_addr), &existing, &[], false);
                let addr_strings: Vec<String> = merged.iter().map(ToString::to_string).collect();
                self.peer_addresses.insert(peer_id, merged);

                if self.clipboard_peers.contains(&peer_id) {
                    self.request_head(peer_id);
                }
                let mut known_name = String::new();
                if let Some(peer_info) = self.discovered_peers.get_mut(&peer_id) {
                    peer_info.is_connected = true;
                    peer_info.addresses.clone_from(&addr_strings);
                    known_name.clone_from(&peer_info.display_name);
                    if !peer_info.display_name.is_empty() {
                        let info = peer_info.clone();
                        self.state_emit(&SyncEvent::PeerDiscovered { peer: info });
                    }
                }
                self.state_emit(&SyncEvent::PeerRouteUpdated {
                    peer_id: peer_id.to_string(),
                    display_name: known_name,
                    active_addr: Some(remote_addr.to_string()),
                    addresses: addr_strings,
                });
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                num_established,
                ..
            } => {
                if num_established > 0 {
                    return;
                }
                log::warn!("Connection closed with {peer_id}");
                self.active_peer_addrs.remove(&peer_id);
                if let Some(peer_info) = self.discovered_peers.get_mut(&peer_id) {
                    peer_info.is_connected = false;
                    if !peer_info.display_name.is_empty() {
                        let info = peer_info.clone();
                        self.state_emit(&SyncEvent::PeerDiscovered { peer: info });
                    }
                }
            }

            // Gossipsub messages
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::Gossipsub(
                gossipsub::Event::Message { message, .. },
            )) => {
                if message.topic.as_str() == PAIRING_TOPIC
                    && let (Some(source), Ok(pairing_msg)) = (
                        message.source,
                        serde_json::from_slice::<PairingMessage>(&message.data),
                    )
                {
                    self.handle_pairing_message(source, pairing_msg);
                }
            }

            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::ClipboardSync(
                request_response::Event::Message { peer, message, .. },
            )) => match message {
                request_response::Message::Request {
                    request, channel, ..
                } => {
                    self.handle_clipboard_request(peer, request, channel);
                }
                request_response::Message::Response { response, .. } => {
                    self.handle_clipboard_response(peer, response);
                }
            },
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::ClipboardSync(
                request_response::Event::OutboundFailure { peer, error, .. },
            )) => {
                log::warn!(
                    "Clipboard delivery to {peer} failed: {error}; reconciliation will retry"
                );
            }

            SwarmEvent::NewListenAddr { address, .. } => {
                log::info!("Listening on {address}");
                self.local_addrs.insert(address.to_string());
                self.state_emit(&SyncEvent::Listening {
                    address: address.to_string(),
                });
            }
            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                if let Some(peer) = peer_id {
                    if self.swarm.is_connected(&peer) {
                        log::debug!(
                            "Ignoring secondary dial error for already-connected peer {peer}: {error:?}"
                        );
                        return;
                    }
                    if !self.manually_disconnected.contains(&peer) && self.dial_next_interface(peer)
                    {
                        log::debug!(
                            "Interface probe failed for {peer} ({error:?}); rolling over to next NIC"
                        );
                        return;
                    }
                }
                log::warn!("Outgoing connection error: {peer_id:?} ({error:?})");
                self.emit_error(ErrorCode::Network, summarize_dial_error(&error));
            }
            SwarmEvent::IncomingConnectionError { error, .. } => {
                log::error!("Incoming connection error: {error:?}");
            }
            SwarmEvent::ListenerError { error, .. } => {
                log::error!("Listener error: {error:?}");
            }

            // ── Chat & chunked file copies ───────────────────
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::Chat(
                request_response::Event::Message { peer, message, .. },
            )) => match message {
                request_response::Message::Request {
                    request, channel, ..
                } => {
                    self.handle_chat_request(peer, request, channel);
                }
                request_response::Message::Response {
                    request_id,
                    response,
                } => {
                    self.handle_chat_response(peer, request_id, response);
                }
            },
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::Chat(
                request_response::Event::OutboundFailure {
                    peer,
                    request_id,
                    error,
                    ..
                },
            )) => {
                log::warn!("Chat request to {peer} failed: {error:?}");
                self.handle_chat_outbound_failure(peer, request_id, format!("{error:?}"));
            }

            // ── File transfer ────────────────────────────────
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::FileTransfer(
                request_response::Event::Message { peer, message, .. },
            )) => {
                self.handle_file_transfer_message(peer, message);
            }
            SwarmEvent::Behaviour(ManisPocketBehaviourEvent::FileTransfer(
                request_response::Event::OutboundFailure {
                    peer,
                    request_id,
                    error,
                    ..
                },
            )) => {
                log::error!("File transfer outbound failure to {peer}: {error:?}");
                self.state_emit(&SyncEvent::FileDownloadComplete {
                    request_id: request_id.to_string(),
                    file_path: String::new(),
                    success: false,
                });
            }

            _ => {}
        }
    }

    // ── Message handlers ──────────────────────────────────────────

    fn handle_clipboard_request(
        &mut self,
        peer: PeerId,
        request: ClipboardRequest,
        channel: request_response::ResponseChannel<ClipboardResponse>,
    ) {
        if !self.clipboard_peers.contains(&peer) || !self.clipboard_ready {
            let response = match request {
                ClipboardRequest::Head { .. } => ClipboardResponse::Head {
                    head: None,
                    update: None,
                },
                ClipboardRequest::Apply { .. } => ClipboardResponse::Apply {
                    status: ApplyStatus::Retry,
                },
            };
            self.respond_clipboard(channel, response);
            return;
        }
        match request {
            ClipboardRequest::Head { known } => {
                let current = self.clipboard.head.as_ref();
                let head = current.map(|update| update.revision.clone());
                let update = current
                    .filter(|update| update.revision.peer_id == self.local_peer_id.to_string())
                    .filter(|update| known.as_ref().is_none_or(|known| update.revision > *known))
                    .cloned();
                self.respond_clipboard(channel, ClipboardResponse::Head { head, update });
            }
            ClipboardRequest::Apply { update } => {
                self.receive_clipboard_update(&peer, &update, Some(channel));
            }
        }
    }

    fn handle_clipboard_response(&mut self, peer: PeerId, response: ClipboardResponse) {
        if !self.clipboard_peers.contains(&peer) || !self.clipboard_ready {
            return;
        }
        match response {
            ClipboardResponse::Head { head, update } => {
                if let Some(update) = update {
                    self.receive_clipboard_update(&peer, &update, None);
                }
                if let Some(local) = self.clipboard.head.as_ref()
                    && local.revision.peer_id == self.local_peer_id.to_string()
                    && head.as_ref().is_none_or(|remote| local.revision > *remote)
                {
                    self.send_current(peer, local.clone());
                }
            }
            ClipboardResponse::Apply { status } => {
                if matches!(status, ApplyStatus::Retry | ApplyStatus::Invalid) {
                    log::warn!("Clipboard update to {peer} was not applied: {status:?}");
                }
            }
        }
    }

    /// Merges a peer's clipboard into the local register.
    ///
    /// The register is *state*: it advances as soon as the update is newer, no
    /// matter what the platform later does with the system clipboard. Tying this
    /// to a platform acknowledgement used to stall the register forever when the
    /// write failed, which in turn made every later update bounce off `Retry`.
    fn receive_clipboard_update(
        &mut self,
        peer: &PeerId,
        update: &ClipboardUpdate,
        channel: Option<request_response::ResponseChannel<ClipboardResponse>>,
    ) {
        let mut next = self.clipboard.clone();
        let result = if update.revision.peer_id == peer.to_string() {
            next.apply(update.clone())
        } else {
            MergeResult::Invalid
        };
        let status = match result {
            MergeResult::Applied => {
                let content = clipboard_value_payload(&update.value);
                let event_id = update.event_id.clone();
                self.clipboard = next;
                if !self.persist_clipboard(&self.clipboard) {
                    // Retried by the periodic reconcile, not by blocking the peer.
                    self.pending_persist = true;
                }
                self.state_emit(&SyncEvent::CurrentClipboardReceived {
                    event_id,
                    peer_id: peer.to_string(),
                    content,
                });
                // Propagate to the other self-device peers (friends stay isolated).
                for other in self.clipboard_peers.iter().copied().collect::<Vec<_>>() {
                    if other != *peer {
                        self.send_current(other, update.clone());
                    }
                }
                ApplyStatus::Applied
            }
            MergeResult::AlreadyCurrent => ApplyStatus::Applied,
            MergeResult::Stale => ApplyStatus::Stale,
            MergeResult::Invalid => ApplyStatus::Invalid,
        };
        if let Some(channel) = channel {
            self.respond_clipboard(channel, ClipboardResponse::Apply { status });
        }
    }

    fn handle_pairing_message(&mut self, peer: PeerId, msg: PairingMessage) {
        match msg {
            PairingMessage::Request {
                session_id,
                target_peer_id,
                device_name,
            } => {
                if target_peer_id != self.local_peer_id.to_string() || peer == self.local_peer_id {
                    return;
                }
                if self.paired_peers.contains(&peer) {
                    // Already paired. The other side may have missed our confirm,
                    // so answer again: pairing is retried and must be idempotent,
                    // otherwise a dropped confirm leaves the peer unable to pair
                    // until the app restarts.
                    log::info!("Re-confirming an existing pairing with {peer}");
                    self.publish_pairing_message(&PairingMessage::Confirm {
                        session_id,
                        target_peer_id: peer.to_string(),
                        nonce: next_nonce(),
                    });
                    return;
                }
                if self
                    .pending_pairings
                    .get(&peer)
                    .is_some_and(|pending| pending.session_id == session_id)
                {
                    return;
                }
                let pin = pairing_pin(&session_id, &self.local_peer_id, &peer);
                self.pending_pairings.insert(
                    peer,
                    PendingPairing {
                        session_id,
                        pin: pin.clone(),
                        local_confirmed: false,
                        remote_confirmed: false,
                        created_at: Instant::now(),
                    },
                );
                log::info!("Pairing request from {device_name} ({peer})");
                self.state_emit(&SyncEvent::PairingRequest {
                    peer_id: peer.to_string(),
                    display_name: device_name,
                    pin,
                });
            }
            PairingMessage::Confirm {
                session_id,
                target_peer_id,
                nonce: _,
            } => {
                if target_peer_id != self.local_peer_id.to_string() {
                    return;
                }
                if let Some(pending) = self.pending_pairings.get_mut(&peer)
                    && pending.session_id == session_id
                    && pending.created_at.elapsed() <= PAIRING_TIMEOUT
                {
                    pending.remote_confirmed = true;
                    self.finish_pairing_if_confirmed(peer);
                }
            }
            PairingMessage::Reject {
                session_id,
                target_peer_id,
            } => {
                if target_peer_id == self.local_peer_id.to_string()
                    && self
                        .pending_pairings
                        .get(&peer)
                        .is_some_and(|pending| pending.session_id == session_id)
                {
                    self.pending_pairings.remove(&peer);
                    self.state_emit(&SyncEvent::PairingComplete {
                        peer_id: peer.to_string(),
                        success: false,
                    });
                }
            }
        }
    }

    fn finish_pairing_if_confirmed(&mut self, peer: PeerId) {
        if self
            .pending_pairings
            .get(&peer)
            .is_some_and(|pending| pending.local_confirmed && pending.remote_confirmed)
        {
            let session_id = self
                .pending_pairings
                .get(&peer)
                .map_or_default(|pending| pending.session_id.clone());
            self.pending_pairings.remove(&peer);
            self.paired_peers.insert(peer);
            self.clipboard_peers.insert(peer);
            // Keep confirming for a while: the peer may have missed the message
            // that completed our side, and without a repeat it waits forever.
            self.recent_confirms
                .push((peer, session_id, Instant::now()));
            self.state_emit(&SyncEvent::PairingComplete {
                peer_id: peer.to_string(),
                success: true,
            });
            self.request_head(peer);
        }
    }

    fn publish_pairing_message(&mut self, message: &PairingMessage) {
        if let Ok(data) = serde_json::to_vec(&message) {
            let topic = IdentTopic::new(PAIRING_TOPIC);
            if let Err(error) = self.swarm.behaviour_mut().gossipsub.publish(topic, data) {
                self.emit_error(
                    ErrorCode::Network,
                    format!("Pairing message failed: {error}"),
                );
            }
        }
    }

    // ── File transfer ────────────────────────────────────────────

    fn handle_file_transfer_message(
        &mut self,
        peer: PeerId,
        msg: request_response::Message<FileRequest, FileChunk>,
    ) {
        match msg {
            request_response::Message::Request {
                request, channel, ..
            } => {
                log::warn!("Rejected file request from {peer}");
                let _ = self.swarm.behaviour_mut().file_transfer.send_response(
                    channel,
                    FileChunk {
                        request_id: request.request_id,
                        file_name: String::new(),
                        file_size: 0,
                        chunk_index: 0,
                        total_chunks: 0,
                        data: vec![],
                    },
                );
            }
            request_response::Message::Response {
                request_id,
                response,
            } => {
                self.state_emit(&SyncEvent::FileChunkReceived {
                    request_id: request_id.to_string(),
                    file_name: response.file_name,
                    file_size: response.file_size,
                    chunk_index: response.chunk_index,
                    total_chunks: response.total_chunks,
                    data: response.data,
                });
            }
        }
    }

    // ── Command handlers ──────────────────────────────────────────

    // Same reasoning as `handle_swarm_event`: one arm per command reads better
    // than a dozen one-call helpers.
    #[allow(clippy::too_many_lines)]
    fn handle_command(&mut self, command: SyncCommand) {
        match command {
            SyncCommand::BroadcastItem { item_json } => {
                // Text wins over image: most apps attach a plain-text fallback
                // for formats we do not share, and text is the common case.
                match portable_value_from_json(&item_json) {
                    Some(value) => self.observe_local_clipboard(value),
                    // Unsupported payload (a file, an oversized image, an exotic
                    // pasteboard type): leave the peer's clipboard untouched
                    // instead of clearing it.
                    None => {
                        log::debug!("clipboard item is not shareable; leaving peers unchanged");
                    }
                }
            }
            SyncCommand::ObserveLocalClipboard { value } => {
                self.observe_local_clipboard(value);
            }
            // Kept for API compatibility with the platform bindings; the register
            // no longer waits for either of them.
            SyncCommand::CurrentClipboardApplied { event_id, success } => {
                log::debug!("platform reported clipboard apply {event_id}: {success}");
            }
            SyncCommand::ShouldApplyCurrentClipboard { event_id, reply } => {
                log::debug!("platform asked whether to apply {event_id}");
                let _ = reply.send(true);
            }
            // History records are local. Clipboard state uses its own versioned protocol.
            // Shutdown is the event loop's business: it drops the swarm itself.
            SyncCommand::BroadcastDeletion { .. }
            | SyncCommand::BroadcastUpdate { .. }
            | SyncCommand::StartDiscovery
            | SyncCommand::StopDiscovery
            | SyncCommand::Shutdown => {}

            SyncCommand::RequestPairing { peer_id } => {
                if let Ok(peer) = peer_id.parse::<PeerId>() {
                    if peer == self.local_peer_id || self.paired_peers.contains(&peer) {
                        return;
                    }
                    let device_name = {
                        let state = lock_state(&self.state);
                        state.device_name.clone()
                    };
                    let session_id = uuid::Uuid::new_v4().to_string();
                    let pin = pairing_pin(&session_id, &self.local_peer_id, &peer);
                    self.pending_pairings.insert(
                        peer,
                        PendingPairing {
                            session_id: session_id.clone(),
                            pin: pin.clone(),
                            local_confirmed: false,
                            remote_confirmed: false,
                            created_at: Instant::now(),
                        },
                    );
                    self.publish_pairing_message(&PairingMessage::Request {
                        session_id,
                        target_peer_id: peer.to_string(),
                        device_name,
                    });
                    let display_name = self
                        .discovered_peers
                        .get(&peer)
                        .map(|info| info.display_name.clone())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| peer.to_string());
                    self.state_emit(&SyncEvent::PairingRequest {
                        peer_id: peer.to_string(),
                        display_name,
                        pin,
                    });
                }
            }
            SyncCommand::AcceptPairing { peer_id, pin } => {
                if let Ok(peer) = peer_id.parse::<PeerId>() {
                    let Some(pending) = self.pending_pairings.get_mut(&peer) else {
                        return;
                    };
                    if pending.pin != pin || pending.created_at.elapsed() > PAIRING_TIMEOUT {
                        self.emit_error(
                            ErrorCode::InvalidArg,
                            "Invalid or expired pairing code".into(),
                        );
                        return;
                    }
                    pending.local_confirmed = true;
                    let session_id = pending.session_id.clone();
                    self.publish_pairing_message(&PairingMessage::Confirm {
                        session_id,
                        target_peer_id: peer.to_string(),
                        nonce: next_nonce(),
                    });
                    self.finish_pairing_if_confirmed(peer);
                }
            }
            SyncCommand::RejectPairing { peer_id } => {
                if let Ok(peer) = peer_id.parse::<PeerId>()
                    && let Some(pending) = self.pending_pairings.remove(&peer)
                {
                    self.publish_pairing_message(&PairingMessage::Reject {
                        session_id: pending.session_id,
                        target_peer_id: peer.to_string(),
                    });
                }
            }
            SyncCommand::AddPeerAddress { address } => {
                let multiaddr = if address.starts_with('/') {
                    address.clone()
                } else {
                    parse_host_port_to_multiaddr(&address)
                };
                log::info!("Dialing {multiaddr} (from {address})");
                if let Ok(addr) = multiaddr.parse::<libp2p::Multiaddr>() {
                    // Same reasoning as mDNS: never replace a working connection.
                    if let Some(peer) = self.peer_id_for_addr(&addr)
                        && self.swarm.is_connected(&peer)
                    {
                        log::info!("Already connected to {peer}, skipping dial");
                        return;
                    }
                    match self.swarm.dial(addr.clone()) {
                        Ok(()) => log::info!("Dialing {addr}"),
                        Err(e) => {
                            log::error!("Failed to dial {addr}: {e:?}");
                            self.emit_error(
                                ErrorCode::Network,
                                format!("Failed to dial {addr}: {e:?}"),
                            );
                        }
                    }
                } else {
                    log::error!("Invalid multiaddr: {multiaddr}");
                    self.emit_error(ErrorCode::InvalidArg, format!("Invalid address: {address}"));
                }
            }
            SyncCommand::Unpair { peer_id } => {
                if let Ok(peer) = peer_id.parse::<PeerId>() {
                    self.paired_peers.remove(&peer);
                    self.clipboard_peers.remove(&peer);
                    self.peer_addresses.remove(&peer);
                    self.peer_dial_cursor.remove(&peer);
                    self.active_peer_addrs.remove(&peer);
                    self.auto_connect_disabled.remove(&peer);
                    self.manually_disconnected.remove(&peer);
                    let _ = self.swarm.disconnect_peer_id(peer);
                }
            }
            SyncCommand::SetClipboardSyncAllowed { peer_id, allowed } => {
                if let Ok(peer) = peer_id.parse::<PeerId>()
                    && self.paired_peers.contains(&peer)
                {
                    if allowed {
                        self.clipboard_peers.insert(peer);
                        if self.swarm.is_connected(&peer) {
                            self.request_head(peer);
                        }
                    } else {
                        self.clipboard_peers.remove(&peer);
                    }
                }
            }
            SyncCommand::SendChatMessage {
                target_peers,
                envelope,
                inline_bytes,
            } => {
                self.send_chat_message(target_peers, envelope, inline_bytes.as_deref());
            }
            SyncCommand::SendGroupSync {
                target_peers,
                conversation_id,
                title,
                member_peer_ids,
                created_at,
            } => {
                self.send_group_sync(
                    target_peers,
                    &conversation_id,
                    &title,
                    &member_peer_ids,
                    created_at,
                );
            }
            SyncCommand::SendChatFile {
                target_peers,
                envelope,
                source_path,
            } => {
                self.send_chat_file(target_peers, envelope, &source_path);
            }
            SyncCommand::SendShareRevoked {
                target_peers,
                share_id,
                conversation_id,
            } => {
                self.send_share_revoked(target_peers, &share_id, &conversation_id);
            }
            SyncCommand::SendShareAccessChanged {
                target_peers,
                share_id,
                conversation_id,
                access_mode,
            } => {
                self.send_share_access_changed(
                    target_peers,
                    &share_id,
                    &conversation_id,
                    &access_mode,
                );
            }
            SyncCommand::ConnectPeer { peer_id, addresses } => {
                if let Ok(peer) = peer_id.parse::<PeerId>() {
                    self.manually_disconnected.remove(&peer);
                    let parsed: Vec<Multiaddr> = addresses
                        .iter()
                        .filter_map(|raw| parse_transport_addr(raw))
                        .collect();
                    if !parsed.is_empty() {
                        let existing = self.peer_addresses.get(&peer).cloned().unwrap_or_default();
                        let active = self.active_peer_addrs.get(&peer).cloned();
                        let merged =
                            merge_peer_multiaddrs(active.as_ref(), &existing, &parsed, false);
                        self.peer_addresses.insert(peer, merged);
                    }
                    if !self.swarm.is_connected(&peer) {
                        self.peer_dial_cursor.insert(peer, 0);
                        self.last_dial.insert(peer, Instant::now());
                        if !self.dial_next_interface(peer) {
                            let _ = self.swarm.dial(peer);
                        }
                    }
                }
            }
            SyncCommand::DisconnectPeer { peer_id } => {
                if let Ok(peer) = peer_id.parse::<PeerId>() {
                    self.manually_disconnected.insert(peer);
                    self.peer_dial_cursor.remove(&peer);
                    self.active_peer_addrs.remove(&peer);
                    let _ = self.swarm.disconnect_peer_id(peer);
                    if let Some(peer_info) = self.discovered_peers.get_mut(&peer) {
                        peer_info.is_connected = false;
                        if !peer_info.display_name.is_empty() {
                            let info = peer_info.clone();
                            self.state_emit(&SyncEvent::PeerDiscovered { peer: info });
                        }
                    }
                }
            }
            SyncCommand::SetPeerAutoConnect { peer_id, enabled } => {
                if let Ok(peer) = peer_id.parse::<PeerId>() {
                    if enabled {
                        self.auto_connect_disabled.remove(&peer);
                    } else {
                        self.auto_connect_disabled.insert(peer);
                    }
                }
            }
            SyncCommand::UpdatePeerAddresses { peer_id, addresses } => {
                if let Ok(peer) = peer_id.parse::<PeerId>() {
                    let parsed: Vec<Multiaddr> = addresses
                        .iter()
                        .filter_map(|raw| parse_transport_addr(raw))
                        .collect();
                    let existing = self.peer_addresses.get(&peer).cloned().unwrap_or_default();
                    let active = self.active_peer_addrs.get(&peer).cloned();
                    let merged = merge_peer_multiaddrs(active.as_ref(), &existing, &parsed, false);
                    if !merged.is_empty() {
                        self.peer_addresses.insert(peer, merged);
                    }
                }
            }
            SyncCommand::RequestScreenShare {
                peer_id,
                session_id,
                requester_name,
            } => {
                self.send_screen_share_request(&peer_id, &session_id, &requester_name);
            }
            SyncCommand::SendScreenShareOffer {
                peer_id,
                session_id,
                host_name,
                urls,
                width,
                height,
                fps,
            } => {
                self.send_screen_share_offer(
                    &peer_id,
                    &session_id,
                    &host_name,
                    urls,
                    width,
                    height,
                    fps,
                );
            }
            SyncCommand::StopScreenShare {
                peer_id,
                session_id,
            } => {
                self.send_screen_share_stop(&peer_id, &session_id);
            }
            SyncCommand::SendScreenShareSignal {
                peer_id,
                session_id,
                kind,
                payload,
            } => {
                self.send_screen_share_signal(&peer_id, &session_id, &kind, &payload);
            }
            SyncCommand::SendFileChunk {
                peer_id,
                request_id,
                file_path,
                offset,
            } => {
                let _ = (peer_id, request_id, file_path, offset);
                self.emit_error(
                    ErrorCode::InvalidArg,
                    "File transfer is disabled until files can be shared by explicit ID".into(),
                );
            }
        }
    }

    fn respond_clipboard(
        &mut self,
        channel: request_response::ResponseChannel<ClipboardResponse>,
        response: ClipboardResponse,
    ) {
        if self
            .swarm
            .behaviour_mut()
            .clipboard_sync
            .send_response(channel, response)
            .is_err()
        {
            log::warn!("Clipboard response channel closed");
        }
    }

    fn request_head(&mut self, peer: PeerId) {
        if !self.clipboard_ready {
            return;
        }
        let known = self
            .clipboard
            .head
            .as_ref()
            .map(|update| update.revision.clone());
        self.swarm
            .behaviour_mut()
            .clipboard_sync
            .send_request(&peer, ClipboardRequest::Head { known });
    }

    fn send_current(&mut self, peer: PeerId, update: ClipboardUpdate) {
        // A request to a peer we are not connected to is silently dropped by the
        // request-response layer. Skipping it is honest: the periodic reconcile
        // sends a head request as soon as the connection is back.
        if !self.swarm.is_connected(&peer) {
            log::debug!("skipping clipboard push to disconnected peer {peer}");
            return;
        }
        self.swarm
            .behaviour_mut()
            .clipboard_sync
            .send_request(&peer, ClipboardRequest::Apply { update });
    }

    fn reconcile_all(&mut self) {
        // Pairing confirms travel over gossip, which can drop while the mesh is
        // still forming. Keep re-announcing our side until the peer answers or
        // the handshake times out; duplicates are ignored by the receiver.
        let mut republish: Vec<(PeerId, String)> = Vec::new();
        for (peer, pending) in &self.pending_pairings {
            if pending.local_confirmed
                && !pending.remote_confirmed
                && pending.created_at.elapsed() <= PAIRING_TIMEOUT
            {
                republish.push((*peer, pending.session_id.clone()));
            }
        }
        for (peer, session_id) in republish {
            log::debug!("re-sending pairing confirm to {peer}");
            self.publish_pairing_message(&PairingMessage::Confirm {
                session_id,
                target_peer_id: peer.to_string(),
                nonce: next_nonce(),
            });
        }

        // A completed pairing keeps announcing itself briefly, so a peer that
        // missed the confirming message can still finish its side.
        let mut keep: Vec<(PeerId, String, Instant)> = Vec::new();
        for (peer, session_id, at) in std::mem::take(&mut self.recent_confirms) {
            if at.elapsed() <= Duration::from_secs(10) {
                self.publish_pairing_message(&PairingMessage::Confirm {
                    session_id: session_id.clone(),
                    target_peer_id: peer.to_string(),
                    nonce: next_nonce(),
                });
                keep.push((peer, session_id, at));
            }
        }
        self.recent_confirms = keep;

        if self.pending_persist || !self.clipboard_ready {
            if !self.persist_clipboard(&self.clipboard) {
                return;
            }
            self.pending_persist = false;
            self.clipboard_ready = true;
        }
        let peers: Vec<_> = self
            .clipboard_peers
            .iter()
            .copied()
            .filter(|peer| self.swarm.is_connected(peer))
            .collect();
        for peer in peers {
            self.request_head(peer);
        }

        // A dropped connection used to mean "silently offline until mDNS happens
        // to announce the peer again". Redial paired peers whose auto_connect is on
        // and that have not been manually disconnected, probing each saved NIC in turn.
        let offline: Vec<_> = self
            .paired_peers
            .iter()
            .copied()
            .filter(|peer| !self.swarm.is_connected(peer))
            .filter(|peer| {
                !self.manually_disconnected.contains(peer)
                    && !self.auto_connect_disabled.contains(peer)
            })
            .filter(|peer| {
                self.last_dial
                    .get(peer)
                    .is_none_or(|at| at.elapsed() > Duration::from_secs(10))
            })
            .collect();
        for peer in offline {
            log::debug!("redialing paired peer {peer} via multi-NIC route book");
            self.last_dial.insert(peer, Instant::now());
            self.peer_dial_cursor.insert(peer, 0);
            if !self.dial_next_interface(peer) {
                let _ = self.swarm.dial(peer);
            }
        }
    }

    /// Attempts to dial the next candidate network interface for `peer`.
    /// Returns `true` if a dial attempt was initiated, or `false` when all interfaces were tried.
    fn dial_next_interface(&mut self, peer: PeerId) -> bool {
        if self.swarm.is_connected(&peer) {
            self.peer_dial_cursor.remove(&peer);
            return false;
        }
        let Some(addrs) = self.peer_addresses.get(&peer) else {
            return false;
        };
        let cursor = self.peer_dial_cursor.get(&peer).copied().unwrap_or(0);
        if cursor >= addrs.len() {
            self.peer_dial_cursor.remove(&peer);
            return false;
        }
        let target = addrs[cursor].clone();
        self.peer_dial_cursor.insert(peer, cursor + 1);
        log::info!(
            "Probing interface {}/{} for {peer}: {target}",
            cursor + 1,
            addrs.len()
        );
        let opts = DialOpts::peer_id(peer)
            .addresses(vec![target])
            .condition(PeerCondition::Disconnected)
            .build();
        if let Err(err) = self.swarm.dial(opts) {
            log::debug!("DialOpts failed for {peer}: {err:?}");
            return self.dial_next_interface(peer);
        }
        true
    }

    fn persist_clipboard(&self, register: &ClipboardRegister) -> bool {
        let Some(path) = self.clipboard_store.as_deref() else {
            return true;
        };
        match register::save_register(path, &self.local_peer_id.to_string(), register) {
            Ok(()) => true,
            Err(error) => {
                self.emit_error(
                    ErrorCode::Network,
                    format!("Cannot save clipboard state: {error}"),
                );
                false
            }
        }
    }

    fn observe_local_clipboard(&mut self, value: ClipboardValue) {
        let was_ready = self.clipboard_ready;
        let mut next = self.clipboard.clone();
        let Some(update) = next.local_change(&self.local_peer_id.to_string(), value) else {
            if self.pending_persist {
                if !self.persist_clipboard(&self.clipboard) {
                    return;
                }
                self.pending_persist = false;
            }
            self.clipboard_ready = true;
            if !was_ready {
                self.reconcile_all();
            }
            return;
        };
        self.clipboard = next;
        if !self.persist_clipboard(&self.clipboard) {
            self.pending_persist = true;
            self.clipboard_ready = false;
            return;
        }
        self.pending_persist = false;
        self.clipboard_ready = true;
        for peer in self.clipboard_peers.iter().copied().collect::<Vec<_>>() {
            self.send_current(peer, update.clone());
        }
        if !was_ready {
            self.reconcile_all();
        }
    }

    // ── Multi-device chat & chunked file copy transfer ────────────

    fn respond_chat(
        &mut self,
        channel: request_response::ResponseChannel<ChatWireResponse>,
        ok: bool,
        error: Option<String>,
    ) {
        if self
            .swarm
            .behaviour_mut()
            .chat
            .send_response(channel, ChatWireResponse::Ack { ok, error })
            .is_err()
        {
            log::warn!("Chat response channel closed");
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_chat_request(
        &mut self,
        peer: PeerId,
        request: ChatWireRequest,
        channel: request_response::ResponseChannel<ChatWireResponse>,
    ) {
        if !self.paired_peers.contains(&peer) {
            self.respond_chat(channel, false, Some("peer is not paired".into()));
            return;
        }
        match request {
            ChatWireRequest::Message {
                envelope,
                inline_bytes,
            } => {
                let inline_b64 = inline_bytes
                    .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes));
                self.state_emit(&SyncEvent::ChatMessageReceived {
                    peer_id: peer.to_string(),
                    envelope,
                    inline_b64,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::FileChunk {
                message_id,
                conversation_id,
                chunk_index,
                total_chunks,
                data,
            } => {
                let data_b64 = base64::engine::general_purpose::STANDARD.encode(data);
                self.state_emit(&SyncEvent::ChatFileChunkReceived {
                    peer_id: peer.to_string(),
                    message_id,
                    conversation_id,
                    chunk_index,
                    total_chunks,
                    data_b64,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::GroupSync {
                conversation_id,
                title,
                member_peer_ids,
                created_at,
            } => {
                self.state_emit(&SyncEvent::ChatGroupSynced {
                    peer_id: peer.to_string(),
                    conversation_id,
                    title,
                    member_peer_ids,
                    created_at,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::ShareRevoked {
                share_id,
                conversation_id,
            } => {
                self.state_emit(&SyncEvent::ChatShareRevoked {
                    peer_id: peer.to_string(),
                    share_id,
                    conversation_id,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::ShareAccessChanged {
                share_id,
                conversation_id,
                access_mode,
            } => {
                self.state_emit(&SyncEvent::ChatShareAccessChanged {
                    peer_id: peer.to_string(),
                    share_id,
                    conversation_id,
                    access_mode,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::ScreenShareRequest {
                session_id,
                requester_name,
            } => {
                self.state_emit(&SyncEvent::ScreenShareRequested {
                    peer_id: peer.to_string(),
                    session_id,
                    requester_name,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::ScreenShareOffer {
                session_id,
                host_name,
                urls,
                width,
                height,
                fps,
            } => {
                self.state_emit(&SyncEvent::ScreenShareOffered {
                    peer_id: peer.to_string(),
                    session_id,
                    host_name,
                    urls,
                    width,
                    height,
                    fps,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::ScreenShareStop { session_id } => {
                self.state_emit(&SyncEvent::ScreenShareStopped {
                    peer_id: peer.to_string(),
                    session_id,
                });
                self.respond_chat(channel, true, None);
            }
            ChatWireRequest::ScreenShareSignal {
                session_id,
                kind,
                payload,
            } => {
                self.state_emit(&SyncEvent::ScreenShareSignal {
                    peer_id: peer.to_string(),
                    session_id,
                    kind,
                    payload,
                });
                self.respond_chat(channel, true, None);
            }
        }
    }

    fn handle_chat_response(
        &mut self,
        peer: PeerId,
        request_id: OutboundRequestId,
        response: ChatWireResponse,
    ) {
        let Some(ctx) = self.outbound_chat.remove(&request_id) else {
            return;
        };
        let ChatWireResponse::Ack { ok, error } = response;
        match ctx {
            OutboundChatContext::Message { message_id } => {
                if !ok {
                    self.emit_error(
                        ErrorCode::Network,
                        format!(
                            "Chat message {message_id} rejected by {peer}: {}",
                            error.as_deref().unwrap_or("unknown")
                        ),
                    );
                }
                self.state_emit(&SyncEvent::ChatDeliveryUpdated {
                    message_id,
                    peer_id: peer.to_string(),
                    delivered: ok,
                });
            }
            OutboundChatContext::FileHeader { key } => {
                if ok {
                    let message_id = key.0.clone();
                    self.state_emit(&SyncEvent::ChatDeliveryUpdated {
                        message_id,
                        peer_id: peer.to_string(),
                        delivered: true,
                    });
                    self.pump_next_file_chunk(key, 0);
                } else {
                    self.outbound_files.remove(&key);
                    self.state_emit(&SyncEvent::ChatTransferComplete {
                        message_id: key.0,
                        peer_id: peer.to_string(),
                        success: false,
                        error: error.or_else(|| Some("peer rejected file header".into())),
                    });
                }
            }
            OutboundChatContext::FileChunk {
                key,
                chunk_index,
                chunk_bytes,
            } => {
                if !ok {
                    self.outbound_files.remove(&key);
                    self.state_emit(&SyncEvent::ChatTransferComplete {
                        message_id: key.0,
                        peer_id: peer.to_string(),
                        success: false,
                        error: error.or_else(|| Some("peer rejected file chunk".into())),
                    });
                    return;
                }
                let next_step = if let Some(xfer) = self.outbound_files.get_mut(&key) {
                    xfer.sent_bytes = (xfer.sent_bytes + chunk_bytes).min(xfer.file_size);
                    let progress = (xfer.sent_bytes, xfer.file_size);
                    let next_chunk = chunk_index + 1;
                    let done = next_chunk >= xfer.total_chunks;
                    Some((progress, next_chunk, done))
                } else {
                    None
                };

                if let Some(((sent, total), next_chunk, done)) = next_step {
                    self.state_emit(&SyncEvent::ChatTransferProgress {
                        message_id: key.0.clone(),
                        peer_id: peer.to_string(),
                        transferred_bytes: sent,
                        total_bytes: total,
                    });
                    if done {
                        self.outbound_files.remove(&key);
                        self.state_emit(&SyncEvent::ChatTransferComplete {
                            message_id: key.0,
                            peer_id: peer.to_string(),
                            success: true,
                            error: None,
                        });
                    } else {
                        self.pump_next_file_chunk(key, next_chunk);
                    }
                }
            }
        }
    }

    fn handle_chat_outbound_failure(
        &mut self,
        peer: PeerId,
        request_id: OutboundRequestId,
        error: String,
    ) {
        let Some(ctx) = self.outbound_chat.remove(&request_id) else {
            return;
        };
        match ctx {
            OutboundChatContext::Message { message_id } => {
                self.emit_error(
                    ErrorCode::Network,
                    format!("Chat outbound failure to {peer} for {message_id}: {error}"),
                );
                self.state_emit(&SyncEvent::ChatDeliveryUpdated {
                    message_id,
                    peer_id: peer.to_string(),
                    delivered: false,
                });
            }
            OutboundChatContext::FileHeader { key }
            | OutboundChatContext::FileChunk { key, .. } => {
                self.outbound_files.remove(&key);
                self.state_emit(&SyncEvent::ChatTransferComplete {
                    message_id: key.0,
                    peer_id: peer.to_string(),
                    success: false,
                    error: Some(error),
                });
            }
        }
    }

    fn send_chat_message(
        &mut self,
        target_peers: Vec<String>,
        envelope: ChatEnvelope,
        inline_bytes: Option<&[u8]>,
    ) {
        let mut sent_any = false;
        for raw_id in target_peers {
            let Ok(peer) = raw_id.parse::<PeerId>() else {
                continue;
            };
            if peer == self.local_peer_id || !self.paired_peers.contains(&peer) {
                continue;
            }
            if !self.swarm.is_connected(&peer) {
                let _ = self.swarm.dial(peer);
                continue;
            }
            let req_id = self.swarm.behaviour_mut().chat.send_request(
                &peer,
                ChatWireRequest::Message {
                    envelope: Box::new(envelope.clone()),
                    inline_bytes: inline_bytes.map(<[u8]>::to_vec),
                },
            );
            self.outbound_chat.insert(
                req_id,
                OutboundChatContext::Message {
                    message_id: envelope.message_id.clone(),
                },
            );
            sent_any = true;
        }
        if !sent_any {
            self.state_emit(&SyncEvent::ChatDeliveryUpdated {
                message_id: envelope.message_id,
                peer_id: String::new(),
                delivered: false,
            });
        }
    }

    fn send_group_sync(
        &mut self,
        target_peers: Vec<String>,
        conversation_id: &str,
        title: &str,
        member_peer_ids: &[String],
        created_at: i64,
    ) {
        for raw_id in target_peers {
            let Ok(peer) = raw_id.parse::<PeerId>() else {
                continue;
            };
            if peer == self.local_peer_id
                || !self.paired_peers.contains(&peer)
                || !self.swarm.is_connected(&peer)
            {
                continue;
            }
            self.swarm.behaviour_mut().chat.send_request(
                &peer,
                ChatWireRequest::GroupSync {
                    conversation_id: conversation_id.to_string(),
                    title: title.to_string(),
                    member_peer_ids: member_peer_ids.to_owned(),
                    created_at,
                },
            );
        }
    }

    fn send_share_revoked(
        &mut self,
        target_peers: Vec<String>,
        share_id: &str,
        conversation_id: &str,
    ) {
        for raw_id in target_peers {
            let Ok(peer) = raw_id.parse::<PeerId>() else {
                continue;
            };
            if peer == self.local_peer_id
                || !self.paired_peers.contains(&peer)
                || !self.swarm.is_connected(&peer)
            {
                continue;
            }
            self.swarm.behaviour_mut().chat.send_request(
                &peer,
                ChatWireRequest::ShareRevoked {
                    share_id: share_id.to_string(),
                    conversation_id: conversation_id.to_string(),
                },
            );
        }
    }

    fn send_share_access_changed(
        &mut self,
        target_peers: Vec<String>,
        share_id: &str,
        conversation_id: &str,
        access_mode: &str,
    ) {
        for raw_id in target_peers {
            let Ok(peer) = raw_id.parse::<PeerId>() else {
                continue;
            };
            if peer == self.local_peer_id
                || !self.paired_peers.contains(&peer)
                || !self.swarm.is_connected(&peer)
            {
                continue;
            }
            self.swarm.behaviour_mut().chat.send_request(
                &peer,
                ChatWireRequest::ShareAccessChanged {
                    share_id: share_id.to_string(),
                    conversation_id: conversation_id.to_string(),
                    access_mode: access_mode.to_string(),
                },
            );
        }
    }

    fn send_screen_share_request(&mut self, peer_id: &str, session_id: &str, requester_name: &str) {
        let Ok(peer) = peer_id.parse::<PeerId>() else {
            return;
        };
        if peer == self.local_peer_id
            || !self.paired_peers.contains(&peer)
            || !self.swarm.is_connected(&peer)
        {
            return;
        }
        self.swarm.behaviour_mut().chat.send_request(
            &peer,
            ChatWireRequest::ScreenShareRequest {
                session_id: session_id.to_string(),
                requester_name: requester_name.to_string(),
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn send_screen_share_offer(
        &mut self,
        peer_id: &str,
        session_id: &str,
        host_name: &str,
        urls: Vec<String>,
        width: u32,
        height: u32,
        fps: u8,
    ) {
        let Ok(peer) = peer_id.parse::<PeerId>() else {
            return;
        };
        if peer == self.local_peer_id
            || !self.paired_peers.contains(&peer)
            || !self.swarm.is_connected(&peer)
        {
            return;
        }
        self.swarm.behaviour_mut().chat.send_request(
            &peer,
            ChatWireRequest::ScreenShareOffer {
                session_id: session_id.to_string(),
                host_name: host_name.to_string(),
                urls,
                width,
                height,
                fps,
            },
        );
    }

    fn send_screen_share_stop(&mut self, peer_id: &str, session_id: &str) {
        let Ok(peer) = peer_id.parse::<PeerId>() else {
            return;
        };
        if peer == self.local_peer_id
            || !self.paired_peers.contains(&peer)
            || !self.swarm.is_connected(&peer)
        {
            return;
        }
        self.swarm.behaviour_mut().chat.send_request(
            &peer,
            ChatWireRequest::ScreenShareStop {
                session_id: session_id.to_string(),
            },
        );
    }

    fn send_screen_share_signal(
        &mut self,
        peer_id: &str,
        session_id: &str,
        kind: &str,
        payload: &str,
    ) {
        let Ok(peer) = peer_id.parse::<PeerId>() else {
            return;
        };
        if peer == self.local_peer_id
            || !self.paired_peers.contains(&peer)
            || !self.swarm.is_connected(&peer)
        {
            return;
        }
        self.swarm.behaviour_mut().chat.send_request(
            &peer,
            ChatWireRequest::ScreenShareSignal {
                session_id: session_id.to_string(),
                kind: kind.to_string(),
                payload: payload.to_string(),
            },
        );
    }

    fn send_chat_file(
        &mut self,
        target_peers: Vec<String>,
        envelope: ChatEnvelope,
        source_path: &std::path::Path,
    ) {
        let Some(meta) = envelope.file_meta.clone() else {
            self.state_emit(&SyncEvent::ChatTransferComplete {
                message_id: envelope.message_id,
                peer_id: String::new(),
                success: false,
                error: Some("missing file metadata".into()),
            });
            return;
        };

        let mut started_any = false;
        for raw_id in target_peers {
            let Ok(peer) = raw_id.parse::<PeerId>() else {
                continue;
            };
            if peer == self.local_peer_id || !self.paired_peers.contains(&peer) {
                continue;
            }
            if !self.swarm.is_connected(&peer) {
                let _ = self.swarm.dial(peer);
                continue;
            }
            let key = (envelope.message_id.clone(), peer);
            self.outbound_files.insert(
                key.clone(),
                OutboundFileTransfer {
                    message_id: envelope.message_id.clone(),
                    conversation_id: envelope.conversation_id.clone(),
                    source_path: source_path.to_path_buf(),
                    file_size: meta.file_size,
                    total_chunks: meta.total_chunks,
                    chunk_size: meta.chunk_size,
                    sent_bytes: 0,
                },
            );
            let req_id = self.swarm.behaviour_mut().chat.send_request(
                &peer,
                ChatWireRequest::Message {
                    envelope: Box::new(envelope.clone()),
                    inline_bytes: None,
                },
            );
            self.outbound_chat
                .insert(req_id, OutboundChatContext::FileHeader { key });
            started_any = true;
        }
        if !started_any {
            self.state_emit(&SyncEvent::ChatTransferComplete {
                message_id: envelope.message_id,
                peer_id: String::new(),
                success: false,
                error: Some("no connected target peers".into()),
            });
        }
    }

    fn pump_next_file_chunk(&mut self, key: (String, PeerId), chunk_index: u32) {
        let Some(xfer) = self.outbound_files.get(&key) else {
            return;
        };
        if xfer.total_chunks == 0 {
            let peer = key.1;
            let message_id = key.0.clone();
            self.outbound_files.remove(&key);
            self.state_emit(&SyncEvent::ChatTransferComplete {
                message_id,
                peer_id: peer.to_string(),
                success: true,
                error: None,
            });
            return;
        }

        let offset = u64::from(chunk_index) * u64::from(xfer.chunk_size);
        let read_result = std::fs::File::open(&xfer.source_path).and_then(|mut file| {
            file.seek(SeekFrom::Start(offset))?;
            let remaining = usize::try_from(xfer.file_size.saturating_sub(offset))
                .unwrap_or(xfer.chunk_size as usize);
            let to_read = remaining.min(xfer.chunk_size as usize);
            let mut buf = vec![0u8; to_read];
            file.read_exact(&mut buf)?;
            Ok(buf)
        });

        let data = match read_result {
            Ok(data) => data,
            Err(error) => {
                let peer = key.1;
                let message_id = key.0.clone();
                self.outbound_files.remove(&key);
                self.state_emit(&SyncEvent::ChatTransferComplete {
                    message_id,
                    peer_id: peer.to_string(),
                    success: false,
                    error: Some(format!("read chunk {chunk_index} failed: {error}")),
                });
                return;
            }
        };

        let chunk_bytes = data.len() as u64;
        let peer = key.1;
        let req_id = self.swarm.behaviour_mut().chat.send_request(
            &peer,
            ChatWireRequest::FileChunk {
                message_id: xfer.message_id.clone(),
                conversation_id: xfer.conversation_id.clone(),
                chunk_index,
                total_chunks: xfer.total_chunks,
                data,
            },
        );
        self.outbound_chat.insert(
            req_id,
            OutboundChatContext::FileChunk {
                key,
                chunk_index,
                chunk_bytes,
            },
        );
    }
}

/// Hands out a distinct value for each pairing message we publish.
fn next_nonce() -> u64 {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Convert a register value into the platform-facing payload.
fn clipboard_value_payload(value: &ClipboardValue) -> Option<SyncItemContent> {
    match value {
        ClipboardValue::Text(text) => Some(SyncItemContent {
            content_type: "text/plain;charset=utf-8".into(),
            value: Some(base64::engine::general_purpose::STANDARD.encode(text.as_bytes())),
        }),
        ClipboardValue::Binary { mime, data } => Some(SyncItemContent {
            content_type: mime.clone(),
            value: Some(data.clone()),
        }),
        ClipboardValue::Unavailable => None,
    }
}

/// Extract the shareable value from an item serialized by a platform shell.
///
/// Text wins over images (see `handle_command`). `None` means the payload is
/// nothing this protocol can ship, so callers must skip it instead of clearing
/// the peer's clipboard.
fn portable_value_from_json(json: &str) -> Option<ClipboardValue> {
    let item: SyncItem = serde_json::from_str(json).ok()?;
    let text = item.contents.iter().find(|content| {
        matches!(
            content.content_type.as_str(),
            "text/plain" | "text/plain;charset=utf-8" | "public.utf8-plain-text"
        )
    });
    if let Some(encoded) = text.and_then(|content| content.value.as_deref())
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
        && let Ok(text) = String::from_utf8(bytes)
        && !text.is_empty()
    {
        return Some(ClipboardValue::Text(text));
    }

    let image = item
        .contents
        .iter()
        .find(|content| matches!(content.content_type.as_str(), "image/png" | "public.png"))?;
    Some(ClipboardValue::Binary {
        mime: register::SHAREABLE_IMAGE_MIME.into(),
        data: image.value.clone()?,
    })
}

/// Port to listen on. Overridable so two instances can run side by side — the
/// production app already owns the default one on a machine under test.
fn listen_port() -> u16 {
    std::env::var("MANIS_POCKET_SYNC_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(LISTEN_PORT)
}

/// The shared state, even if a previous holder panicked while holding the lock. The
/// contents are plain data, so a poisoned lock is still usable and taking the app
/// down over it would lose the sync session.
fn lock_state(state: &SharedState) -> std::sync::MutexGuard<'_, SyncState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn pairing_pin(session_id: &str, local: &PeerId, remote: &PeerId) -> String {
    let mut peers = [local.to_string(), remote.to_string()];
    peers.sort();
    let mut hash = Sha256::new();
    hash.update(b"manis-pocket-pairing-v2");
    hash.update(session_id.as_bytes());
    hash.update(peers[0].as_bytes());
    hash.update(peers[1].as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&digest[..4]);
    let value = u32::from_be_bytes(bytes) % 1_000_000;
    format!("{value:06}")
}

/// Check whether `addr` matches one of our own listen addresses.
/// Strips `/p2p/PEERID` suffix before comparing, since mDNS may append it.
fn is_own_addr(addr: &libp2p::Multiaddr, local_addrs: &HashSet<String>) -> bool {
    let addr_str = addr.to_string();
    let transport_addr = match addr_str.find("/p2p/") {
        Some(pos) => &addr_str[..pos],
        None => &addr_str,
    };
    local_addrs.contains(transport_addr)
}

fn parse_host_port_to_multiaddr(input: &str) -> String {
    let input = input.trim();
    if let Some(rest) = input.strip_prefix('[')
        && let Some(bracket_end) = rest.find("]:")
    {
        let host = &rest[..bracket_end];
        let port = &rest[bracket_end + 2..];
        return format!("/ip6/{host}/tcp/{port}");
    }
    if let Some(colon) = input.rfind(':') {
        let host = &input[..colon];
        let port = &input[colon + 1..];
        if host.parse::<std::net::Ipv4Addr>().is_ok() {
            return format!("/ip4/{host}/tcp/{port}");
        }
        return format!("/dns4/{host}/tcp/{port}");
    }
    if input.parse::<std::net::Ipv4Addr>().is_ok() {
        return format!("/ip4/{input}/tcp/{LISTEN_PORT}");
    }
    if input.parse::<std::net::Ipv6Addr>().is_ok() {
        return format!("/ip6/{input}/tcp/{LISTEN_PORT}");
    }
    input.to_string()
}

fn strip_p2p_protocol(addr: &Multiaddr) -> Multiaddr {
    let mut out = Multiaddr::empty();
    for proto in addr {
        if matches!(proto, Protocol::P2p(_)) {
            break;
        }
        out.push(proto);
    }
    out
}

fn parse_transport_addr(raw: &str) -> Option<Multiaddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        parse_host_port_to_multiaddr(trimmed)
    };
    let parsed = normalized.parse::<Multiaddr>().ok()?;
    let stripped = strip_p2p_protocol(&parsed);
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
}

/// Converts a verbose libp2p [`libp2p::swarm::DialError`] into a short,
/// user-readable summary instead of dumping nested Rust `Debug` trees into UI.
fn summarize_dial_error(error: &libp2p::swarm::DialError) -> String {
    let raw = format!("{error:?}");
    if raw.contains("ConnectionRefused") {
        "对端未就绪（连接被拒绝）".to_string()
    } else if raw.contains("TimedOut") {
        "连接超时，请检查局域网或防火墙".to_string()
    } else if raw.contains("WrongPeerId") {
        "对端设备标识不匹配".to_string()
    } else if raw.contains("LocalPeerId") {
        "跳过本机地址".to_string()
    } else if raw.contains("NoAddresses") {
        "未找到可用网络地址".to_string()
    } else {
        "连接对端失败".to_string()
    }
}

/// Returns true for RFC 2544 benchmarking addresses (`198.18.0.0/15`), which
/// proxy TUN stacks (mihomo/Clash/Surge/Manis) assign as host-local fake-IP
/// interfaces (`198.18.0.1`) that are identical across machines and unroutable.
fn is_fake_ip_tun_ipv4(ip: std::net::Ipv4Addr) -> bool {
    matches!(ip.octets(), [198, 18 | 19, ..])
}

fn is_fake_ip_tun_multiaddr(addr: &Multiaddr) -> bool {
    addr.iter()
        .any(|proto| matches!(proto, Protocol::Ip4(ip) if is_fake_ip_tun_ipv4(ip)))
}

fn multiaddr_route_rank(addr: &Multiaddr) -> (u8, String) {
    let mut rank = 5u8;
    for proto in addr {
        match proto {
            Protocol::Ip4(ip) => {
                if ip.is_unspecified() || ip.is_link_local() || is_fake_ip_tun_ipv4(ip) {
                    rank = 9;
                } else if ip.is_loopback() {
                    rank = 8;
                } else {
                    rank = match ip.octets() {
                        [192, 168, ..] => 1,
                        [172, b, ..] if (16..=31).contains(&b) => 2,
                        [10, ..] => 3,
                        _ => 4,
                    };
                }
                break;
            }
            Protocol::Ip6(ip) => {
                rank = if ip.is_loopback() || ip.is_unspecified() {
                    8
                } else {
                    6
                };
                break;
            }
            _ => {}
        }
    }
    (rank, addr.to_string())
}

/// Merges and prioritizes a peer's multi-NIC transport addresses.
///
/// When `replace_stale` is true (e.g. fresh `Identify` list after connecting),
/// old unreachable addresses are pruned and replaced by `[active, ...fresh]`.
fn merge_peer_multiaddrs(
    active: Option<&Multiaddr>,
    existing: &[Multiaddr],
    fresh: &[Multiaddr],
    replace_stale: bool,
) -> Vec<Multiaddr> {
    let mut raw: Vec<Multiaddr> = Vec::new();
    let mut push_unique = |addr: &Multiaddr| {
        let clean = strip_p2p_protocol(addr);
        if clean.is_empty() {
            return;
        }
        // Drop unspecified (0.0.0.0), link-local (169.254.x.x), and proxy Fake-IP TUN (198.18.0.0/15).
        for proto in &clean {
            if let Protocol::Ip4(ip) = proto
                && (ip.is_unspecified() || ip.is_link_local() || is_fake_ip_tun_ipv4(ip))
            {
                return;
            }
        }
        if !raw.iter().any(|item| item == &clean) {
            raw.push(clean);
        }
    };

    if let Some(a) = active {
        push_unique(a);
    }
    if !replace_stale {
        for addr in existing {
            push_unique(addr);
        }
    }
    for addr in fresh {
        push_unique(addr);
    }

    // If any non-loopback address exists, drop loopback addresses so remote peers
    // never waste time probing 127.0.0.1. Keep loopback if it is the ONLY route (unit tests).
    let has_non_loopback = raw.iter().any(|addr| multiaddr_route_rank(addr).0 < 8);
    if has_non_loopback {
        raw.retain(|addr| multiaddr_route_rank(addr).0 < 8);
    }

    let active_clean = active.map(strip_p2p_protocol);
    raw.sort_by_key(|addr| {
        let is_active = active_clean.as_ref().is_some_and(|a| a == addr);
        let (rank, text) = multiaddr_route_rank(addr);
        (u8::from(!is_active), rank, text)
    });
    raw
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn failed_persistence_keeps_new_head_and_retries_before_reconciliation() {
        let directory =
            std::env::temp_dir().join(format!("clipboard-network-state-{}", uuid::Uuid::new_v4()));
        let path = directory.join("state.json");
        let state: SharedState = Arc::new(std::sync::Mutex::new(
            crate::state::SyncState::new("test", "test").unwrap(),
        ));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let key = Keypair::generate_ed25519();
            let (_, commands) = mpsc::unbounded_channel();
            let mut manager = NetworkManager::new_with_port_and_storage(
                commands,
                state.clone(),
                key,
                0,
                path.clone(),
            )
            .unwrap();
            manager.observe_local_clipboard(ClipboardValue::Text("new clipboard".into()));
            assert_eq!(
                manager.clipboard.head.as_ref().unwrap().value,
                ClipboardValue::Text("new clipboard".into())
            );
            assert!(!manager.clipboard_ready);
            assert!(manager.pending_persist);

            std::fs::create_dir(&directory).unwrap();
            manager.reconcile_all();
            assert!(manager.clipboard_ready);
            assert!(!manager.pending_persist);
            assert_eq!(
                register::load_register(&path, &manager.local_peer_id.to_string()).unwrap(),
                manager.clipboard
            );
        });
        drop(runtime);
        drop(state);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
    fn two_peers_exchange_chat_chunks_and_isolate_friend_clipboard() {
        use crate::{CHAT_FILE_CHUNK_BYTES, ChatFileMeta};
        use base64::Engine;
        use std::fmt::Write as _;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let dir =
            std::env::temp_dir().join(format!("manis-chat-loopback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let key_a = Keypair::generate_ed25519();
        let peer_a = PeerId::from(key_a.public());
        let key_b = Keypair::generate_ed25519();
        let peer_b = PeerId::from(key_b.public());

        let events_a: Arc<Mutex<Vec<SyncEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_b: Arc<Mutex<Vec<SyncEvent>>> = Arc::new(Mutex::new(Vec::new()));

        let state_a: SharedState = Arc::new(Mutex::new(
            crate::state::SyncState::new("MacBook", "dev-a").unwrap(),
        ));
        {
            let sink = events_a.clone();
            state_a
                .lock()
                .unwrap()
                .on_event
                .lock()
                .replace(Box::new(move |json| {
                    if let Ok(ev) = serde_json::from_str::<SyncEvent>(json) {
                        sink.lock().unwrap().push(ev);
                    }
                }));
        }
        let state_b: SharedState = Arc::new(Mutex::new(
            crate::state::SyncState::new("LinuxDesktop", "dev-b").unwrap(),
        ));
        {
            let sink = events_b.clone();
            state_b
                .lock()
                .unwrap()
                .on_event
                .lock()
                .replace(Box::new(move |json| {
                    if let Ok(ev) = serde_json::from_str::<SyncEvent>(json) {
                        sink.lock().unwrap().push(ev);
                    }
                }));
        }

        let sample_path = dir.join("payload.bin");
        let sample_bytes: Vec<u8> = (0usize..(CHAT_FILE_CHUNK_BYTES * 2 + 17_321))
            .map(|i| (i.wrapping_mul(31) ^ (i >> 5)) as u8)
            .collect();
        std::fs::write(&sample_path, &sample_bytes).unwrap();
        let expected_sha256: String = {
            let mut h = Sha256::new();
            h.update(&sample_bytes);
            let mut hex = String::with_capacity(64);
            for b in h.finalize() {
                let _ = write!(&mut hex, "{b:02x}");
            }
            hex
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (tx_a, rx_a) = mpsc::unbounded_channel();
            let (tx_b, rx_b) = mpsc::unbounded_channel();

            let mut net_a = NetworkManager::new_with_port_and_storage(
                rx_a,
                state_a.clone(),
                key_a,
                0,
                dir.join("a-state.json"),
            )
            .unwrap();
            let mut net_b = NetworkManager::new_with_port_and_storage(
                rx_b,
                state_b.clone(),
                key_b,
                0,
                dir.join("b-state.json"),
            )
            .unwrap();

            // Pre-pair A and B, with B marked as a Friend (clipboard sync disabled).
            net_a.set_initial_paired_peers(vec![peer_b.to_string()]);
            net_a.set_initial_clipboard_peers(vec![]);
            net_b.set_initial_paired_peers(vec![peer_a.to_string()]);
            net_b.set_initial_clipboard_peers(vec![]);

            let task_a = tokio::spawn(async move {
                net_a.run().await;
            });
            let task_b = tokio::spawn(async move {
                net_b.run().await;
            });

            // Wait for B to start listening on a TCP port.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut b_port = None;
            while Instant::now() < deadline {
                let port = events_b.lock().unwrap().iter().find_map(|ev| match ev {
                    SyncEvent::Listening { address } => address
                        .split("/tcp/")
                        .nth(1)
                        .and_then(|rest| rest.split('/').next())
                        .and_then(|p| p.parse::<u16>().ok()),
                    _ => None,
                });
                if let Some(p) = port {
                    b_port = Some(p);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let b_port = b_port.expect("peer B should acquire a listen port");

            // Connect A -> B over loopback.
            tx_a.send(SyncCommand::AddPeerAddress {
                address: format!("/ip4/127.0.0.1/tcp/{b_port}"),
            })
            .unwrap();

            let deadline = Instant::now() + Duration::from_secs(8);
            let mut connected = false;
            while Instant::now() < deadline {
                let is_connected = events_a.lock().unwrap().iter().any(|e| {
                    matches!(
                        e,
                        SyncEvent::PeerDiscovered { peer }
                            if peer.peer_id == peer_b.to_string() && peer.is_connected
                    )
                });
                if is_connected {
                    connected = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(connected, "peer A should connect to peer B");

            // 1) Friend trust tier blocks clipboard sync while connected.
            tx_a.send(SyncCommand::ObserveLocalClipboard {
                value: ClipboardValue::Text("secret-clipboard".into()),
            })
            .unwrap();

            // 2) Send group sync + text chat + multi-chunk file from A -> B.
            tx_a.send(SyncCommand::SendGroupSync {
                target_peers: vec![peer_b.to_string()],
                conversation_id: "grp:test-1".into(),
                title: "联调群".into(),
                member_peer_ids: vec![peer_a.to_string(), peer_b.to_string()],
                created_at: 1_700_000_000_000,
            })
            .unwrap();

            tx_a.send(SyncCommand::SendChatMessage {
                target_peers: vec![peer_b.to_string()],
                envelope: ChatEnvelope {
                    message_id: "msg-text-1".into(),
                    conversation_id: "grp:test-1".into(),
                    conversation_kind: "group".into(),
                    conversation_title: "联调群".into(),
                    member_peer_ids: vec![peer_a.to_string(), peer_b.to_string()],
                    sender_name: "MacBook".into(),
                    kind: "text".into(),
                    body: "hello from MacBook".into(),
                    file_meta: None,
                    share_meta: None,
                    created_at: 1_700_000_001_000,
                },
                inline_bytes: None,
            })
            .unwrap();

            let total_chunks = sample_bytes.len().div_ceil(CHAT_FILE_CHUNK_BYTES) as u32;
            tx_a.send(SyncCommand::SendChatFile {
                target_peers: vec![peer_b.to_string()],
                envelope: ChatEnvelope {
                    message_id: "msg-file-1".into(),
                    conversation_id: "grp:test-1".into(),
                    conversation_kind: "group".into(),
                    conversation_title: "联调群".into(),
                    member_peer_ids: vec![peer_a.to_string(), peer_b.to_string()],
                    sender_name: "MacBook".into(),
                    kind: "file_copy".into(),
                    body: "payload.bin".into(),
                    file_meta: Some(ChatFileMeta {
                        file_name: "payload.bin".into(),
                        file_size: sample_bytes.len() as u64,
                        sha256: expected_sha256.clone(),
                        total_chunks,
                        chunk_size: CHAT_FILE_CHUNK_BYTES as u32,
                    }),
                    share_meta: None,
                    created_at: 1_700_000_002_000,
                },
                source_path: sample_path.clone(),
            })
            .unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut all_delivered = false;
            while Instant::now() < deadline {
                let done = {
                    let evs_a = events_a.lock().unwrap();
                    let evs_b = events_b.lock().unwrap();
                    let file_done_a = evs_a.iter().any(|e| {
                        matches!(
                            e,
                            SyncEvent::ChatTransferComplete {
                                message_id,
                                success: true,
                                ..
                            } if message_id == "msg-file-1"
                        )
                    });
                    let got_group_b = evs_b.iter().any(|e| {
                        matches!(e, SyncEvent::ChatGroupSynced { conversation_id, .. } if conversation_id == "grp:test-1")
                    });
                    let got_text_b = evs_b.iter().any(|e| {
                        matches!(e, SyncEvent::ChatMessageReceived { envelope, .. } if envelope.message_id == "msg-text-1")
                    });
                    let chunk_count_b = evs_b
                        .iter()
                        .filter(|e| {
                            matches!(e, SyncEvent::ChatFileChunkReceived { message_id, .. } if message_id == "msg-file-1")
                        })
                        .count();
                    file_done_a && got_group_b && got_text_b && chunk_count_b == total_chunks as usize
                };
                if done {
                    all_delivered = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                all_delivered,
                "group sync, text chat, and all file chunks should be delivered"
            );

            // Reassemble chunks on B and verify exact byte equality.
            let mut chunks: Vec<(u32, Vec<u8>)> = events_b
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    SyncEvent::ChatFileChunkReceived {
                        message_id,
                        chunk_index,
                        data_b64,
                        ..
                    } if message_id == "msg-file-1" => {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(data_b64)
                            .ok()?;
                        Some((*chunk_index, bytes))
                    }
                    _ => None,
                })
                .collect();
            chunks.sort_by_key(|(idx, _)| *idx);
            let reassembled: Vec<u8> = chunks.into_iter().flat_map(|(_, b)| b).collect();
            assert_eq!(reassembled, sample_bytes);

            // Verify B NEVER received the clipboard update because it is a Friend.
            let leaked_clipboard = events_b
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, SyncEvent::CurrentClipboardReceived { .. }));
            assert!(
                !leaked_clipboard,
                "Friend peer must NOT receive automatic clipboard updates"
            );

            // Verify A received delivery ack for the text message.
            let text_acked = events_a.lock().unwrap().iter().any(|e| {
                matches!(
                    e,
                    SyncEvent::ChatDeliveryUpdated {
                        message_id,
                        delivered: true,
                        ..
                    } if message_id == "msg-text-1"
                )
            });
            assert!(text_acked, "text message should be ACKed by peer B");

            let _ = tx_a.send(SyncCommand::Shutdown);
            let _ = tx_b.send(SyncCommand::Shutdown);
            let _ = tokio::time::timeout(Duration::from_secs(2), task_a).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), task_b).await;
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_nic_route_book_prioritizes_active_lan_zerotier_and_prunes_stale() {
        assert_eq!(
            parse_host_port_to_multiaddr("10.0.0.10"),
            format!("/ip4/10.0.0.10/tcp/{LISTEN_PORT}")
        );
        let zt: Multiaddr = "/ip4/10.0.0.10/tcp/31774".parse().unwrap();
        let lan: Multiaddr = "/ip4/192.168.1.10/tcp/31774".parse().unwrap();
        let dead_old: Multiaddr = "/ip4/192.168.99.99/tcp/31774".parse().unwrap();
        let lo: Multiaddr = "/ip4/127.0.0.1/tcp/31774".parse().unwrap();

        // Without active route: LAN (192.168.*) comes ahead of overlay VPN (10.*), loopback dropped.
        let ordered = merge_peer_multiaddrs(
            None,
            std::slice::from_ref(&dead_old),
            &[lo, zt.clone(), lan.clone()],
            false,
        );
        assert_eq!(ordered[0], lan);
        assert!(ordered.contains(&zt));
        assert!(!ordered.iter().any(|a| a.to_string().contains("127.0.0.1")));

        // Once overlay VPN connects and Identify refreshes listen_addrs, it is promoted first
        // and the dead stale 192.168.99.99 NIC is pruned!
        let refreshed = merge_peer_multiaddrs(
            Some(&zt),
            std::slice::from_ref(&dead_old),
            &[lan.clone(), zt.clone()],
            true,
        );
        assert_eq!(refreshed[0], zt);
        assert_eq!(refreshed[1], lan);
        assert!(!refreshed.contains(&dead_old));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn multi_nic_failover_connects_and_honors_manual_disconnect() {
        let state_a: SharedState = Arc::new(std::sync::Mutex::new(
            crate::state::SyncState::new("MacBook", "mac-fn").unwrap(),
        ));
        let state_b: SharedState = Arc::new(std::sync::Mutex::new(
            crate::state::SyncState::new("LinuxDesktop", "linux-fn").unwrap(),
        ));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let key_a = Keypair::generate_ed25519();
            let key_b = Keypair::generate_ed25519();
            let peer_a = PeerId::from(key_a.public());
            let peer_b = PeerId::from(key_b.public());

            let events_a = Arc::new(std::sync::Mutex::new(Vec::<SyncEvent>::new()));
            let events_a_cb = events_a.clone();
            state_a
                .lock()
                .unwrap()
                .on_event
                .lock()
                .replace(Box::new(move |json| {
                    if let Ok(ev) = serde_json::from_str::<SyncEvent>(json) {
                        events_a_cb.lock().unwrap().push(ev);
                    }
                }));
            let b_addr = Arc::new(std::sync::Mutex::new(None::<String>));
            let b_addr_cb = b_addr.clone();
            state_b
                .lock()
                .unwrap()
                .on_event
                .lock()
                .replace(Box::new(move |json| {
                    if let Ok(SyncEvent::Listening { address }) = serde_json::from_str(json)
                        && address.starts_with("/ip4/")
                    {
                        let mut slot = b_addr_cb.lock().unwrap();
                        if !address.contains("/127.0.0.1/") || slot.is_none() {
                            *slot = Some(address);
                        }
                    }
                }));

            let (tx_a, rx_a) = mpsc::unbounded_channel();
            let (tx_b, rx_b) = mpsc::unbounded_channel();
            let mut net_a = NetworkManager::new_with_port(rx_a, state_a.clone(), key_a, 0).unwrap();
            let mut net_b = NetworkManager::new_with_port(rx_b, state_b.clone(), key_b, 0).unwrap();
            net_a.set_initial_paired_peers(vec![peer_b.to_string()]);
            net_b.set_initial_paired_peers(vec![peer_a.to_string()]);
            // Disable auto-connect on both so mDNS cannot beat our explicit multi-NIC ConnectPeer probe.
            net_a.set_initial_peer_routes(vec![(peer_b.to_string(), None, Vec::new(), false)]);
            net_b.set_initial_peer_routes(vec![(peer_a.to_string(), None, Vec::new(), false)]);

            let task_a = tokio::spawn(async move {
                net_a.run().await;
            });
            let task_b = tokio::spawn(async move {
                net_b.run().await;
            });

            // Wait briefly so non-loopback Listening addresses arrive if present.
            tokio::time::sleep(Duration::from_millis(150)).await;
            let listen_b = loop {
                if let Some(a) = b_addr.lock().unwrap().clone() {
                    break a;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };

            // Give Peer A a dead first NIC (port 1 on the same IP -> instant ECONNREFUSED)
            // plus the real listening address of Peer B. Port "1" sorts before any ephemeral port,
            // so NIC #1 is probed first and MUST fail over automatically to NIC #2.
            let ip_part = listen_b.split('/').nth(2).unwrap_or("127.0.0.1");
            let dead_nic = format!("/ip4/{ip_part}/tcp/1");
            tx_a.send(SyncCommand::ConnectPeer {
                peer_id: peer_b.to_string(),
                addresses: vec![dead_nic.clone(), listen_b.clone()],
            })
            .unwrap();

            let deadline = Instant::now() + Duration::from_secs(8);
            let mut connected_and_pruned = false;
            while Instant::now() < deadline {
                if events_a.lock().unwrap().iter().any(|ev| {
                    matches!(
                        ev,
                        SyncEvent::PeerRouteUpdated {
                            peer_id,
                            display_name,
                            active_addr: Some(active),
                            addresses,
                        } if peer_id == &peer_b.to_string()
                            && !display_name.is_empty()
                            && active != &dead_nic
                            && !addresses.contains(&dead_nic)
                    )
                }) {
                    connected_and_pruned = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            assert!(
                connected_and_pruned,
                "Peer A must automatically fail over from dead NIC to live NIC and prune dead NIC: {:?}",
                events_a.lock().unwrap()
            );

            // Manual Bluetooth-style DisconnectPeer must close the link and emit is_connected=false.
            tx_a.send(SyncCommand::DisconnectPeer {
                peer_id: peer_b.to_string(),
            })
            .unwrap();
            let disc_deadline = Instant::now() + Duration::from_secs(4);
            let mut saw_disconnected = false;
            while Instant::now() < disc_deadline {
                if events_a.lock().unwrap().iter().any(|ev| {
                    matches!(
                        ev,
                        SyncEvent::PeerDiscovered { peer }
                            if peer.peer_id == peer_b.to_string() && !peer.is_connected
                    )
                }) {
                    saw_disconnected = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            assert!(
                saw_disconnected,
                "DisconnectPeer must disconnect immediately"
            );

            let _ = tx_a.send(SyncCommand::Shutdown);
            let _ = tx_b.send(SyncCommand::Shutdown);
            let _ = tokio::time::timeout(Duration::from_secs(2), task_a).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), task_b).await;
        });
    }

    #[test]
    fn merge_peer_multiaddrs_drops_proxy_fake_ip_tun_addresses() {
        let fresh: Vec<Multiaddr> = [
            "/ip4/198.18.0.1/tcp/31774",
            "/ip4/198.19.255.254/tcp/31774",
            "/ip4/10.0.0.10/tcp/31774",
            "/ip4/192.168.1.10/tcp/31774",
            "/ip4/127.0.0.1/tcp/31774",
        ]
        .iter()
        .map(|s| s.parse().unwrap())
        .collect();
        let merged = merge_peer_multiaddrs(None, &[], &fresh, true);
        let texts: Vec<String> = merged.iter().map(ToString::to_string).collect();
        assert_eq!(
            texts,
            vec![
                "/ip4/192.168.1.10/tcp/31774".to_string(),
                "/ip4/10.0.0.10/tcp/31774".to_string(),
            ]
        );
    }
}
