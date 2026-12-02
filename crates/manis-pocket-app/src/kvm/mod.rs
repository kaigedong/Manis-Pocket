//! Built-in native P2P Software KVM (keyboard & mouse sharing) engine.
//!
//! Inspired by `lan-mouse`, Manis Pocket uses zero-permission native OS protocols
//! whenever available and strictly isolates control to paired `SelfDevice` peers:
//! - **macOS**: CoreGraphics `CGEventTap` (true hardware mouse deltas, drag, scroll,
//!   keyboard) with peer-readiness gating, virtual return-edge detection, and
//!   double-Esc / heartbeat-timeout auto-release so the cursor can never freeze.
//! - **Linux (Wayland — Hyprland / Omarchy / Sway / wlroots)**: Zero-permission
//!   `zwlr_virtual_pointer_v1` + `zwp_virtual_keyboard_v1` injection and
//!   `zwlr_layer_shell_v1` + `zwp_pointer_constraints_v1` + `zwp_relative_pointer_v1`
//!   1px edge capture (bidirectional Linux ↔ macOS, no `/dev/uinput` or root needed!).
//!   Falls back automatically to X11 `XTest` (also zero-permission) and finally
//!   `/dev/uinput`.
//! - **Windows**: Win32 `user32.dll` (`GetCursorPos` / `SendInput`) with peer-readiness
//!   gating and safe release.

pub(crate) mod keymap;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::collab::{KvmEdge, KvmPeerEntry};

const FRAME_MAGIC: [u8; 4] = *b"MPK1";
const TAG_ENTER: u8 = 1;
const TAG_LEAVE: u8 = 2;
const TAG_MOUSE_MOVE: u8 = 3;
const TAG_MOUSE_BUTTON: u8 = 4;
const TAG_MOUSE_SCROLL: u8 = 5;
const TAG_KEY: u8 = 6;
const TAG_PING: u8 = 7;
const TAG_PONG: u8 = 8;

/// Maximum age of a peer's `Pong { ready: true }` heartbeat before we refuse
/// (or automatically release) cursor capture.
pub(crate) const PEER_READY_TTL: Duration = Duration::from_secs(3);

/// Compact wire event exchanged between paired `SelfDevice` peers over UDP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum KvmEvent {
    Enter {
        edge: KvmEdge,
        rel_pos: f32,
    },
    Leave,
    MouseMove {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    MouseScroll {
        dx: i16,
        dy: i16,
    },
    /// Universal Linux evdev `KEY_*` scancode + pressed state.
    Key {
        code: u16,
        pressed: bool,
    },
    Ping,
    /// Readiness heartbeat reply (`ready == true` means remote input injector is active).
    Pong {
        ready: bool,
    },
}

