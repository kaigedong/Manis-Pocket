//! Windows native KVM backend (`user32.dll` `GetCursorPos` / `SendInput`).

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::collab::KvmEdge;

use super::{
    KvmEvent, KvmTopology, SharedPeerHealth, VirtualReturnTracker, detect_edge_crossing,
    opposite_edge,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
    dx: i32,
    dy: i32,
    mouse_data: u32,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeybdInput {
    w_vk: u16,
    w_scan: u16,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HardwareInput {
    u_msg: u32,
    w_param_l: u16,
    w_param_h: u16,
}

#[repr(C)]
union InputUnion {
    mi: MouseInput,
    ki: KeybdInput,
    hi: HardwareInput,
}

#[repr(C)]
struct Input {
    kind: u32,
    union: InputUnion,
}

const INPUT_MOUSE: u32 = 0;
const INPUT_KEYBOARD: u32 = 1;
const MOUSEEVENTF_MOVE: u32 = 0x0001;
const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
const MOUSEEVENTF_WHEEL: u32 = 0x0800;
const MOUSEEVENTF_HWHEEL: u32 = 0x01000;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const KEYEVENTF_SCANCODE: u32 = 0x0008;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const VK_LBUTTON: i32 = 0x01;
const VK_RBUTTON: i32 = 0x02;
const VK_CONTROL: i32 = 0x11;
const VK_MENU: i32 = 0x12;
const VK_ESCAPE: i32 = 0x1B;

#[link(name = "user32")]
unsafe extern "system" {
    fn GetCursorPos(lp_point: *mut Point) -> i32;
    fn SetCursorPos(x: i32, y: i32) -> i32;
    fn GetSystemMetrics(n_index: i32) -> i32;
    fn GetAsyncKeyState(v_key: i32) -> i16;
    fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
}

pub(crate) fn platform_preflight_warning() -> Option<String> {
    None
}

fn cursor_and_screen() -> Option<(f64, f64, f64, f64)> {
    // SAFETY: Standard Win32 cursor and primary screen queries.
    unsafe {
        let mut pt = Point { x: 0, y: 0 };
        if GetCursorPos(&raw mut pt) == 0 {
            return None;
        }
        let w = f64::from(GetSystemMetrics(SM_CXSCREEN).max(1));
        let h = f64::from(GetSystemMetrics(SM_CYSCREEN).max(1));
        Some((f64::from(pt.x), f64::from(pt.y), w, h))
    }
}

fn warp_cursor(x: i32, y: i32) {
    // SAFETY: Standard Win32 SetCursorPos.
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

fn key_down(vk: i32) -> bool {
    // SAFETY: Standard Win32 GetAsyncKeyState.
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

pub(crate) struct PlatformInjector;

impl PlatformInjector {
    pub(crate) fn new() -> Result<Self, String> {
        Ok(Self)
    }

    pub(crate) fn backend_name(&self) -> &'static str {
        "Win32 原生引擎"
    }

    pub(crate) fn is_ready(&self) -> bool {
        true
    }

    pub(crate) fn apply(&mut self, event: KvmEvent, _socket: &UdpSocket, _src: SocketAddr) {
        // SAFETY: Standard Win32 SendInput / SetCursorPos calls.
        unsafe {
            let w = f64::from(GetSystemMetrics(SM_CXSCREEN).max(1));
            let h = f64::from(GetSystemMetrics(SM_CYSCREEN).max(1));
            match event {
                KvmEvent::Enter { edge, rel_pos } => {
                    let rel = f64::from(rel_pos.clamp(0.0, 1.0));
                    let entered = opposite_edge(edge);
                    let (nx, ny) = match entered {
                        KvmEdge::Left => (6.0, rel * h),
                        KvmEdge::Right => ((w - 7.0).max(0.0), rel * h),
                        KvmEdge::Top => (rel * w, 6.0),
                        KvmEdge::Bottom => (rel * w, (h - 7.0).max(0.0)),
                        KvmEdge::Disabled => (w * 0.5, h * 0.5),
                    };
                    let _ = SetCursorPos(nx.round() as i32, ny.round() as i32);
                }
                KvmEvent::MouseMove { dx, dy } => {
                    let input = Input {
                        kind: INPUT_MOUSE,
                        union: InputUnion {
                            mi: MouseInput {
                                dx,
                                dy,
                                mouse_data: 0,
                                dw_flags: MOUSEEVENTF_MOVE,
                                time: 0,
                                dw_extra_info: 0,
                            },
                        },
                    };
                    let _ = SendInput(1, &raw const input, std::mem::size_of::<Input>() as i32);
                }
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
                    let input = Input {
                        kind: INPUT_MOUSE,
                        union: InputUnion {
                            mi: MouseInput {
                                dx: 0,
                                dy: 0,
                                mouse_data: 0,
                                dw_flags: flag,
                                time: 0,
                                dw_extra_info: 0,
                            },
                        },
                    };
                    let _ = SendInput(1, &raw const input, std::mem::size_of::<Input>() as i32);
                }
                KvmEvent::MouseScroll { dx, dy } => {
                    if dy != 0 {
                        let input = Input {
                            kind: INPUT_MOUSE,
                            union: InputUnion {
                                mi: MouseInput {
                                    dx: 0,
                                    dy: 0,
                                    mouse_data: (i32::from(dy) * 120) as u32,
                                    dw_flags: MOUSEEVENTF_WHEEL,
                                    time: 0,
                                    dw_extra_info: 0,
                                },
                            },
                        };
                        let _ = SendInput(1, &raw const input, std::mem::size_of::<Input>() as i32);
                    }
                    if dx != 0 {
                        let input = Input {
                            kind: INPUT_MOUSE,
                            union: InputUnion {
                                mi: MouseInput {
                                    dx: 0,
                                    dy: 0,
                                    mouse_data: (i32::from(dx) * 120) as u32,
                                    dw_flags: MOUSEEVENTF_HWHEEL,
                                    time: 0,
                                    dw_extra_info: 0,
                                },
                            },
                        };
                        let _ = SendInput(1, &raw const input, std::mem::size_of::<Input>() as i32);
                    }
                }
                KvmEvent::Key { code, pressed } => {
                    let input = Input {
                        kind: INPUT_KEYBOARD,
                        union: InputUnion {
                            ki: KeybdInput {
                                w_vk: 0,
                                w_scan: code,
                                dw_flags: KEYEVENTF_SCANCODE
                                    | if pressed { 0 } else { KEYEVENTF_KEYUP },
                                time: 0,
                                dw_extra_info: 0,
                            },
                        },
                    };
                    let _ = SendInput(1, &raw const input, std::mem::size_of::<Input>() as i32);
                }
                KvmEvent::Leave | KvmEvent::Ping | KvmEvent::Pong { .. } => {}
            }
        }
    }
}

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

    let mut active_remote: Option<(KvmEdge, SocketAddr, VirtualReturnTracker)> = None;
    let mut prev_left = false;
    let mut prev_right = false;
    let mut prev_esc = false;
    let mut last_esc_at: Option<Instant> = None;
    let mut cooldown_until: Option<Instant> = None;

    while !stop.load(Ordering::Acquire) {
        let Some((x, y, w, h)) = cursor_and_screen() else {
            thread::sleep(Duration::from_millis(25));
            continue;
        };

        if let Some((_edge, target, ref mut tracker)) = active_remote {
            let esc = key_down(VK_ESCAPE);
            let mut double_esc = false;
            if esc && !prev_esc {
                let now = Instant::now();
                double_esc = last_esc_at
                    .is_some_and(|p| now.duration_since(p) <= Duration::from_millis(450));
                last_esc_at = Some(now);
            }
            prev_esc = esc;

            let panic_combo = esc && key_down(VK_CONTROL) && key_down(VK_MENU);
            if panic_combo
                || double_esc
                || health.take_leave_request()
                || !health.is_peer_ready(target.ip())
            {
                let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
                active_remote = None;
                cooldown_until = Some(Instant::now() + Duration::from_millis(260));
                thread::sleep(Duration::from_millis(80));
                continue;
            }

            let cx = (w * 0.5).round();
            let cy = (h * 0.5).round();
            let dx = (x - cx).round() as i32;
            let dy = (y - cy).round() as i32;
            if dx != 0 || dy != 0 {
                if tracker.update(f64::from(dx), f64::from(dy)) {
                    let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
                    active_remote = None;
                    cooldown_until = Some(Instant::now() + Duration::from_millis(260));
                    thread::sleep(Duration::from_millis(80));
                    continue;
                }
                let _ = socket.send_to(&KvmEvent::MouseMove { dx, dy }.encode(), target);
                warp_cursor(cx as i32, cy as i32);
            }

            let left = key_down(VK_LBUTTON);
            let right = key_down(VK_RBUTTON);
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
            if cooldown_until.is_some_and(|u| Instant::now() < u) {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            if let Some((edge, rel_pos, target)) =
                detect_edge_crossing(x, y, w, h, &topology.edge_targets)
                && health.is_peer_ready(target.ip())
            {
                let _ = socket.send_to(&KvmEvent::Enter { edge, rel_pos }.encode(), target);
                warp_cursor((w * 0.5).round() as i32, (h * 0.5).round() as i32);
                prev_left = false;
                prev_right = false;
                prev_esc = false;
                last_esc_at = None;
                active_remote = Some((edge, target, VirtualReturnTracker::new(edge)));
                thread::sleep(Duration::from_millis(16));
                continue;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    if let Some((_, target, _)) = active_remote {
        let _ = socket.send_to(&KvmEvent::Leave.encode(), target);
    }
}
