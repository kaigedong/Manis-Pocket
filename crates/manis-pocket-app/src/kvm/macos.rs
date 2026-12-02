//! macOS native KVM backend powered by CoreGraphics `CGEventTap`.
//!
//! Safety invariants preventing mouse freeze:
//! 1. Never locks or dissociates the cursor unless `AXIsProcessTrusted()` is true
//!    AND the remote peer replied `Pong { ready: true }` within the last 3 seconds.
//! 2. Reads real hardware `kCGMouseEventDeltaX` / `kCGMouseEventDeltaY` inside
//!    `CGEventTap` (never warps the cursor in a polling loop).
//! 3. Releases immediately on ANY of:
//!    - Remote peer sends `KvmEvent::Leave`
//!    - User sweeps back past the virtual entry edge (`VirtualReturnTracker`)
//!    - Double-tap `Esc` (within 450ms) or `Ctrl + Option + Esc`
//!    - Remote peer heartbeat times out (> 3s) or KVM stops
//!    - `Drop` guard unconditionally re-associates and shows the cursor.

use std::ffi::c_void;
use std::net::{SocketAddr, UdpSocket};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::collab::KvmEdge;

use super::keymap::{evdev_to_macos, macos_to_evdev};
use super::{
    KvmEvent, KvmTopology, SharedPeerHealth, VirtualReturnTracker, detect_edge_crossing,
    opposite_edge,
};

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

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_SCROLL_EVENT_POINT_DELTA_AXIS1: u32 = 96;
const K_CG_SCROLL_EVENT_POINT_DELTA_AXIS2: u32 = 97;

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

const MAC_KEY_ESC: u16 = 0x35;

type CGEventTapCallBack = extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *const c_void) -> CGPoint;
    fn CGEventGetIntegerValueField(event: *const c_void, field: u32) -> i64;
    fn CGEventGetFlags(event: *const c_void) -> u64;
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
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;

    fn CFRelease(cf: *const c_void);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRemoveSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: *mut c_void);
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

/// Active CFRunLoop pointer stored so `kvm::stop()` can wake and exit the tap cleanly.
struct RunLoopPtr(*mut c_void);
// SAFETY: `CFRunLoopStop` is documented thread-safe by Apple CoreFoundation.
unsafe impl Send for RunLoopPtr {}

static ACTIVE_RUN_LOOP: Mutex<Option<RunLoopPtr>> = Mutex::new(None);

pub(crate) fn wake_run_loop() {
    if let Ok(guard) = ACTIVE_RUN_LOOP.lock()
        && let Some(ref rl) = *guard
    {
        // SAFETY: `rl.0` is retained while registered in `ACTIVE_RUN_LOOP`.
        unsafe {
            CFRunLoopStop(rl.0);
        }
    }
}

pub(crate) fn is_accessibility_trusted() -> bool {
    // SAFETY: Pure query with no preconditions.
    unsafe { AXIsProcessTrusted() }
}

pub(crate) fn platform_preflight_warning() -> Option<String> {
    if !is_accessibility_trusted() {
        Some(
            "需要辅助功能权限才能跨屏控制键鼠：系统设置 → 隐私与安全性 → 辅助功能 → 勾选 Manis Pocket"
                .to_string(),
        )
    } else {
        None
    }
}

fn display_bounds() -> (f64, f64) {
    // SAFETY: CoreGraphics main display bounds query.
    unsafe {
        let bounds = CGDisplayBounds(CGMainDisplayID());
        (bounds.size.width.max(1.0), bounds.size.height.max(1.0))
    }
}

fn current_cursor_pos() -> Option<(f64, f64)> {
    // SAFETY: Standard CGEventCreate/CGEventGetLocation query.
    unsafe {
        let event = CGEventCreate(ptr::null());
        if event.is_null() {
            return None;
        }
        let loc = CGEventGetLocation(event);
        CFRelease(event);
        Some((loc.x, loc.y))
    }
}

fn restore_local_cursor() {
    // SAFETY: Restoring mouse association and visibility is always safe on macOS.
    unsafe {
        let _ = CGAssociateMouseAndMouseCursorPosition(true);
        let _ = CGDisplayShowCursor(CGMainDisplayID());
    }
}