impl KvmEvent {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(16);
        buf.extend_from_slice(&FRAME_MAGIC);
        match *self {
            Self::Enter { edge, rel_pos } => {
                buf.push(TAG_ENTER);
                buf.push(edge_to_byte(edge));
                buf.extend_from_slice(&rel_pos.clamp(0.0, 1.0).to_le_bytes());
            }
            Self::Leave => {
                buf.push(TAG_LEAVE);
            }
            Self::MouseMove { dx, dy } => {
                buf.push(TAG_MOUSE_MOVE);
                buf.extend_from_slice(&dx.to_le_bytes());
                buf.extend_from_slice(&dy.to_le_bytes());
            }
            Self::MouseButton { button, pressed } => {
                buf.push(TAG_MOUSE_BUTTON);
                buf.push(button);
                buf.push(u8::from(pressed));
            }
            Self::MouseScroll { dx, dy } => {
                buf.push(TAG_MOUSE_SCROLL);
                buf.extend_from_slice(&dx.to_le_bytes());
                buf.extend_from_slice(&dy.to_le_bytes());
            }
            Self::Key { code, pressed } => {
                buf.push(TAG_KEY);
                buf.extend_from_slice(&code.to_le_bytes());
                buf.push(u8::from(pressed));
            }
            Self::Ping => {
                buf.push(TAG_PING);
            }
            Self::Pong { ready } => {
                buf.push(TAG_PONG);
                buf.push(u8::from(ready));
            }
        }
        buf
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 5 || bytes[..4] != FRAME_MAGIC {
            return None;
        }
        match bytes[4] {
            TAG_ENTER if bytes.len() >= 10 => {
                let edge = byte_to_edge(bytes[5])?;
                let rel_pos = f32::from_le_bytes(bytes[6..10].try_into().ok()?).clamp(0.0, 1.0);
                Some(Self::Enter { edge, rel_pos })
            }
            TAG_LEAVE => Some(Self::Leave),
            TAG_MOUSE_MOVE if bytes.len() >= 13 => {
                let dx = i32::from_le_bytes(bytes[5..9].try_into().ok()?);
                let dy = i32::from_le_bytes(bytes[9..13].try_into().ok()?);
                Some(Self::MouseMove { dx, dy })
            }
            TAG_MOUSE_BUTTON if bytes.len() >= 7 => Some(Self::MouseButton {
                button: bytes[5],
                pressed: bytes[6] != 0,
            }),
            TAG_MOUSE_SCROLL if bytes.len() >= 9 => {
                let dx = i16::from_le_bytes(bytes[5..7].try_into().ok()?);
                let dy = i16::from_le_bytes(bytes[7..9].try_into().ok()?);
                Some(Self::MouseScroll { dx, dy })
            }
            TAG_KEY if bytes.len() >= 8 => {
                let code = u16::from_le_bytes(bytes[5..7].try_into().ok()?);
                Some(Self::Key {
                    code,
                    pressed: bytes[7] != 0,
                })
            }
            TAG_PING => Some(Self::Ping),
            TAG_PONG if bytes.len() >= 6 => Some(Self::Pong {
                ready: bytes[5] != 0,
            }),
            _ => None,
        }
    }
}

fn edge_to_byte(edge: KvmEdge) -> u8 {
    match edge {
        KvmEdge::Disabled => 0,
        KvmEdge::Left => 1,
        KvmEdge::Right => 2,
        KvmEdge::Top => 3,
        KvmEdge::Bottom => 4,
    }
}

fn byte_to_edge(raw: u8) -> Option<KvmEdge> {
    match raw {
        1 => Some(KvmEdge::Left),
        2 => Some(KvmEdge::Right),
        3 => Some(KvmEdge::Top),
        4 => Some(KvmEdge::Bottom),
        _ => None,
    }
}

/// Returns the opposite edge on the receiving machine when crossing `edge`.
#[allow(dead_code)]
pub(crate) fn opposite_edge(edge: KvmEdge) -> KvmEdge {
    match edge {
        KvmEdge::Left => KvmEdge::Right,
        KvmEdge::Right => KvmEdge::Left,
        KvmEdge::Top => KvmEdge::Bottom,
        KvmEdge::Bottom => KvmEdge::Top,
        KvmEdge::Disabled => KvmEdge::Disabled,
    }
}

/// Allowed paired `SelfDevice` endpoints and screen-edge mapping.
#[derive(Clone, Debug, Default)]
pub(crate) struct KvmTopology {
    #[allow(dead_code)]
    pub(crate) port: u16,
    pub(crate) edge_targets: HashMap<KvmEdge, (String, SocketAddr)>,
    pub(crate) allowed_ips: HashSet<IpAddr>,
}

impl KvmTopology {
    /// Builds an authenticated KVM topology strictly from `is_self_device` peers.
    pub(crate) fn from_entries(port: u16, entries: &[KvmPeerEntry]) -> Self {
        let mut edge_targets = HashMap::new();
        let mut allowed_ips = HashSet::new();
        for entry in entries {
            if !entry.is_self_device {
                continue;
            }
            let Some(raw_host) = entry.host.as_deref() else {
                continue;
            };
            let Ok(ip) = raw_host.trim().parse::<Ipv4Addr>() else {
                continue;
            };
            allowed_ips.insert(IpAddr::V4(ip));
            if entry.edge != KvmEdge::Disabled {
                edge_targets.insert(
                    entry.edge,
                    (
                        entry.display_name.clone(),
                        SocketAddr::new(IpAddr::V4(ip), port),
                    ),
                );
            }
        }
        Self {
            port,
            edge_targets,
            allowed_ips,
        }
    }

    pub(crate) fn allows_source(&self, addr: SocketAddr) -> bool {
        self.allowed_ips.contains(&addr.ip())
    }
}

