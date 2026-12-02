//! Zero-permission Linux native KVM backend (following the `lan-mouse` design).
//!
//! Injection priority (no root / no `/dev/uinput` required on Hyprland, Omarchy, Sway, X11):
//! 1. **Wayland native** (`zwlr_virtual_pointer_v1` + `zwp_virtual_keyboard_v1`)
//! 2. **X11 XTest** (`x11rb::protocol::xtest`)
//! 3. **`/dev/uinput`** fallback (for compositors lacking wlr virtual input protocols)
//!
//! Edge capture (Linux → macOS / Windows bidirectional control):
//! - **Wayland native** (`zwlr_layer_shell_v1` 1px transparent edge barrier +
//!   `zwp_pointer_constraints_v1` + `zwp_relative_pointer_v1`), gated on remote
//!   `Pong { ready: true }` with virtual return, remote `Leave`, and double-Esc escape.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use xkbcommon::xkb;

use crate::collab::KvmEdge;

use super::keymap::{
    EVDEV_KEY_ESC, EVDEV_KEY_LEFTALT, EVDEV_KEY_LEFTCTRL, EVDEV_KEY_RIGHTALT, EVDEV_KEY_RIGHTCTRL,
};
use super::{KvmEvent, KvmTopology, SharedPeerHealth, VirtualReturnTracker, opposite_edge};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Creates an unlinked temporary file backed by `bytes` suitable for passing as a Wayland fd
/// (works on every Linux kernel without requiring raw `libc::memfd_create`).
fn create_shm_tempfile(prefix: &str, bytes: &[u8]) -> std::io::Result<std::fs::File> {
    let path = std::env::temp_dir().join(format!(
        "manis-{prefix}-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let _ = std::fs::remove_file(&path);
    file.write_all(bytes)?;
    file.flush()?;
    Ok(file)
}

fn wayland_timestamp_ms(origin: Instant) -> u32 {
    origin.elapsed().as_millis() as u32
}

pub(crate) fn platform_preflight_warning() -> Option<String> {
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Unified Linux Input Injector: Wayland virtual input → X11 XTest → /dev/uinput
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) enum PlatformInjector {
    Wayland(Box<WaylandInjector>),
    XTest(Box<XTestInjector>),
    Uinput(UinputInjector),
}

impl PlatformInjector {
    pub(crate) fn new() -> Result<Self, String> {
        let mut errors = Vec::new();

        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            match WaylandInjector::new() {
                Ok(wl) => return Ok(Self::Wayland(Box::new(wl))),
                Err(err) => errors.push(format!("Wayland: {err}")),
            }
        }

        if std::env::var_os("DISPLAY").is_some() {
            match XTestInjector::new() {
                Ok(xt) => return Ok(Self::XTest(Box::new(xt))),
                Err(err) => errors.push(format!("X11 XTest: {err}")),
            }
        }

        match UinputInjector::new() {
            Ok(ui) => Ok(Self::Uinput(ui)),
            Err(err) => {
                errors.push(format!("uinput: {err}"));
                Err(format!("Linux 键鼠注入初始化失败（{}）", errors.join("；")))
            }
        }
    }

    pub(crate) fn backend_name(&self) -> &'static str {
        match self {
            Self::Wayland(_) => "Wayland 原生引擎 (零权限)",
            Self::XTest(_) => "X11 XTest 引擎 (零权限)",
            Self::Uinput(_) => "Linux uinput 引擎",
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        true
    }

    pub(crate) fn apply(&mut self, event: KvmEvent, _socket: &UdpSocket, _src: SocketAddr) {
        match self {
            Self::Wayland(wl) => wl.apply(event),
            Self::XTest(xt) => xt.apply(event),
            Self::Uinput(ui) => ui.apply(event),
        }
    }
}

// ── 1. Wayland zero-permission virtual pointer + virtual keyboard ────────────

struct WlInjectState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlInjectState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(WlInjectState: ignore wl_seat::WlSeat);
delegate_noop!(WlInjectState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(WlInjectState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(WlInjectState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(WlInjectState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

pub(crate) struct WaylandInjector {
    conn: Connection,
    _queue: EventQueue<WlInjectState>,
    vptr: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    vkb: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    xkb_state: Option<xkb::State>,
    origin: Instant,
}

impl WaylandInjector {
    fn new() -> Result<Self, String> {
        let conn =
            Connection::connect_to_env().map_err(|e| format!("无法连接 Wayland 合成器: {e}"))?;
        let (globals, mut queue) = registry_queue_init::<WlInjectState>(&conn)
            .map_err(|e| format!("Wayland registry 初始化失败: {e}"))?;
        let qh = queue.handle();

        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=9, ())
            .map_err(|e| format!("缺少 wl_seat: {e}"))?;
        let ptr_mgr: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 1..=2, ())
            .map_err(|_| "当前 Wayland 合成器不支持 zwlr_virtual_pointer_v1".to_string())?;
        let vptr = ptr_mgr.create_virtual_pointer(Some(&seat), &qh, ());

        let mut vkb = None;
        let mut xkb_state = None;
        if let Ok(kb_mgr) = globals
            .bind::<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _, _>(
                &qh,
                1..=1,
                (),
            )
        {
            let keyboard = kb_mgr.create_virtual_keyboard(&seat, &qh, ());
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            if let Some(keymap) = xkb::Keymap::new_from_names(
                &ctx,
                "",
                "",
                "us",
                "",
                None,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            ) {
                let mut text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
                text.push('\0');
                if let Ok(file) = create_shm_tempfile("xkb-keymap", text.as_bytes()) {
                    keyboard.keymap(
                        wl_keyboard::KeymapFormat::XkbV1 as u32,
                        file.as_fd(),
                        text.len() as u32,
                    );
                    xkb_state = Some(xkb::State::new(&keymap));
                }
            }
            vkb = Some(keyboard);
        }

        let mut state = WlInjectState;
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland 虚拟键鼠握手失败: {e}"))?;

        Ok(Self {
            conn,
            _queue: queue,
            vptr,
            vkb,
            xkb_state,
            origin: Instant::now(),
        })
    }

    fn apply(&mut self, event: KvmEvent) {
        let ts = wayland_timestamp_ms(self.origin);
        match event {
            KvmEvent::Enter { edge, rel_pos } => {
                const EXTENT: u32 = 10_000;
                let rel = (rel_pos.clamp(0.0, 1.0) * (EXTENT as f32)).round() as u32;
                let entered = opposite_edge(edge);
                let (x, y) = match entered {
                    KvmEdge::Left => (20, rel),
                    KvmEdge::Right => (EXTENT - 20, rel),
                    KvmEdge::Top => (rel, 20),
                    KvmEdge::Bottom => (rel, EXTENT - 20),
                    KvmEdge::Disabled => (EXTENT / 2, EXTENT / 2),
                };
                self.vptr.motion_absolute(ts, x, y, EXTENT, EXTENT);
                self.vptr.frame();
            }
            KvmEvent::MouseMove { dx, dy } => {
                if dx != 0 || dy != 0 {
                    self.vptr.motion(ts, f64::from(dx), f64::from(dy));
                    self.vptr.frame();
                }
            }
            KvmEvent::MouseButton { button, pressed } => {
                let code = match button {
                    1 => BTN_LEFT,
                    2 => BTN_RIGHT,
                    3 => BTN_MIDDLE,
                    _ => return,
                };
                let state = if pressed {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                };
                self.vptr.button(ts, code, state);
                self.vptr.frame();
            }
            KvmEvent::MouseScroll { dx, dy } => {
                if dy != 0 {
                    // Wayland vertical axis: positive scrolls down, so invert macOS-upward delta.
                    self.vptr
                        .axis(ts, wl_pointer::Axis::VerticalScroll, -f64::from(dy) * 15.0);
                }
                if dx != 0 {
                    self.vptr
                        .axis(ts, wl_pointer::Axis::HorizontalScroll, f64::from(dx) * 15.0);
                }
                self.vptr.frame();
            }
            KvmEvent::Key { code, pressed } => {
                if let Some(ref vkb) = self.vkb {
                    let key_state = u32::from(pressed);
                    vkb.key(ts, u32::from(code), key_state);
                    if let Some(ref mut xkb_st) = self.xkb_state {
                        let dir = if pressed {
                            xkb::KeyDirection::Down
                        } else {
                            xkb::KeyDirection::Up
                        };
                        xkb_st.update_key(xkb::Keycode::new(u32::from(code) + 8), dir);
                        let depressed = xkb_st.serialize_mods(xkb::STATE_MODS_DEPRESSED);
                        let latched = xkb_st.serialize_mods(xkb::STATE_MODS_LATCHED);
                        let locked = xkb_st.serialize_mods(xkb::STATE_MODS_LOCKED);
                        let group = xkb_st.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
                        vkb.modifiers(depressed, latched, locked, group);
                    }
                }
            }
            KvmEvent::Leave | KvmEvent::Ping | KvmEvent::Pong { .. } => {}
        }
        let _ = self.conn.flush();
    }
}

impl Drop for WaylandInjector {
    fn drop(&mut self) {
        self.vptr.destroy();
        if let Some(ref vkb) = self.vkb {
            vkb.destroy();
        }
        let _ = self.conn.flush();
    }
}

// ── 2. X11 zero-permission XTest fallback ────────────────────────────────────

pub(crate) struct XTestInjector {
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    screen_w: i16,
    screen_h: i16,
}

impl XTestInjector {
    fn new() -> Result<Self, String> {
        use x11rb::connection::Connection as _;

        let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("无法连接 X11: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        Ok(Self {
            root: screen.root,
            screen_w: screen.width_in_pixels as i16,
            screen_h: screen.height_in_pixels as i16,
            conn,
        })
    }

    fn apply(&mut self, event: KvmEvent) {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
            MOTION_NOTIFY_EVENT,
        };
        use x11rb::protocol::xtest::ConnectionExt as _;

        match event {
            KvmEvent::Enter { edge, rel_pos } => {
                let rel = rel_pos.clamp(0.0, 1.0);
                let entered = opposite_edge(edge);
                let (x, y) = match entered {
                    KvmEdge::Left => (6, (f32::from(self.screen_h) * rel) as i16),
                    KvmEdge::Right => (
                        (self.screen_w - 7).max(0),
                        (f32::from(self.screen_h) * rel) as i16,
                    ),
                    KvmEdge::Top => ((f32::from(self.screen_w) * rel) as i16, 6),
                    KvmEdge::Bottom => (
                        (f32::from(self.screen_w) * rel) as i16,
                        (self.screen_h - 7).max(0),
                    ),
                    KvmEdge::Disabled => (self.screen_w / 2, self.screen_h / 2),
                };
                // detail=0 => absolute coordinates in XTest MotionNotify.
                let _ = self
                    .conn
                    .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, self.root, x, y, 0);
            }
            KvmEvent::MouseMove { dx, dy } => {
                // detail=1 => relative motion delta in XTest MotionNotify.
                let _ = self.conn.xtest_fake_input(
                    MOTION_NOTIFY_EVENT,
                    1,
                    0,
                    self.root,
                    dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                    dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                    0,
                );
            }
            KvmEvent::MouseButton { button, pressed } => {
                let x_btn = match button {
                    1 => 1,
                    2 => 3,
                    3 => 2,
                    _ => return,
                };
                let ev = if pressed {
                    BUTTON_PRESS_EVENT
                } else {
                    BUTTON_RELEASE_EVENT
                };
                let _ = self.conn.xtest_fake_input(ev, x_btn, 0, self.root, 0, 0, 0);
            }
            KvmEvent::MouseScroll { dx, dy } => {
                if dy != 0 {
                    let btn = if dy > 0 { 4 } else { 5 };
                    let _ =
                        self.conn
                            .xtest_fake_input(BUTTON_PRESS_EVENT, btn, 0, self.root, 0, 0, 0);
                    let _ = self.conn.xtest_fake_input(
                        BUTTON_RELEASE_EVENT,
                        btn,
                        0,
                        self.root,
                        0,
                        0,
                        0,
                    );
                }
                if dx != 0 {
                    let btn = if dx > 0 { 7 } else { 6 };
                    let _ =
                        self.conn
                            .xtest_fake_input(BUTTON_PRESS_EVENT, btn, 0, self.root, 0, 0, 0);
                    let _ = self.conn.xtest_fake_input(
                        BUTTON_RELEASE_EVENT,
                        btn,
                        0,
                        self.root,
                        0,
                        0,
                        0,
                    );
                }
            }
            KvmEvent::Key { code, pressed } => {
                let x11_keycode = (code.saturating_add(8)).min(255) as u8;
                let ev = if pressed {
                    KEY_PRESS_EVENT
                } else {
                    KEY_RELEASE_EVENT
                };
                let _ = self
                    .conn
                    .xtest_fake_input(ev, x11_keycode, 0, self.root, 0, 0, 0);
            }
            KvmEvent::Leave | KvmEvent::Ping | KvmEvent::Pong { .. } => {}
        }
        let _ = self.conn.flush();
    }
}