/// Ensures cursor association & visibility are restored even on unexpected exit.
struct CursorRestoreGuard;

impl Drop for CursorRestoreGuard {
    fn drop(&mut self) {
        restore_local_cursor();
    }
}

pub(crate) struct PlatformInjector {
    x: f64,
    y: f64,
    left_down: bool,
    right_down: bool,
    mid_down: bool,
    entry_edge: Option<KvmEdge>,
}

impl PlatformInjector {
    pub(crate) fn new() -> Result<Self, String> {
        let (x, y) = current_cursor_pos().unwrap_or((400.0, 300.0));
        Ok(Self {
            x,
            y,
            left_down: false,
            right_down: false,
            mid_down: false,
            entry_edge: None,
        })
    }

    pub(crate) fn backend_name(&self) -> &'static str {
        "macOS CoreGraphics EventTap 引擎"
    }

    pub(crate) fn is_ready(&self) -> bool {
        is_accessibility_trusted()
    }

    pub(crate) fn apply(&mut self, event: KvmEvent, socket: &UdpSocket, src: SocketAddr) {
        let (w, h) = display_bounds();
        match event {
            KvmEvent::Enter { edge, rel_pos } => {
                let rel = f64::from(rel_pos.clamp(0.0, 1.0));
                let entered = opposite_edge(edge);
                self.entry_edge = Some(entered);
                let (nx, ny) = match entered {
                    KvmEdge::Left => (6.0, rel * h),
                    KvmEdge::Right => ((w - 7.0).max(0.0), rel * h),
                    KvmEdge::Top => (rel * w, 6.0),
                    KvmEdge::Bottom => (rel * w, (h - 7.0).max(0.0)),
                    KvmEdge::Disabled => (w * 0.5, h * 0.5),
                };
                self.x = nx.clamp(0.0, (w - 1.0).max(0.0));
                self.y = ny.clamp(0.0, (h - 1.0).max(0.0));
                // SAFETY: Valid coordinates on main display.
                unsafe {
                    let _ = CGWarpMouseCursorPosition(CGPoint {
                        x: self.x,
                        y: self.y,
                    });
                }
            }
            KvmEvent::Leave => {
                self.entry_edge = None;
                self.left_down = false;
                self.right_down = false;
                self.mid_down = false;
            }
            KvmEvent::MouseMove { dx, dy } => {
                let raw_x = self.x + f64::from(dx);
                let raw_y = self.y + f64::from(dy);

                // If the cursor is swept back across the edge it entered from, notify
                // the sender to release control back to its own display!
                if let Some(entered) = self.entry_edge {
                    let crossed_back = match entered {
                        KvmEdge::Left => raw_x < -4.0 && dx < 0,
                        KvmEdge::Right => raw_x > w + 4.0 && dx > 0,
                        KvmEdge::Top => raw_y < -4.0 && dy < 0,
                        KvmEdge::Bottom => raw_y > h + 4.0 && dy > 0,
                        KvmEdge::Disabled => false,
                    };
                    if crossed_back {
                        self.entry_edge = None;
                        let _ = socket.send_to(&KvmEvent::Leave.encode(), src);
                        return;
                    }
                }

                self.x = raw_x.clamp(0.0, (w - 1.0).max(0.0));
                self.y = raw_y.clamp(0.0, (h - 1.0).max(0.0));
                let (ev_type, btn) = if self.left_down {
                    (K_CG_EVENT_LEFT_MOUSE_DRAGGED, 0)
                } else if self.right_down {
                    (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, 1)
                } else if self.mid_down {
                    (K_CG_EVENT_OTHER_MOUSE_DRAGGED, 2)
                } else {
                    (K_CG_EVENT_MOUSE_MOVED, 0)
                };
                // SAFETY: CoreGraphics mouse move/drag injection.
                unsafe {
                    let ev = CGEventCreateMouseEvent(
                        ptr::null(),
                        ev_type,
                        CGPoint {
                            x: self.x,
                            y: self.y,
                        },
                        btn,
                    );
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
            }
            KvmEvent::MouseButton { button, pressed } => {
                let (ev_type, cg_btn) = match (button, pressed) {
                    (1, true) => {
                        self.left_down = true;
                        (K_CG_EVENT_LEFT_MOUSE_DOWN, 0)
                    }
                    (1, false) => {
                        self.left_down = false;
                        (K_CG_EVENT_LEFT_MOUSE_UP, 0)
                    }
                    (2, true) => {
                        self.right_down = true;
                        (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1)
                    }
                    (2, false) => {
                        self.right_down = false;
                        (K_CG_EVENT_RIGHT_MOUSE_UP, 1)
                    }
                    (3, true) => {
                        self.mid_down = true;
                        (K_CG_EVENT_OTHER_MOUSE_DOWN, 2)
                    }
                    (3, false) => {
                        self.mid_down = false;
                        (K_CG_EVENT_OTHER_MOUSE_UP, 2)
                    }
                    _ => return,
                };
                // SAFETY: CoreGraphics mouse button injection.
                unsafe {
                    let ev = CGEventCreateMouseEvent(
                        ptr::null(),
                        ev_type,
                        CGPoint {
                            x: self.x,
                            y: self.y,
                        },
                        cg_btn,
                    );
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
            }
            KvmEvent::MouseScroll { dx, dy } => {
                // SAFETY: CoreGraphics scroll wheel injection.
                unsafe {
                    let ev = CGEventCreateScrollWheelEvent(
                        ptr::null(),
                        K_CG_SCROLL_EVENT_UNIT_PIXEL,
                        2,
                        i32::from(dy) * 18,
                        i32::from(dx) * 18,
                    );
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
            }
            KvmEvent::Key { code, pressed } => {
                let Some(mac_code) = evdev_to_macos(code) else {
                    return;
                };
                // SAFETY: CoreGraphics keyboard event injection.
                unsafe {
                    let ev = CGEventCreateKeyboardEvent(ptr::null(), mac_code, pressed);
                    if !ev.is_null() {
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
            }
            KvmEvent::Ping | KvmEvent::Pong { .. } => {}
        }
    }
}

struct ActiveCapture {
    edge: KvmEdge,
    target: SocketAddr,
    return_tracker: VirtualReturnTracker,
    last_esc_press: Option<Instant>,
}

struct TapContext {
    tap: AtomicPtr<c_void>,
    socket: UdpSocket,
    topology: KvmTopology,
    health: Arc<SharedPeerHealth>,
    last_error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    captured: Mutex<Option<ActiveCapture>>,
    cooldown_until: Mutex<Option<Instant>>,
    prev_flags: Mutex<u64>,
}

impl TapContext {
    fn release_capture(&self, send_leave: bool) {
        let active = self.captured.lock().ok().and_then(|mut g| g.take());
        let Some(cap) = active else {
            return;
        };
        if send_leave {
            let _ = self.socket.send_to(&KvmEvent::Leave.encode(), cap.target);
        }
        restore_local_cursor();
        // Nudge cursor 12px away from the edge so moving slightly does not immediately re-enter.
        let (w, h) = display_bounds();
        if let Some((cx, cy)) = current_cursor_pos() {
            let (nx, ny) = match cap.edge {
                KvmEdge::Left => (14.0, cy),
                KvmEdge::Right => ((w - 15.0).max(0.0), cy),
                KvmEdge::Top => (cx, 14.0),
                KvmEdge::Bottom => (cx, (h - 15.0).max(0.0)),
                KvmEdge::Disabled => (cx, cy),
            };
            // SAFETY: Safe nudge back onto local display.
            unsafe {
                let _ = CGWarpMouseCursorPosition(CGPoint { x: nx, y: ny });
            }
        }
        if let Ok(mut cd) = self.cooldown_until.lock() {
            *cd = Some(Instant::now() + Duration::from_millis(260));
        }
    }
}

extern "C" fn event_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` points to `Arc<TapContext>` kept alive for the entire CFRunLoop.
    let ctx = unsafe { &*(user_info.cast::<TapContext>()) };

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        // Safety first: release cursor if tap was ever disabled so mouse can never stay locked.
        ctx.release_capture(true);
        let tap_ptr = ctx.tap.load(Ordering::Acquire);
        if !ctx.stop.load(Ordering::Acquire) && !tap_ptr.is_null() {
            // SAFETY: Re-enable our own event tap.
            unsafe {
                CGEventTapEnable(tap_ptr, true);
            }
        }
        return event;
    }

    if ctx.stop.load(Ordering::Acquire) {
        ctx.release_capture(true);
        return event;
    }

    if ctx.health.take_leave_request() {
        ctx.release_capture(false);
        return event;
    }

    // Check if we are currently forwarding input to a remote peer.
    let is_captured = ctx
        .captured
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|c| c.target))
        .is_some();

    if !is_captured {
        if matches!(
            event_type,
            K_CG_EVENT_MOUSE_MOVED
                | K_CG_EVENT_LEFT_MOUSE_DRAGGED
                | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
                | K_CG_EVENT_OTHER_MOUSE_DRAGGED
        ) {
            if ctx
                .cooldown_until
                .lock()
                .ok()
                .and_then(|g| *g)
                .is_some_and(|until| Instant::now() < until)
            {
                return event;
            }
            if !is_accessibility_trusted() {
                return event;
            }
            // SAFETY: `event` is a valid non-null CGEventRef.
            let loc = unsafe { CGEventGetLocation(event) };
            let (w, h) = display_bounds();
            if let Some((edge, rel_pos, target)) =
                detect_edge_crossing(loc.x, loc.y, w, h, &ctx.topology.edge_targets)
            {
                // CRITICAL ANTI-FREEZE GATE: never lock the Mac mouse unless the remote
                // peer has confirmed `Pong { ready: true }` within the last 3 seconds!
                if !ctx.health.is_peer_ready(target.ip()) {
                    if ctx.health.is_peer_not_ready(target.ip())
                        && let Ok(mut err) = ctx.last_error.lock()
                    {
                        *err =
                            Some("对端键鼠注入尚未就绪（请先在 Linux 端开启键鼠共享）".to_string());
                    }
                    return event;
                }
                let _ = ctx
                    .socket
                    .send_to(&KvmEvent::Enter { edge, rel_pos }.encode(), target);
                if let Ok(mut guard) = ctx.captured.lock() {
                    *guard = Some(ActiveCapture {
                        edge,
                        target,
                        return_tracker: VirtualReturnTracker::new(edge),
                        last_esc_press: None,
                    });
                }
                // SAFETY: Lock cursor visually & physically only AFTER verifying peer readiness.
                unsafe {
                    let _ = CGAssociateMouseAndMouseCursorPosition(false);
                    let _ = CGDisplayHideCursor(CGMainDisplayID());
                }
                return ptr::null_mut();
            }
        }
        return event;
    }

    // Currently captured: verify peer is still alive, otherwise auto-release immediately.
    let target_opt = ctx
        .captured
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|c| c.target));
    let Some(target) = target_opt else {
        return event;
    };
    if !ctx.health.is_peer_ready(target.ip()) {
        ctx.release_capture(true);
        return event;
    }

    match event_type {
        K_CG_EVENT_MOUSE_MOVED
        | K_CG_EVENT_LEFT_MOUSE_DRAGGED
        | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
        | K_CG_EVENT_OTHER_MOUSE_DRAGGED => {
            // SAFETY: Valid mouse CGEventRef.
            let (dx, dy) = unsafe {
                (
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as i32,
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as i32,
                )
            };
            if dx != 0 || dy != 0 {
                let should_return = ctx
                    .captured
                    .lock()
                    .ok()
                    .and_then(|mut g| {
                        g.as_mut()
                            .map(|c| c.return_tracker.update(f64::from(dx), f64::from(dy)))
                    })
                    .unwrap_or(false);
                if should_return {
                    ctx.release_capture(true);
                    return ptr::null_mut();
                }
                let _ = ctx
                    .socket
                    .send_to(&KvmEvent::MouseMove { dx, dy }.encode(), target);
            }
            ptr::null_mut()
        }
        K_CG_EVENT_LEFT_MOUSE_DOWN => {
            let _ = ctx.socket.send_to(
                &KvmEvent::MouseButton {
                    button: 1,
                    pressed: true,
                }
                .encode(),
                target,
            );
            ptr::null_mut()
        }
        K_CG_EVENT_LEFT_MOUSE_UP => {
            let _ = ctx.socket.send_to(
                &KvmEvent::MouseButton {
                    button: 1,
                    pressed: false,
                }
                .encode(),
                target,
            );
            ptr::null_mut()
        }
        K_CG_EVENT_RIGHT_MOUSE_DOWN => {
            let _ = ctx.socket.send_to(
                &KvmEvent::MouseButton {
                    button: 2,
                    pressed: true,
                }
                .encode(),
                target,
            );
            ptr::null_mut()
        }
        K_CG_EVENT_RIGHT_MOUSE_UP => {
            let _ = ctx.socket.send_to(
                &KvmEvent::MouseButton {
                    button: 2,
                    pressed: false,
                }
                .encode(),
                target,
            );
            ptr::null_mut()
        }
        K_CG_EVENT_OTHER_MOUSE_DOWN => {
            let _ = ctx.socket.send_to(
                &KvmEvent::MouseButton {
                    button: 3,
                    pressed: true,
                }
                .encode(),
                target,
            );
            ptr::null_mut()
        }
        K_CG_EVENT_OTHER_MOUSE_UP => {
            let _ = ctx.socket.send_to(
                &KvmEvent::MouseButton {
                    button: 3,
                    pressed: false,
                }
                .encode(),
                target,
            );
            ptr::null_mut()
        }
        K_CG_EVENT_SCROLL_WHEEL => {
            // SAFETY: Valid scroll CGEventRef.
            let (dy, dx) = unsafe {
                (
                    CGEventGetIntegerValueField(event, K_CG_SCROLL_EVENT_POINT_DELTA_AXIS1),
                    CGEventGetIntegerValueField(event, K_CG_SCROLL_EVENT_POINT_DELTA_AXIS2),
                )
            };
            let sy = (dy / 4).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            let sx = (dx / 4).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            if sx != 0 || sy != 0 {
                let _ = ctx
                    .socket
                    .send_to(&KvmEvent::MouseScroll { dx: sx, dy: sy }.encode(), target);
            }
            ptr::null_mut()
        }
        K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP => {
            let pressed = event_type == K_CG_EVENT_KEY_DOWN;
            // SAFETY: Valid keyboard CGEventRef.
            let (mac_code, flags) = unsafe {
                (
                    CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16,
                    CGEventGetFlags(event),
                )
            };

            // Emergency escape hatches: Ctrl+Option+Esc OR Double-Tap Esc within 450ms!
            if pressed && mac_code == MAC_KEY_ESC {
                let ctrl_alt = (flags & K_CG_EVENT_FLAG_MASK_CONTROL != 0)
                    && (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE != 0);
                let double_esc = ctx
                    .captured
                    .lock()
                    .ok()
                    .map(|mut g| {
                        if let Some(cap) = g.as_mut() {
                            let now = Instant::now();
                            let hit = cap.last_esc_press.is_some_and(|prev| {
                                now.duration_since(prev) <= Duration::from_millis(450)
                            });
                            cap.last_esc_press = Some(now);
                            hit
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if ctrl_alt || double_esc {
                    ctx.release_capture(true);
                    return ptr::null_mut();
                }
            }

            if let Some(evdev_code) = macos_to_evdev(mac_code) {
                let _ = ctx.socket.send_to(
                    &KvmEvent::Key {
                        code: evdev_code,
                        pressed,
                    }
                    .encode(),
                    target,
                );
            }
            ptr::null_mut()
        }
        K_CG_EVENT_FLAGS_CHANGED => {
            // SAFETY: Valid modifier flags CGEventRef.
            let (mac_code, flags) = unsafe {
                (
                    CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16,
                    CGEventGetFlags(event),
                )
            };
            let prev = ctx
                .prev_flags
                .lock()
                .map(|mut g| {
                    let old = *g;
                    *g = flags;
                    old
                })
                .unwrap_or(0);
            let mask = match mac_code {
                0x38 | 0x3C => K_CG_EVENT_FLAG_MASK_SHIFT,
                0x3B | 0x3E => K_CG_EVENT_FLAG_MASK_CONTROL,
                0x3A | 0x3D => K_CG_EVENT_FLAG_MASK_ALTERNATE,
                0x37 | 0x36 => K_CG_EVENT_FLAG_MASK_COMMAND,
                _ => 0,
            };
            if mask != 0
                && ((flags ^ prev) & mask != 0)
                && let Some(evdev_code) = macos_to_evdev(mac_code)
            {
                let pressed = (flags & mask) != 0;
                let _ = ctx.socket.send_to(
                    &KvmEvent::Key {
                        code: evdev_code,
                        pressed,
                    }
                    .encode(),
                    target,
                );
            }
            ptr::null_mut()
        }
        _ => event,
    }
}

pub(crate) fn run_edge_sender(
    stop: Arc<AtomicBool>,
    socket: UdpSocket,
    topology: KvmTopology,
    health: Arc<SharedPeerHealth>,
    last_error: Arc<Mutex<Option<String>>>,
) {
    let _restore_guard = CursorRestoreGuard;
    if topology.edge_targets.is_empty() {
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(120));
        }
        return;
    }

    let mask: u64 = (1 << K_CG_EVENT_MOUSE_MOVED)
        | (1 << K_CG_EVENT_LEFT_MOUSE_DOWN)
        | (1 << K_CG_EVENT_LEFT_MOUSE_UP)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_UP)
        | (1 << K_CG_EVENT_OTHER_MOUSE_DOWN)
        | (1 << K_CG_EVENT_OTHER_MOUSE_UP)
        | (1 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_OTHER_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_SCROLL_WHEEL)
        | (1 << K_CG_EVENT_KEY_DOWN)
        | (1 << K_CG_EVENT_KEY_UP)
        | (1 << K_CG_EVENT_FLAGS_CHANGED);

    let ctx = Arc::new(TapContext {
        tap: AtomicPtr::new(ptr::null_mut()),
        socket,
        topology,
        health: health.clone(),
        last_error: last_error.clone(),
        stop: stop.clone(),
        captured: Mutex::new(None),
        cooldown_until: Mutex::new(None),
        prev_flags: Mutex::new(0),
    });

    // SAFETY: `ctx_ptr` stays alive until after `CFRunLoopRun()` returns and source is removed.
    let ctx_ptr = Arc::as_ptr(&ctx).cast_mut().cast::<c_void>();
    let tap = unsafe {
        CGEventTapCreate(
            K_CG_SESSION_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_DEFAULT,
            mask,
            event_tap_callback,
            ctx_ptr,
        )
    };

    if tap.is_null() {
        if let Ok(mut err) = last_error.lock() {
            *err = Some(
                "创建 macOS 键鼠事件监听失败：请在「系统设置 → 隐私与安全性 → 辅助功能」勾选 Manis Pocket 并重启"
                    .to_string(),
            );
        }
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(120));
        }
        return;
    }

    ctx.tap.store(tap, Ordering::Release);

    // Watchdog thread: guarantees immediate release when remote sends Leave, heartbeat
    // times out, or KVM stops — even if the user isn't moving the mouse at all!
    let ctx_watch = ctx.clone();
    let stop_watch = stop.clone();
    let watchdog = thread::Builder::new()
        .name("manis-kvm-mac-watchdog".into())
        .spawn(move || {
            while !stop_watch.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(80));
                if ctx_watch.health.take_leave_request() {
                    ctx_watch.release_capture(false);
                }
                let timed_out = ctx_watch
                    .captured
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|c| c.target.ip()))
                    .is_some_and(|ip| !ctx_watch.health.is_peer_ready(ip));
                if timed_out {
                    ctx_watch.release_capture(true);
                }
            }
            ctx_watch.release_capture(true);
            wake_run_loop();
        })
        .ok();

    // SAFETY: Attach CGEventTap to this thread's CFRunLoop and run until `stop()` wakes it.
    unsafe {
        let source = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
        let run_loop = CFRunLoopGetCurrent();
        if !source.is_null() && !run_loop.is_null() {
            CFRetain(run_loop.cast::<c_void>());
            if let Ok(mut slot) = ACTIVE_RUN_LOOP.lock() {
                *slot = Some(RunLoopPtr(run_loop));
            }
            CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            CFRunLoopRun();
            CGEventTapEnable(tap, false);
            CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
            if let Ok(mut slot) = ACTIVE_RUN_LOOP.lock() {
                *slot = None;
            }
            CFRelease(run_loop.cast::<c_void>());
            CFRelease(source.cast::<c_void>());
        }
        CFRelease(tap.cast::<c_void>());
    }

    ctx.release_capture(true);
    if let Some(handle) = watchdog {
        let _ = handle.join();
    }
}
