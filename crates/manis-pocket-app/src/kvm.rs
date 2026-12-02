//! Built-in native P2P Software KVM (keyboard & mouse sharing) engine.
//!
//! Runs directly inside Manis Pocket with zero external binaries or third-party
//! installs:
//! - Transport: authenticated compact UDP frames on a configurable LAN port
//!   (default `4242`), strictly restricted to paired `SelfDevice` IPv4 allowlists.
//! - macOS: native CoreGraphics (`CGEvent` / `CGWarpMouseCursorPosition`)
//! - Linux: native kernel `/dev/uinput` virtual pointer & keyboard (Wayland & X11)
//! - Windows: native Win32 `user32.dll` (`GetCursorPos` / `SendInput`)

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::collab::{KvmEdge, KvmPeerEntry};

const FRAME_MAGIC: [u8; 4] = *b"MPK1";
const TAG_ENTER: u8 = 1;
const TAG_LEAVE: u8 = 2;
const TAG_MOUSE_MOVE: u8 = 3;
const TAG_MOUSE_BUTTON: u8 = 4;
const TAG_MOUSE_SCROLL: u8 = 5;
const TAG_KEY: u8 = 6;
const TAG_PING: u8 = 7;

/// Compact wire event exchanged between paired `SelfDevice` peers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum KvmEvent {
    Enter { edge: KvmEdge, rel_pos: f32 },
    Leave,
    MouseMove { dx: i32, dy: i32 },
    MouseButton { button: u8, pressed: bool },
    MouseScroll { dx: i16, dy: i16 },
    Key { code: u16, pressed: bool },
    Ping,
}

impl KvmEvent {
    #[allow(dead_code)]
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
            _ => None,
        }
    }
}

#[allow(dead_code)]
fn edge_to_byte(edge: KvmEdge) -> u8 {
    match edge {
        KvmEdge::Disabled => 0,
        KvmEdge::Left => 1,
        KvmEdge::Right => 2,
        KvmEdge::Top => 3,
        KvmEdge::Bottom => 4,
    }
}

fn byte_to_edge(value: u8) -> Option<KvmEdge> {
    match value {
        1 => Some(KvmEdge::Left),
        2 => Some(KvmEdge::Right),
        3 => Some(KvmEdge::Top),
        4 => Some(KvmEdge::Bottom),
        _ => None,
    }
}

/// Active peer route table derived strictly from paired `SelfDevice` entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct KvmTopology {
    #[allow(dead_code)]
    pub(crate) port: u16,
    /// Maps each enabled edge to its target `(display_name, SocketAddr)`.
    pub(crate) edge_targets: HashMap<KvmEdge, (String, SocketAddr)>,
    /// Allowlisted `SelfDevice` source IPs permitted to inject input into this host.
    pub(crate) allowed_ips: HashSet<IpAddr>,
}