// ── 3. `/dev/uinput` last-resort fallback ────────────────────────────────────

pub(crate) struct UinputInjector {
    file: std::fs::File,
}

impl UinputInjector {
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
            .map_err(|err| format!("无法打开 /dev/uinput ({err})"))?;
        let fd = file.as_raw_fd();

        // SAFETY: Standard Linux uinput setup ioctls on an open `/dev/uinput` fd.
        unsafe {
            ioctl(fd, UI_SET_EVBIT, EV_KEY);
            ioctl(fd, UI_SET_EVBIT, EV_REL);
            for rel in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
                ioctl(fd, UI_SET_RELBIT, rel);
            }
            for btn in [BTN_LEFT as i32, BTN_RIGHT as i32, BTN_MIDDLE as i32] {
                ioctl(fd, UI_SET_KEYBIT, btn);
            }
            for key in 1..=248 {
                ioctl(fd, UI_SET_KEYBIT, key);
            }
            let mut setup = UinputSetup {
                id: InputId {
                    bustype: 0x03,
                    vendor: 0x1d6b,
                    product: 0x0104,
                    version: 1,
                },
                name: [0u8; 80],
                ff_effects_max: 0,
            };
            let label = b"Manis Pocket Virtual KVM";
            setup.name[..label.len()].copy_from_slice(label);
            if ioctl(fd, UI_DEV_SETUP, &raw const setup) < 0 || ioctl(fd, UI_DEV_CREATE) < 0 {
                return Err("初始化 /dev/uinput 虚拟设备失败".to_string());
            }
        }
        Ok(Self { file })
    }

    fn emit(&mut self, kind: u16, code: u16, value: i32) {
        #[repr(C)]
        struct InputEvent {
            tv_sec: i64,
            tv_usec: i64,
            kind: u16,
            code: u16,
            value: i32,
        }
        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            kind,
            code,
            value,
        };
        // SAFETY: `InputEvent` is `#[repr(C)]` plain data with no padding holes.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&raw const ev).cast::<u8>(),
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
                    1 => BTN_LEFT as u16,
                    2 => BTN_RIGHT as u16,
                    3 => BTN_MIDDLE as u16,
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
            KvmEvent::Enter { .. } | KvmEvent::Leave | KvmEvent::Ping | KvmEvent::Pong { .. } => {}
        }
    }
}