/// Shared peer readiness + remote-leave coordination between RX, heartbeat, and TX capture threads.
#[derive(Default)]
pub(crate) struct SharedPeerHealth {
    /// Timestamp of last `Pong { ready: true }` per remote IP.
    ready_peers: Mutex<HashMap<IpAddr, Instant>>,
    /// Timestamp of last `Pong { ready: false }` per remote IP (for clear UI diagnostics).
    not_ready_peers: Mutex<HashMap<IpAddr, Instant>>,
    /// Set by RX whenever the active remote peer sends `KvmEvent::Leave`.
    leave_requested: AtomicBool,
}

impl SharedPeerHealth {
    pub(crate) fn mark_pong(&self, ip: IpAddr, ready: bool) {
        let now = Instant::now();
        if ready {
            if let Ok(mut map) = self.ready_peers.lock() {
                map.insert(ip, now);
            }
            if let Ok(mut map) = self.not_ready_peers.lock() {
                map.remove(&ip);
            }
        } else {
            if let Ok(mut map) = self.ready_peers.lock() {
                map.remove(&ip);
            }
            if let Ok(mut map) = self.not_ready_peers.lock() {
                map.insert(ip, now);
            }
        }
    }

    pub(crate) fn is_peer_ready(&self, ip: IpAddr) -> bool {
        self.ready_peers
            .lock()
            .ok()
            .and_then(|map| map.get(&ip).copied())
            .is_some_and(|seen| seen.elapsed() <= PEER_READY_TTL)
    }

    #[allow(dead_code)]
    pub(crate) fn is_peer_not_ready(&self, ip: IpAddr) -> bool {
        self.not_ready_peers
            .lock()
            .ok()
            .and_then(|map| map.get(&ip).copied())
            .is_some_and(|seen| seen.elapsed() <= PEER_READY_TTL)
    }

    pub(crate) fn request_leave(&self) {
        self.leave_requested.store(true, Ordering::Release);
    }

    pub(crate) fn take_leave_request(&self) -> bool {
        self.leave_requested.swap(false, Ordering::AcqRel)
    }
}

/// Tracks virtual cursor displacement on the remote screen so the user can always
/// smoothly return to the local screen by sweeping back across the entry edge.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VirtualReturnTracker {
    entry_edge: KvmEdge,
    x: f64,
    y: f64,
}

impl VirtualReturnTracker {
    pub(crate) fn new(entry_edge: KvmEdge) -> Self {
        Self {
            entry_edge,
            x: 0.0,
            y: 0.0,
        }
    }

    /// Updates virtual displacement and returns `true` when the user sweeps back past
    /// the entry boundary (`-8.0` px hysteresis).
    pub(crate) fn update(&mut self, dx: f64, dy: f64) -> bool {
        self.x += dx;
        self.y += dy;
        const RETURN_THRESHOLD: f64 = 8.0;
        match self.entry_edge {
            KvmEdge::Right => {
                if self.x < -RETURN_THRESHOLD {
                    return true;
                }
                self.x = self.x.clamp(0.0, 4096.0);
                false
            }
            KvmEdge::Left => {
                if self.x > RETURN_THRESHOLD {
                    return true;
                }
                self.x = self.x.clamp(-4096.0, 0.0);
                false
            }
            KvmEdge::Bottom => {
                if self.y < -RETURN_THRESHOLD {
                    return true;
                }
                self.y = self.y.clamp(0.0, 2560.0);
                false
            }
            KvmEdge::Top => {
                if self.y > RETURN_THRESHOLD {
                    return true;
                }
                self.y = self.y.clamp(-2560.0, 0.0);
                false
            }
            KvmEdge::Disabled => true,
        }
    }
}

/// Live status snapshot of the built-in KVM engine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct KvmRuntimeStatus {
    pub(crate) running: bool,
    pub(crate) port: u16,
    pub(crate) active_peers: usize,
    pub(crate) backend_label: String,
    pub(crate) last_error: Option<String>,
}

struct RunningEngine {
    stop_flag: Arc<AtomicBool>,
    port: u16,
    active_peers: usize,
    backend_label: Arc<Mutex<String>>,
    last_error: Arc<Mutex<Option<String>>>,
    rx_thread: Option<JoinHandle<()>>,
    tx_thread: Option<JoinHandle<()>>,
    ping_thread: Option<JoinHandle<()>>,
}