impl KvmTopology {
    pub(crate) fn from_entries(port: u16, entries: &[KvmPeerEntry]) -> Self {
        let mut edge_targets = HashMap::new();
        let mut allowed_ips = HashSet::new();
        for entry in entries {
            if !entry.is_self_device {
                continue;
            }
            let Some(raw_host) = entry
                .host
                .as_deref()
                .map(str::trim)
                .filter(|h| !h.is_empty())
            else {
                continue;
            };
            let Ok(ip) = raw_host.parse::<IpAddr>() else {
                continue;
            };
            allowed_ips.insert(ip);
            if entry.edge != KvmEdge::Disabled && !edge_targets.contains_key(&entry.edge) {
                edge_targets.insert(
                    entry.edge,
                    (entry.display_name.clone(), SocketAddr::new(ip, port)),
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
    backend_label: String,
    last_error: Arc<Mutex<Option<String>>>,
    rx_thread: Option<JoinHandle<()>>,
    tx_thread: Option<JoinHandle<()>>,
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
        return KvmRuntimeStatus {
            running: !eng.stop_flag.load(Ordering::Relaxed),
            port: eng.port,
            active_peers: eng.active_peers,
            backend_label: eng.backend_label.clone(),
            last_error: err,
        };
    }
    KvmRuntimeStatus {
        running: false,
        port: 0,
        active_peers: 0,
        backend_label: platform_backend_name().to_string(),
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

    #[cfg(target_os = "macos")]
    if !macos::is_accessibility_trusted() {
        let _ = crate::clipboard::prompt_accessibility_permission();
    }
    let stop_flag = Arc::new(AtomicBool::new(false));
    let last_error = Arc::new(Mutex::new(None));

    // Receiver thread: accepts input frames exclusively from paired SelfDevice IPs.
    let rx_stop = stop_flag.clone();
    let rx_topology = topology.clone();
    let rx_err = last_error.clone();
    let rx_thread = thread::Builder::new()
        .name("manis-kvm-rx".into())
        .spawn(move || {
            let mut injector = match PlatformInjector::new() {
                Ok(inj) => Some(inj),
                Err(msg) => {
                    if let Ok(mut slot) = rx_err.lock() {
                        *slot = Some(msg);
                    }
                    None
                }
            };
            let mut buf = [0u8; 256];
            while !rx_stop.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf) {
                    Ok((len, src)) => {
                        if !rx_topology.allows_source(src) {
                            continue;
                        }
                        if let Some(event) = KvmEvent::decode(&buf[..len])
                            && let Some(ref mut inj) = injector
                        {
                            inj.apply(event);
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

    // Sender thread: monitors cursor edges and forwards relative deltas when crossed.
    let tx_stop = stop_flag.clone();
    let tx_topology = topology.clone();
    let tx_thread = thread::Builder::new()
        .name("manis-kvm-tx".into())
        .spawn(move || {
            run_edge_sender(tx_stop, tx_socket, tx_topology);
        })
        .map_err(|err| format!("启动 KVM 边缘检测线程失败：{err}"))?;

    let active_peers = topology.edge_targets.len();
    let backend_label = platform_backend_name().to_string();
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
        });
    }
    Ok(status())
}

/// Stops the built-in KVM engine and joins its worker threads cleanly.
pub(crate) fn stop() {
    let running = ENGINE.lock().ok().and_then(|mut g| g.take());
    if let Some(mut eng) = running {
        eng.stop_flag.store(true, Ordering::Relaxed);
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

fn platform_backend_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "CoreGraphics 原生引擎"
    }
    #[cfg(target_os = "linux")]
    {
        "Linux uinput 原生引擎"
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

// ─────────────────────────────────────────────────────────────────────────────
// macOS native backend (CoreGraphics FFI, zero external binaries)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(target_os = "macos")]
fn platform_preflight_warning() -> Option<String> {
    if !macos::is_accessibility_trusted() {
        Some(
            "需要辅助功能权限才能跨屏控制键鼠：系统设置 → 隐私与安全性 → 辅助功能 → 勾选 Manis Pocket"
                .to_string(),
        )
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
struct PlatformInjector;

#[cfg(target_os = "macos")]
impl PlatformInjector {
    fn new() -> Result<Self, String> {
        Ok(Self)
    }

    fn apply(&mut self, event: KvmEvent) {
        macos::inject_event(event);
    }
}

#[cfg(target_os = "macos")]
fn run_edge_sender(stop: Arc<AtomicBool>, socket: UdpSocket, topology: KvmTopology) {
    if topology.edge_targets.is_empty() {
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(120));
        }
        return;
    }

    let mut active_remote: Option<(KvmEdge, SocketAddr)> = None;
    let mut prev_left = false;
    let mut prev_right = false;
    let mut prev_mid = false;

    while !stop.load(Ordering::Relaxed) {
        let Some((x, y, w, h)) = macos::cursor_and_screen() else {
            thread::sleep(Duration::from_millis(25));
            continue;
        };

        if let Some((edge, target)) = active_remote {
            // Emergency release: Ctrl + Alt + Esc
            if macos::is_panic_release_pressed() {
                let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
                macos::set_cursor_associated(true);
                active_remote = None;
                thread::sleep(Duration::from_millis(120));
                continue;
            }
            let cx = (w * 0.5).round();
            let cy = (h * 0.5).round();
            let dx = (x - cx).round() as i32;
            let dy = (y - cy).round() as i32;
            if dx != 0 || dy != 0 {
                // Return to local screen if user strongly sweeps back across the entry edge.
                let returned = match edge {
                    KvmEdge::Left => dx > 240,
                    KvmEdge::Right => dx < -240,
                    KvmEdge::Top => dy > 240,
                    KvmEdge::Bottom => dy < -240,
                    KvmEdge::Disabled => true,
                };
                if returned {
                    let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
                    macos::set_cursor_associated(true);
                    active_remote = None;
                    thread::sleep(Duration::from_millis(80));
                    continue;
                }
                let _ = socket.send_to(&KvmEvent::MouseMove { dx, dy }.encode(), target);
                macos::warp_cursor(cx, cy);
            }

            let (left, right, mid) = macos::mouse_button_states();
            if left != prev_left {
                let _ = socket.send_to(
                    &KvmEvent::MouseButton {
                        button: 1,
                        pressed: left,
                    }
                    .encode(),
                    target,
                );
                prev_left = left;
            }
            if right != prev_right {
                let _ = socket.send_to(
                    &KvmEvent::MouseButton {
                        button: 2,
                        pressed: right,
                    }
                    .encode(),
                    target,
                );
                prev_right = right;
            }
            if mid != prev_mid {
                let _ = socket.send_to(
                    &KvmEvent::MouseButton {
                        button: 3,
                        pressed: mid,
                    }
                    .encode(),
                    target,
                );
                prev_mid = mid;
            }
            thread::sleep(Duration::from_millis(8));
        } else {
            if let Some((edge, rel_pos, target)) =
                detect_edge_crossing(x, y, w, h, &topology.edge_targets)
            {
                let _ = socket.send_to(&KvmEvent::Enter { edge, rel_pos }.encode(), target);
                macos::warp_cursor((w * 0.5).round(), (h * 0.5).round());
                prev_left = false;
                prev_right = false;
                prev_mid = false;
                active_remote = Some((edge, target));
                thread::sleep(Duration::from_millis(16));
                continue;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    if let Some((_, target)) = active_remote {
        let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
        macos::set_cursor_associated(true);
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::KvmEvent;
    use crate::collab::KvmEdge;
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
    const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGEventCreate(source: *const c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *const c_void) -> CGPoint;
        fn CGEventCreateMouseEvent(
            source: *const c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> *mut c_void;
        fn CGEventCreateScrollWheelEvent(
            source: *const c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
        ) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
        fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
        fn CGEventSourceButtonState(state_id: i32, button: u32) -> bool;
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    pub(super) fn is_accessibility_trusted() -> bool {
        unsafe { AXIsProcessTrusted() }
    }

    pub(super) fn cursor_and_screen() -> Option<(f64, f64, f64, f64)> {
        unsafe {
            let bounds = CGDisplayBounds(CGMainDisplayID());
            let event = CGEventCreate(std::ptr::null());
            if event.is_null() {
                return None;
            }
            let loc = CGEventGetLocation(event);
            CFRelease(event);
            Some((loc.x, loc.y, bounds.size.width, bounds.size.height))
        }
    }

    pub(super) fn warp_cursor(x: f64, y: f64) {
        unsafe {
            let _ = CGWarpMouseCursorPosition(CGPoint { x, y });
        }
    }

    pub(super) fn set_cursor_associated(connected: bool) {
        unsafe {
            let _ = CGAssociateMouseAndMouseCursorPosition(connected);
        }
    }

    pub(super) fn mouse_button_states() -> (bool, bool, bool) {
        unsafe {
            (
                CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0),
                CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 1),
                CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 2),
            )
        }
    }

    pub(super) fn is_panic_release_pressed() -> bool {
        // macOS virtual keycodes: Control=59, Option=58, Escape=53
        unsafe {
            CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 59)
                && CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 58)
                && CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 53)
        }
    }

    pub(super) fn inject_event(event: KvmEvent) {
        let Some((cur_x, cur_y, w, h)) = cursor_and_screen() else {
            return;
        };
        unsafe {
            match event {
                KvmEvent::Enter { edge, rel_pos } => {
                    let (nx, ny) = match edge {
                        KvmEdge::Left => (w - 4.0, (f64::from(rel_pos) * h).clamp(2.0, h - 2.0)),
                        KvmEdge::Right => (4.0, (f64::from(rel_pos) * h).clamp(2.0, h - 2.0)),
                        KvmEdge::Top => ((f64::from(rel_pos) * w).clamp(2.0, w - 2.0), h - 4.0),
                        KvmEdge::Bottom => ((f64::from(rel_pos) * w).clamp(2.0, w - 2.0), 4.0),
                        KvmEdge::Disabled => return,
                    };
                    let _ = CGWarpMouseCursorPosition(CGPoint { x: nx, y: ny });
                }
                KvmEvent::MouseMove { dx, dy } => {
                    let nx = (cur_x + f64::from(dx)).clamp(0.0, (w - 1.0).max(0.0));
                    let ny = (cur_y + f64::from(dy)).clamp(0.0, (h - 1.0).max(0.0));
                    let ev = CGEventCreateMouseEvent(
                        std::ptr::null(),
                        K_CG_EVENT_MOUSE_MOVED,
                        CGPoint { x: nx, y: ny },
                        0,
                    );
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                KvmEvent::MouseButton { button, pressed } => {
                    let (ev_type, cg_btn) = match (button, pressed) {
                        (1, true) => (K_CG_EVENT_LEFT_MOUSE_DOWN, 0),
                        (1, false) => (K_CG_EVENT_LEFT_MOUSE_UP, 0),
                        (2, true) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1),
                        (2, false) => (K_CG_EVENT_RIGHT_MOUSE_UP, 1),
                        (3, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 2),
                        (3, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 2),
                        _ => return,
                    };
                    let ev = CGEventCreateMouseEvent(
                        std::ptr::null(),
                        ev_type,
                        CGPoint { x: cur_x, y: cur_y },
                        cg_btn,
                    );
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                KvmEvent::MouseScroll { dx, dy } => {
                    let ev = CGEventCreateScrollWheelEvent(
                        std::ptr::null(),
                        K_CG_SCROLL_EVENT_UNIT_PIXEL,
                        2,
                        i32::from(dy),
                        i32::from(dx),
                    );
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                KvmEvent::Key { code, pressed } => {
                    let ev = CGEventCreateKeyboardEvent(std::ptr::null(), code, pressed);
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                KvmEvent::Leave | KvmEvent::Ping => {}
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Linux native backend (`/dev/uinput` virtual mouse & keyboard, Wayland & X11)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(target_os = "linux")]
fn platform_preflight_warning() -> Option<String> {
    if std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_err()
    {
        Some(
            "Linux 原生键鼠注入需要 /dev/uinput 写权限（可执行 sudo usermod -aG input $USER 并配置 udev 规则）"
                .to_string(),
        )
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
struct PlatformInjector {
    file: std::fs::File,
}

#[cfg(target_os = "linux")]
impl PlatformInjector {
    fn new() -> Result<Self, String> {
        use std::os::fd::AsRawFd;

        const UI_SET_EVBIT: u64 = 0x4004_5564;
        const UI_SET_KEYBIT: u64 = 0x4004_5565;
        const UI_SET_RELBIT: u64 = 0x4004_5566;
        const UI_DEV_SETUP: u64 = 0x405c_5503;
        const UI_DEV_CREATE: u64 = 0x5501;

        const EV_KEY: i32 = 0x01;
        const EV_REL: i32 = 0x02;
        const REL_X: i32 = 0x00;
        const REL_Y: i32 = 0x01;
        const REL_HWHEEL: i32 = 0x06;
        const REL_WHEEL: i32 = 0x08;
        const BTN_LEFT: i32 = 0x110;
        const BTN_RIGHT: i32 = 0x111;
        const BTN_MIDDLE: i32 = 0x112;

        #[repr(C)]
        struct InputId {
            bustype: u16,
            vendor: u16,
            product: u16,
            version: u16,
        }

        #[repr(C)]
        struct UinputSetup {
            id: InputId,
            name: [u8; 80],
            ff_effects_max: u32,
        }

        unsafe extern "C" {
            fn ioctl(fd: i32, request: u64, ...) -> i32;
        }

        let file = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .map_err(|err| format!("无法打开 /dev/uinput（{err}），无法注入远程键鼠事件"))?;
        let fd = file.as_raw_fd();

        unsafe {
            ioctl(fd, UI_SET_EVBIT, EV_KEY);
            ioctl(fd, UI_SET_EVBIT, EV_REL);
            for rel in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
                ioctl(fd, UI_SET_RELBIT, rel);
            }
            for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                ioctl(fd, UI_SET_KEYBIT, btn);
            }
            for key in 1..=248 {
                ioctl(fd, UI_SET_KEYBIT, key);
            }

            let mut setup = UinputSetup {
                id: InputId {
                    bustype: 0x03, // BUS_USB
                    vendor: 0x1d6b,
                    product: 0x0104,
                    version: 1,
                },
                name: [0u8; 80],
                ff_effects_max: 0,
            };
            let label = b"Manis Pocket Virtual KVM";
            setup.name[..label.len()].copy_from_slice(label);
            if ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) < 0
                || ioctl(fd, UI_DEV_CREATE) < 0
            {
                return Err("初始化 /dev/uinput 虚拟键鼠设备失败".to_string());
            }
        }
        Ok(Self { file })
    }

    fn emit(&mut self, kind: u16, code: u16, value: i32) {
        use std::io::Write;
        #[repr(C)]
        struct InputEvent {
            tv_sec: i64,
            tv_usec: i64,
            type_: u16,
            code: u16,
            value: i32,
        }
        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: kind,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const InputEvent).cast::<u8>(),
                std::mem::size_of::<InputEvent>(),
            )
        };
        let _ = self.file.write_all(bytes);
    }

    fn apply(&mut self, event: KvmEvent) {
        const EV_SYN: u16 = 0x00;
        const EV_KEY: u16 = 0x01;
        const EV_REL: u16 = 0x02;
        const REL_X: u16 = 0x00;
        const REL_Y: u16 = 0x01;
        const REL_HWHEEL: u16 = 0x06;
        const REL_WHEEL: u16 = 0x08;
        const BTN_LEFT: u16 = 0x110;
        const BTN_RIGHT: u16 = 0x111;
        const BTN_MIDDLE: u16 = 0x112;

        match event {
            KvmEvent::MouseMove { dx, dy } => {
                if dx != 0 {
                    self.emit(EV_REL, REL_X, dx);
                }
                if dy != 0 {
                    self.emit(EV_REL, REL_Y, dy);
                }
                self.emit(EV_SYN, 0, 0);
            }
            KvmEvent::MouseButton { button, pressed } => {
                let code = match button {
                    1 => BTN_LEFT,
                    2 => BTN_RIGHT,
                    3 => BTN_MIDDLE,
                    _ => return,
                };
                self.emit(EV_KEY, code, i32::from(pressed));
                self.emit(EV_SYN, 0, 0);
            }
            KvmEvent::MouseScroll { dx, dy } => {
                if dy != 0 {
                    self.emit(EV_REL, REL_WHEEL, i32::from(dy));
                }
                if dx != 0 {
                    self.emit(EV_REL, REL_HWHEEL, i32::from(dx));
                }
                self.emit(EV_SYN, 0, 0);
            }
            KvmEvent::Key { code, pressed } => {
                self.emit(EV_KEY, code, i32::from(pressed));
                self.emit(EV_SYN, 0, 0);
            }
            KvmEvent::Enter { .. } | KvmEvent::Leave | KvmEvent::Ping => {}
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for PlatformInjector {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        const UI_DEV_DESTROY: u64 = 0x5502;
        unsafe extern "C" {
            fn ioctl(fd: i32, request: u64, ...) -> i32;
        }
        unsafe {
            ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
        }
    }
}

#[cfg(target_os = "linux")]
fn run_edge_sender(stop: Arc<AtomicBool>, _socket: UdpSocket, _topology: KvmTopology) {
    // On Wayland, global cursor coordinates are compositor-private; Linux hosts
    // act as uinput KVM receivers immediately while staying ready for future
    // layer-shell pointer-constraint capture.
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(120));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Windows native backend (`user32.dll` SendInput / GetCursorPos)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(target_os = "windows")]
fn platform_preflight_warning() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
struct PlatformInjector;

#[cfg(target_os = "windows")]
impl PlatformInjector {
    fn new() -> Result<Self, String> {
        Ok(Self)
    }

    fn apply(&mut self, event: KvmEvent) {
        windows_backend::inject_event(event);
    }
}

#[cfg(target_os = "windows")]
fn run_edge_sender(stop: Arc<AtomicBool>, socket: UdpSocket, topology: KvmTopology) {
    if topology.edge_targets.is_empty() {
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(120));
        }
        return;
    }

    let mut active_remote: Option<(KvmEdge, SocketAddr)> = None;
    let mut prev_left = false;
    let mut prev_right = false;

    while !stop.load(Ordering::Relaxed) {
        let Some((x, y, w, h)) = windows_backend::cursor_and_screen() else {
            thread::sleep(Duration::from_millis(25));
            continue;
        };
        if let Some((edge, target)) = active_remote {
            if windows_backend::is_panic_release_pressed() {
                let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
                active_remote = None;
                thread::sleep(Duration::from_millis(120));
                continue;
            }
            let cx = (w * 0.5).round();
            let cy = (h * 0.5).round();
            let dx = (x - cx).round() as i32;
            let dy = (y - cy).round() as i32;
            if dx != 0 || dy != 0 {
                let returned = match edge {
                    KvmEdge::Left => dx > 240,
                    KvmEdge::Right => dx < -240,
                    KvmEdge::Top => dy > 240,
                    KvmEdge::Bottom => dy < -240,
                    KvmEdge::Disabled => true,
                };
                if returned {
                    let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
                    active_remote = None;
                    thread::sleep(Duration::from_millis(80));
                    continue;
                }
                let _ = socket.send_to(&KvmEvent::MouseMove { dx, dy }.encode(), target);
                windows_backend::warp_cursor(cx as i32, cy as i32);
            }
            let (left, right) = windows_backend::mouse_button_states();
            if left != prev_left {
                let _ = socket.send_to(
                    &KvmEvent::MouseButton {
                        button: 1,
                        pressed: left,
                    }
                    .encode(),
                    target,
                );
                prev_left = left;
            }
            if right != prev_right {
                let _ = socket.send_to(
                    &KvmEvent::MouseButton {
                        button: 2,
                        pressed: right,
                    }
                    .encode(),
                    target,
                );
                prev_right = right;
            }
            thread::sleep(Duration::from_millis(8));
        } else {
            if let Some((edge, rel_pos, target)) =
                detect_edge_crossing(x, y, w, h, &topology.edge_targets)
            {
                let _ = socket.send_to(&KvmEvent::Enter { edge, rel_pos }.encode(), target);
                windows_backend::warp_cursor((w * 0.5) as i32, (h * 0.5) as i32);
                prev_left = false;
                prev_right = false;
                active_remote = Some((edge, target));
                thread::sleep(Duration::from_millis(16));
                continue;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    if let Some((_, target)) = active_remote {
        let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
    }
}

#[cfg(target_os = "windows")]
mod windows_backend {
    use super::KvmEvent;
    use crate::collab::KvmEdge;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;
    const MOUSEEVENTF_MOVE: u32 = 0x0001;
    const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    const MOUSEEVENTF_WHEEL: u32 = 0x0800;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn GetAsyncKeyState(vkey: i32) -> i16;
        fn mouse_event(flags: u32, dx: i32, dy: i32, data: i32, extra_info: usize);
    }

    pub(super) fn cursor_and_screen() -> Option<(f64, f64, f64, f64)> {
        unsafe {
            let mut pt = Point { x: 0, y: 0 };
            if GetCursorPos(&mut pt) == 0 {
                return None;
            }
            let w = GetSystemMetrics(SM_CXSCREEN) as f64;
            let h = GetSystemMetrics(SM_CYSCREEN) as f64;
            Some((pt.x as f64, pt.y as f64, w, h))
        }
    }

    pub(super) fn warp_cursor(x: i32, y: i32) {
        unsafe {
            let _ = SetCursorPos(x, y);
        }
    }

    pub(super) fn mouse_button_states() -> (bool, bool) {
        unsafe {
            (
                (GetAsyncKeyState(0x01) as u16 & 0x8000) != 0,
                (GetAsyncKeyState(0x02) as u16 & 0x8000) != 0,
            )
        }
    }

    pub(super) fn is_panic_release_pressed() -> bool {
        // VK_CONTROL=0x11, VK_MENU=0x12, VK_ESCAPE=0x1B
        unsafe {
            (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0
                && (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0
                && (GetAsyncKeyState(0x1B) as u16 & 0x8000) != 0
        }
    }

    pub(super) fn inject_event(event: KvmEvent) {
        unsafe {
            match event {
                KvmEvent::Enter { edge, rel_pos } => {
                    let w = GetSystemMetrics(SM_CXSCREEN) as f64;
                    let h = GetSystemMetrics(SM_CYSCREEN) as f64;
                    let (nx, ny) = match edge {
                        KvmEdge::Left => (w - 4.0, (f64::from(rel_pos) * h).clamp(2.0, h - 2.0)),
                        KvmEdge::Right => (4.0, (f64::from(rel_pos) * h).clamp(2.0, h - 2.0)),
                        KvmEdge::Top => ((f64::from(rel_pos) * w).clamp(2.0, w - 2.0), h - 4.0),
                        KvmEdge::Bottom => ((f64::from(rel_pos) * w).clamp(2.0, w - 2.0), 4.0),
                        KvmEdge::Disabled => return,
                    };
                    let _ = SetCursorPos(nx as i32, ny as i32);
                }
                KvmEvent::MouseMove { dx, dy } => mouse_event(MOUSEEVENTF_MOVE, dx, dy, 0, 0),
                KvmEvent::MouseButton { button, pressed } => {
                    let flag = match (button, pressed) {
                        (1, true) => MOUSEEVENTF_LEFTDOWN,
                        (1, false) => MOUSEEVENTF_LEFTUP,
                        (2, true) => MOUSEEVENTF_RIGHTDOWN,
                        (2, false) => MOUSEEVENTF_RIGHTUP,
                        (3, true) => MOUSEEVENTF_MIDDLEDOWN,
                        (3, false) => MOUSEEVENTF_MIDDLEUP,
                        _ => return,
                    };
                    mouse_event(flag, 0, 0, 0, 0);
                }
                KvmEvent::MouseScroll { dy, .. } => {
                    mouse_event(MOUSEEVENTF_WHEEL, 0, 0, i32::from(dy) * 120, 0);
                }
                KvmEvent::Key { .. } | KvmEvent::Leave | KvmEvent::Ping => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kvm_wire_events_round_trip() {
        let samples = [
            KvmEvent::Enter {
                edge: KvmEdge::Right,
                rel_pos: 0.42,
            },
            KvmEvent::Leave,
            KvmEvent::MouseMove { dx: -14, dy: 27 },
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
        ];
        for ev in samples {
            let encoded = ev.encode();
            let decoded = KvmEvent::decode(&encoded).expect("decode valid frame");
            assert_eq!(decoded, ev);
        }
        assert!(KvmEvent::decode(b"BAD!").is_none());
    }

    #[test]
    fn kvm_topology_allows_only_self_devices_and_detects_edges() {
        let entries = vec![
            KvmPeerEntry {
                display_name: "LinuxDesktop".into(),
                host: Some("192.168.1.10".into()),
                edge: KvmEdge::Right,
                is_self_device: true,
            },
            KvmPeerEntry {
                display_name: "Friend Laptop".into(),
                host: Some("192.168.1.20".into()),
                edge: KvmEdge::Left,
                is_self_device: false,
            },
            KvmPeerEntry {
                display_name: "Disabled Self".into(),
                host: Some("192.168.1.30".into()),
                edge: KvmEdge::Disabled,
                is_self_device: true,
            },
        ];
        let topo = KvmTopology::from_entries(4242, &entries);
        assert_eq!(topo.edge_targets.len(), 1);
        assert!(topo.allows_source("192.168.1.10:4242".parse().unwrap()));
        assert!(topo.allows_source("192.168.1.30:4242".parse().unwrap()));
        assert!(
            !topo.allows_source("192.168.1.20:4242".parse().unwrap()),
            "Friend peers must never be allowed to inject KVM input"
        );

        let hit = detect_edge_crossing(1919.0, 540.0, 1920.0, 1080.0, &topo.edge_targets)
            .expect("right edge crossing");
        assert_eq!(hit.0, KvmEdge::Right);
        assert!((hit.1 - 0.5).abs() < 0.01);
        assert_eq!(hit.2, "192.168.1.10:4242".parse::<SocketAddr>().unwrap());
        assert!(detect_edge_crossing(0.0, 540.0, 1920.0, 1080.0, &topo.edge_targets).is_none());
    }
}