impl Drop for UinputInjector {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        const UI_DEV_DESTROY: u64 = 0x5502;
        unsafe extern "C" {
            fn ioctl(fd: i32, request: u64, ...) -> i32;
        }
        // SAFETY: Clean up created uinput device on drop.
        unsafe {
            ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Wayland Native 1px Edge Barrier Capture (Hyprland / Omarchy / Sway / wlroots)
// ─────────────────────────────────────────────────────────────────────────────

struct EdgeBarrier {
    edge: KvmEdge,
    target: SocketAddr,
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    width: u32,
    height: u32,
}

struct ActiveWlCapture {
    edge: KvmEdge,
    target: SocketAddr,
    locked_pointer: zwp_locked_pointer_v1::ZwpLockedPointerV1,
    return_tracker: VirtualReturnTracker,
    last_esc_press: Option<Instant>,
    ctrl_held: bool,
    alt_held: bool,
}

struct WlCaptureState {
    socket: UdpSocket,
    health: Arc<SharedPeerHealth>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    rel_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    pointer_constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    rel_pointer_mgr: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    buffer: Option<wl_buffer::WlBuffer>,
    barriers: Vec<EdgeBarrier>,
    surface_to_idx: HashMap<wayland_client::backend::ObjectId, usize>,
    captured: Option<ActiveWlCapture>,
    cooldown_until: Option<Instant>,
}

impl WlCaptureState {
    fn release(&mut self, send_leave: bool) {
        let Some(cap) = self.captured.take() else {
            return;
        };
        if send_leave {
            let _ = self.socket.send_to(&KvmEvent::Leave.encode(), cap.target);
        }
        cap.locked_pointer.destroy();
        for b in &self.barriers {
            if b.edge == cap.edge {
                b.layer_surface
                    .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
                b.surface.commit();
            }
        }
        self.cooldown_until = Some(Instant::now() + Duration::from_millis(260));
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlCaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlCaptureState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                let ptr = seat.get_pointer(qh, ());
                if let Some(ref mgr) = state.rel_pointer_mgr {
                    state.rel_pointer = Some(mgr.get_relative_pointer(&ptr, qh, ()));
                }
                state.pointer = Some(ptr);
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, usize> for WlCaptureState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        idx: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            layer_surface.ack_configure(serial);
            if let Some(barrier) = state.barriers.get_mut(*idx) {
                barrier.width = width.max(1);
                barrier.height = height.max(1);
                if let Some(ref buf) = state.buffer {
                    barrier.surface.attach(Some(buf), 0, 0);
                    barrier
                        .surface
                        .damage(0, 0, width.max(1) as i32, height.max(1) as i32);
                }
                barrier.surface.commit();
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WlCaptureState {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                if state.captured.is_some() {
                    return;
                }
                if state
                    .cooldown_until
                    .is_some_and(|until| Instant::now() < until)
                {
                    return;
                }
                let Some(&idx) = state.surface_to_idx.get(&surface.id()) else {
                    return;
                };
                let Some(barrier) = state.barriers.get(idx) else {
                    return;
                };
                if !state.health.is_peer_ready(barrier.target.ip()) {
                    return;
                }
                let Some(ref constraints) = state.pointer_constraints else {
                    return;
                };

                let rel_pos = match barrier.edge {
                    KvmEdge::Left | KvmEdge::Right => {
                        (surface_y / f64::from(barrier.height.max(1))).clamp(0.0, 1.0) as f32
                    }
                    KvmEdge::Top | KvmEdge::Bottom => {
                        (surface_x / f64::from(barrier.width.max(1))).clamp(0.0, 1.0) as f32
                    }
                    KvmEdge::Disabled => 0.5,
                };
                let _ = state.socket.send_to(
                    &KvmEvent::Enter {
                        edge: barrier.edge,
                        rel_pos,
                    }
                    .encode(),
                    barrier.target,
                );

                // Hide local cursor & lock pointer to our 1px overlay barrier surface.
                pointer.set_cursor(serial, None, 0, 0);
                let locked = constraints.lock_pointer(
                    &barrier.surface,
                    pointer,
                    None,
                    zwp_pointer_constraints_v1::Lifetime::Persistent,
                    qh,
                    (),
                );
                barrier.layer_surface.set_keyboard_interactivity(
                    zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
                );
                barrier.surface.commit();

                state.captured = Some(ActiveWlCapture {
                    edge: barrier.edge,
                    target: barrier.target,
                    locked_pointer: locked,
                    return_tracker: VirtualReturnTracker::new(barrier.edge),
                    last_esc_press: None,
                    ctrl_held: false,
                    alt_held: false,
                });
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                let Some(ref cap) = state.captured else {
                    return;
                };
                let mapped = match button {
                    BTN_LEFT => 1,
                    BTN_RIGHT => 2,
                    BTN_MIDDLE => 3,
                    _ => return,
                };
                let pressed = btn_state == wl_pointer::ButtonState::Pressed;
                let _ = state.socket.send_to(
                    &KvmEvent::MouseButton {
                        button: mapped,
                        pressed,
                    }
                    .encode(),
                    cap.target,
                );
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(ax),
                value,
                ..
            } => {
                let Some(ref cap) = state.captured else {
                    return;
                };
                let step = (value / 15.0).round().clamp(-32.0, 32.0) as i16;
                if step == 0 {
                    return;
                }
                let (dx, dy) = match ax {
                    wl_pointer::Axis::VerticalScroll => (0, -step),
                    wl_pointer::Axis::HorizontalScroll => (step, 0),
                    _ => return,
                };
                let _ = state
                    .socket
                    .send_to(&KvmEvent::MouseScroll { dx, dy }.encode(), cap.target);
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for WlCaptureState {
    fn event(
        state: &mut Self,
        _proxy: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            let (target, should_return) = match state.captured.as_mut() {
                Some(cap) => (
                    cap.target,
                    cap.return_tracker.update(dx_unaccel, dy_unaccel),
                ),
                None => return,
            };
            if should_return {
                state.release(true);
                return;
            }
            let dx = dx_unaccel.round() as i32;
            let dy = dy_unaccel.round() as i32;
            if dx != 0 || dy != 0 {
                let _ = state
                    .socket
                    .send_to(&KvmEvent::MouseMove { dx, dy }.encode(), target);
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WlCaptureState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(key_state),
            ..
        } = event
        {
            let pressed = key_state == wl_keyboard::KeyState::Pressed;
            let code = key as u16;
            let (target, escape_now) = match state.captured.as_mut() {
                Some(cap) => {
                    if code == EVDEV_KEY_LEFTCTRL || code == EVDEV_KEY_RIGHTCTRL {
                        cap.ctrl_held = pressed;
                    }
                    if code == EVDEV_KEY_LEFTALT || code == EVDEV_KEY_RIGHTALT {
                        cap.alt_held = pressed;
                    }
                    let mut esc_hit = false;
                    if pressed && code == EVDEV_KEY_ESC {
                        let now = Instant::now();
                        let double_esc = cap.last_esc_press.is_some_and(|prev| {
                            now.duration_since(prev) <= Duration::from_millis(450)
                        });
                        cap.last_esc_press = Some(now);
                        if (cap.ctrl_held && cap.alt_held) || double_esc {
                            esc_hit = true;
                        }
                    }
                    (cap.target, esc_hit)
                }
                None => return,
            };
            if escape_now {
                state.release(true);
                return;
            }
            let _ = state
                .socket
                .send_to(&KvmEvent::Key { code, pressed }.encode(), target);
        }
    }
}

delegate_noop!(WlCaptureState: ignore wl_compositor::WlCompositor);
delegate_noop!(WlCaptureState: ignore wl_surface::WlSurface);
delegate_noop!(WlCaptureState: ignore wl_shm::WlShm);
delegate_noop!(WlCaptureState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WlCaptureState: ignore wl_buffer::WlBuffer);
delegate_noop!(WlCaptureState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(WlCaptureState: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(WlCaptureState: ignore zwp_locked_pointer_v1::ZwpLockedPointerV1);
delegate_noop!(WlCaptureState: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);

pub(crate) fn run_edge_sender(
    stop: Arc<AtomicBool>,
    socket: UdpSocket,
    topology: KvmTopology,
    health: Arc<SharedPeerHealth>,
    _last_error: Arc<Mutex<Option<String>>>,
) {
    if topology.edge_targets.is_empty() {
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(120));
        }
        return;
    }

    if run_wayland_edge_capture(stop.clone(), socket, &topology, health).is_err() {
        // Compositor does not support wlr-layer-shell / pointer-constraints; keep receiver active.
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(120));
        }
    }
}

fn run_wayland_edge_capture(
    stop: Arc<AtomicBool>,
    socket: UdpSocket,
    topology: &KvmTopology,
    health: Arc<SharedPeerHealth>,
) -> Result<(), String> {
    use std::os::fd::AsRawFd;

    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect: {e}"))?;
    let (globals, mut queue) =
        registry_queue_init::<WlCaptureState>(&conn).map_err(|e| format!("registry: {e}"))?;
    let qh = queue.handle();

    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=6, ()).map_err(|e| format!("{e}"))?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(|e| format!("{e}"))?;
    let _seat: wl_seat::WlSeat = globals.bind(&qh, 1..=9, ()).map_err(|e| format!("{e}"))?;
    let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
        globals.bind(&qh, 1..=4, ()).map_err(|e| format!("{e}"))?;
    let pointer_constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1 =
        globals.bind(&qh, 1..=1, ()).map_err(|e| format!("{e}"))?;
    let rel_pointer_mgr: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 =
        globals.bind(&qh, 1..=1, ()).map_err(|e| format!("{e}"))?;

    // 1x1 fully transparent ARGB8888 pixel buffer shared by all 1px edge barriers.
    let shm_file = create_shm_tempfile("wl-barrier", &[0u8; 4]).map_err(|e| format!("{e}"))?;
    let pool = shm.create_pool(shm_file.as_fd(), 4, &qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &qh, ());

    let mut state = WlCaptureState {
        socket,
        health,
        pointer: None,
        keyboard: None,
        rel_pointer: None,
        pointer_constraints: Some(pointer_constraints),
        rel_pointer_mgr: Some(rel_pointer_mgr),
        buffer: Some(buffer),
        barriers: Vec::new(),
        surface_to_idx: HashMap::new(),
        captured: None,
        cooldown_until: None,
    };

    for (&edge, &(_, target)) in &topology.edge_targets {
        use zwlr_layer_surface_v1::Anchor;

        let (anchor, width, height) = match edge {
            KvmEdge::Left => (Anchor::Left | Anchor::Top | Anchor::Bottom, 1, 0),
            KvmEdge::Right => (Anchor::Right | Anchor::Top | Anchor::Bottom, 1, 0),
            KvmEdge::Top => (Anchor::Top | Anchor::Left | Anchor::Right, 0, 1),
            KvmEdge::Bottom => (Anchor::Bottom | Anchor::Left | Anchor::Right, 0, 1),
            KvmEdge::Disabled => continue,
        };
        let idx = state.barriers.len();
        let surface = compositor.create_surface(&qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "manis-kvm-edge".to_string(),
            &qh,
            idx,
        );
        layer_surface.set_anchor(anchor);
        layer_surface.set_size(width, height);
        layer_surface.set_exclusive_zone(-1);
        layer_surface
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        surface.commit();

        state.surface_to_idx.insert(surface.id(), idx);
        state.barriers.push(EdgeBarrier {
            edge,
            target,
            surface,
            layer_surface,
            width: width.max(1),
            height: height.max(1),
        });
    }

    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland barrier roundtrip: {e}"))?;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x0001;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }

    while !stop.load(Ordering::Acquire) {
        let _ = queue.dispatch_pending(&mut state);
        if state.health.take_leave_request() {
            state.release(false);
        }
        if let Some(ref cap) = state.captured
            && !state.health.is_peer_ready(cap.target.ip())
        {
            state.release(true);
        }
        let _ = conn.flush();

        if let Some(guard) = queue.prepare_read() {
            let mut pfd = PollFd {
                fd: guard.connection_fd().as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            // SAFETY: Valid single-element `PollFd` pointer with 25ms timeout.
            let ready = unsafe { poll(&raw mut pfd, 1, 25) };
            if ready > 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
    }

    state.release(true);
    for b in state.barriers.drain(..) {
        b.layer_surface.destroy();
        b.surface.destroy();
    }
    let _ = conn.flush();
    Ok(())
}