static ENGINE: Mutex<Option<RunningEngine>> = Mutex::new(None);
static LAST_STOPPED_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Returns the current runtime status of the built-in KVM engine.
pub(crate) fn status() -> KvmRuntimeStatus {
    if let Ok(guard) = ENGINE.lock()
        && let Some(ref eng) = *guard
    {
        let err = eng
            .last_error
            .lock()
            .ok()
            .and_then(|e| e.clone())
            .or_else(platform_preflight_warning);
        let label = eng
            .backend_label
            .lock()
            .map(|l| l.clone())
            .unwrap_or_else(|_| default_backend_name().to_string());
        return KvmRuntimeStatus {
            running: !eng.stop_flag.load(Ordering::Relaxed),
            port: eng.port,
            active_peers: eng.active_peers,
            backend_label: label,
            last_error: err,
        };
    }
    KvmRuntimeStatus {
        running: false,
        port: 0,
        active_peers: 0,
        backend_label: default_backend_name().to_string(),
        last_error: LAST_STOPPED_ERROR.lock().ok().and_then(|e| e.clone()),
    }
}

/// Starts (or reloads) the built-in P2P KVM engine on `port`.
pub(crate) fn start(port: u16, entries: &[KvmPeerEntry]) -> Result<KvmRuntimeStatus, String> {
    stop();

    let topology = KvmTopology::from_entries(port, entries);
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
        .map_err(|err| format!("监听 KVM 端口 {port} 失败：{err}"))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(80)))
        .map_err(|err| format!("配置 KVM 套接字超时失败：{err}"))?;
    let tx_socket = socket
        .try_clone()
        .map_err(|err| format!("克隆 KVM 套接字失败：{err}"))?;
    let ping_socket = socket
        .try_clone()
        .map_err(|err| format!("克隆 KVM 心跳套接字失败：{err}"))?;

    #[cfg(target_os = "macos")]
    if !macos::is_accessibility_trusted() {
        let _ = crate::clipboard::prompt_accessibility_permission();
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let last_error = Arc::new(Mutex::new(None));
    let backend_label = Arc::new(Mutex::new(default_backend_name().to_string()));
    let peer_health = Arc::new(SharedPeerHealth::default());

    // Heartbeat thread: pings configured edge targets every 800ms so capture only
    // activates when the remote peer confirms its input injector is ready.
    let ping_stop = stop_flag.clone();
    let ping_topology = topology.clone();
    let ping_thread = thread::Builder::new()
        .name("manis-kvm-ping".into())
        .spawn(move || {
            let ping_bytes = KvmEvent::Ping.encode();
            while !ping_stop.load(Ordering::Acquire) {
                for &(_, target) in ping_topology.edge_targets.values() {
                    let _ = ping_socket.send_to(&ping_bytes, target);
                }
                for _ in 0..8 {
                    if ping_stop.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .map_err(|err| format!("启动 KVM 心跳线程失败：{err}"))?;

    // Receiver thread: accepts input frames exclusively from paired SelfDevice IPs
    // and replies to Ping heartbeats with actual injector readiness.
    let rx_stop = stop_flag.clone();
    let rx_topology = topology.clone();
    let rx_err = last_error.clone();
    let rx_label = backend_label.clone();
    let rx_health = peer_health.clone();
    let rx_thread = thread::Builder::new()
        .name("manis-kvm-rx".into())
        .spawn(move || {
            let mut injector = match PlatformInjector::new() {
                Ok(inj) => {
                    if let Ok(mut label) = rx_label.lock() {
                        *label = inj.backend_name().to_string();
                    }
                    Some(inj)
                }
                Err(msg) => {
                    if let Ok(mut slot) = rx_err.lock() {
                        *slot = Some(msg);
                    }
                    None
                }
            };
            let mut buf = [0u8; 256];
            while !rx_stop.load(Ordering::Acquire) {
                match socket.recv_from(&mut buf) {
                    Ok((len, src)) => {
                        if !rx_topology.allows_source(src) {
                            continue;
                        }
                        let Some(event) = KvmEvent::decode(&buf[..len]) else {
                            continue;
                        };
                        match event {
                            KvmEvent::Ping => {
                                let ready =
                                    injector.as_ref().is_some_and(PlatformInjector::is_ready);
                                let _ = socket.send_to(&KvmEvent::Pong { ready }.encode(), src);
                            }
                            KvmEvent::Pong { ready } => {
                                rx_health.mark_pong(src.ip(), ready);
                            }
                            KvmEvent::Leave => {
                                rx_health.request_leave();
                                if let Some(ref mut inj) = injector {
                                    inj.apply(event, &socket, src);
                                }
                            }
                            other => {
                                if let Some(ref mut inj) = injector {
                                    inj.apply(other, &socket, src);
                                }
                            }
                        }
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        })
        .map_err(|err| format!("启动 KVM 接收线程失败：{err}"))?;

    // Sender thread: monitors screen edges and captures input only when remote peer is ready.
    let tx_stop = stop_flag.clone();
    let tx_topology = topology.clone();
    let tx_health = peer_health.clone();
    let tx_err = last_error.clone();
    let tx_thread = thread::Builder::new()
        .name("manis-kvm-tx".into())
        .spawn(move || {
            run_edge_sender(tx_stop, tx_socket, tx_topology, tx_health, tx_err);
        })
        .map_err(|err| format!("启动 KVM 边缘检测线程失败：{err}"))?;

    let active_peers = topology.edge_targets.len();
    if let Ok(mut prev) = LAST_STOPPED_ERROR.lock() {
        *prev = None;
    }
    if let Ok(mut guard) = ENGINE.lock() {
        *guard = Some(RunningEngine {
            stop_flag,
            port,
            active_peers,
            backend_label,
            last_error,
            rx_thread: Some(rx_thread),
            tx_thread: Some(tx_thread),
            ping_thread: Some(ping_thread),
        });
    }
    Ok(status())
}

/// Stops the built-in KVM engine and joins its worker threads cleanly.
pub(crate) fn stop() {
    let running = ENGINE.lock().ok().and_then(|mut g| g.take());
    if let Some(mut eng) = running {
        eng.stop_flag.store(true, Ordering::Release);
        #[cfg(target_os = "macos")]
        macos::wake_run_loop();
        if let Some(handle) = eng.ping_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = eng.rx_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = eng.tx_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Detects whether cursor `(x, y)` on a screen of `(w, h)` hits an enabled edge.
#[allow(dead_code)]
pub(crate) fn detect_edge_crossing(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    edges: &HashMap<KvmEdge, (String, SocketAddr)>,
) -> Option<(KvmEdge, f32, SocketAddr)> {
    if w <= 1.0 || h <= 1.0 {
        return None;
    }
    const THRESHOLD: f64 = 1.5;
    if x <= THRESHOLD
        && let Some((_, addr)) = edges.get(&KvmEdge::Left)
    {
        return Some((KvmEdge::Left, (y / h).clamp(0.0, 1.0) as f32, *addr));
    }
    if x >= w - 1.0 - THRESHOLD
        && let Some((_, addr)) = edges.get(&KvmEdge::Right)
    {
        return Some((KvmEdge::Right, (y / h).clamp(0.0, 1.0) as f32, *addr));
    }
    if y <= THRESHOLD
        && let Some((_, addr)) = edges.get(&KvmEdge::Top)
    {
        return Some((KvmEdge::Top, (x / w).clamp(0.0, 1.0) as f32, *addr));
    }
    if y >= h - 1.0 - THRESHOLD
        && let Some((_, addr)) = edges.get(&KvmEdge::Bottom)
    {
        return Some((KvmEdge::Bottom, (x / w).clamp(0.0, 1.0) as f32, *addr));
    }
    None
}

fn default_backend_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macOS CoreGraphics EventTap 引擎"
    }
    #[cfg(target_os = "linux")]
    {
        "Linux Wayland / XTest 原生引擎"
    }
    #[cfg(target_os = "windows")]
    {
        "Win32 原生引擎"
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        "内置引擎"
    }
}

#[cfg(target_os = "macos")]
use macos::{PlatformInjector, platform_preflight_warning, run_edge_sender};

#[cfg(target_os = "linux")]
use linux::{PlatformInjector, platform_preflight_warning, run_edge_sender};

#[cfg(target_os = "windows")]
use windows::{PlatformInjector, platform_preflight_warning, run_edge_sender};

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_preflight_warning() -> Option<String> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
struct PlatformInjector;

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
impl PlatformInjector {
    fn new() -> Result<Self, String> {
        Err("当前平台暂不支持内置键鼠共享".to_string())
    }

    fn backend_name(&self) -> &'static str {
        "内置引擎"
    }

    fn is_ready(&self) -> bool {
        false
    }

    fn apply(&mut self, _event: KvmEvent, _socket: &UdpSocket, _src: SocketAddr) {}
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn run_edge_sender(
    stop: Arc<AtomicBool>,
    _socket: UdpSocket,
    _topology: KvmTopology,
    _health: Arc<SharedPeerHealth>,
    _last_error: Arc<Mutex<Option<String>>>,
) {
    while !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(120));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kvm_wire_events_round_trip() {
        let cases = [
            KvmEvent::Enter {
                edge: KvmEdge::Right,
                rel_pos: 0.42,
            },
            KvmEvent::Leave,
            KvmEvent::MouseMove { dx: -18, dy: 24 },
            KvmEvent::MouseButton {
                button: 1,
                pressed: true,
            },
            KvmEvent::MouseScroll { dx: -2, dy: 5 },
            KvmEvent::Key {
                code: 30,
                pressed: false,
            },
            KvmEvent::Ping,
            KvmEvent::Pong { ready: true },
            KvmEvent::Pong { ready: false },
        ];
        for ev in cases {
            let encoded = ev.encode();
            let decoded = KvmEvent::decode(&encoded).expect("event should decode");
            assert_eq!(decoded, ev);
        }
        assert!(KvmEvent::decode(b"BAD!").is_none());
    }

    #[test]
    fn kvm_topology_allows_only_self_devices_and_detects_edges() {
        let entries = vec![
            KvmPeerEntry {
                display_name: "My Linux".into(),
                host: Some("192.168.1.50".into()),
                edge: KvmEdge::Right,
                is_self_device: true,
            },
            KvmPeerEntry {
                display_name: "Friend Mac".into(),
                host: Some("192.168.1.99".into()),
                edge: KvmEdge::Left,
                is_self_device: false,
            },
        ];
        let topo = KvmTopology::from_entries(4242, &entries);
        assert_eq!(topo.edge_targets.len(), 1);
        assert!(topo.allows_source("192.168.1.50:4242".parse().unwrap()));
        assert!(!topo.allows_source("192.168.1.99:4242".parse().unwrap()));

        let hit = detect_edge_crossing(1919.5, 540.0, 1920.0, 1080.0, &topo.edge_targets)
            .expect("right edge should trigger");
        assert_eq!(hit.0, KvmEdge::Right);
        assert!((hit.1 - 0.5).abs() < 0.01);
        assert_eq!(hit.2, "192.168.1.50:4242".parse::<SocketAddr>().unwrap());

        assert!(detect_edge_crossing(960.0, 540.0, 1920.0, 1080.0, &topo.edge_targets).is_none());
    }

    #[test]
    fn virtual_return_tracker_returns_cleanly_on_back_sweep() {
        let mut tracker = VirtualReturnTracker::new(KvmEdge::Right);
        // Move 120px right into the remote screen.
        assert!(!tracker.update(60.0, 0.0));
        assert!(!tracker.update(60.0, 10.0));
        // Move 100px back left (still inside remote screen).
        assert!(!tracker.update(-100.0, 0.0));
        // Sweep another 35px left across entry edge -> returns to local screen!
        assert!(tracker.update(-35.0, 0.0));
    }

    #[test]
    fn peer_health_gates_capture_on_ready_pong() {
        let health = SharedPeerHealth::default();
        let ip: IpAddr = "192.168.3.12".parse().unwrap();
        assert!(!health.is_peer_ready(ip));
        health.mark_pong(ip, false);
        assert!(!health.is_peer_ready(ip));
        assert!(health.is_peer_not_ready(ip));
        health.mark_pong(ip, true);
        assert!(health.is_peer_ready(ip));
        assert!(!health.is_peer_not_ready(ip));
    }
}
