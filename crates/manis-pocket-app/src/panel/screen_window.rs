//! WebRTC 60 FPS P2P screen-sharing viewer window (with legacy HTTP fallback).
//!
//! Signaling (`ScreenShareRequest` / `ScreenShareOffer` / `ScreenShareSignal` /
//! `ScreenShareStop`) runs over the authenticated Ed25519 libp2p connection:
//! 1. Desktop hosts immediately negotiate a WebRTC H.264 stream (LAN `host` direct
//!    with zero relay server, or optional STUN/TURN when configured in Settings).
//! 2. Decoded frames arrive already converted to GPUI's native `BGRA` byte order
//!    via SIMD `yuvutils-rs`, and every replaced `RenderImage` is explicitly
//!    dropped from GPUI's GPU sprite atlas (`cx.drop_image`) to prevent VRAM leaks.
//! 3. If a remote peer is an older build without WebRTC support, the viewer
//!    automatically falls back to the direct HTTP JPEG endpoint after a short grace period.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit as gpui;
use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Global, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, TitlebarOptions, Window, WindowBounds,
    WindowKind, WindowOptions, div, img, px, size,
};
use manis_pocket_core::history::HistoryManager;

use crate::settings::Settings;
use crate::webrtc_screen::{ScreenShareIceConfig, ViewerEvent};

const MAX_FRAME_BYTES: u64 = 12 * 1024 * 1024;
const VIEWPORT_BG: u32 = 0x111215;
const TOOLBAR_BG: u32 = 0x1B1D22;
const ONLINE_GREEN: u32 = 0x22C55E;
const DANGER_RED: u32 = 0xEF4444;
const LEGACY_FALLBACK_GRACE: Duration = Duration::from_secs(4);

/// Parameters for opening a P2P screen viewer window.
pub(crate) struct ScreenViewerRequest {
    pub peer_id: String,
    pub session_id: String,
    pub host_name: String,
    pub urls: Vec<String>,
    pub fps: u8,
    pub history: Arc<HistoryManager>,
}

struct ActiveScreenViewer {
    handle: AnyWindowHandle,
    session_id: String,
    stop_flag: Arc<AtomicBool>,
}

#[derive(Default)]
struct ScreenViewerState {
    active: Option<ActiveScreenViewer>,
}

impl Global for ScreenViewerState {}

fn ensure_state(cx: &mut App) {
    if !cx.has_global::<ScreenViewerState>() {
        cx.set_global(ScreenViewerState::default());
    }
}

/// Closes the active screen viewer window if it matches `session_id` (or unconditionally if `None`).
pub(crate) fn close(session_id: Option<&str>, cx: &mut App) {
    if !cx.has_global::<ScreenViewerState>() {
        return;
    }
    let should_close = cx
        .global::<ScreenViewerState>()
        .active
        .as_ref()
        .is_some_and(|a| session_id.is_none_or(|id| a.session_id == id));
    if !should_close {
        return;
    }
    if let Some(active) = cx.global_mut::<ScreenViewerState>().active.take() {
        active.stop_flag.store(true, Ordering::Relaxed);
        crate::webrtc_screen::stop_viewer(&active.session_id);
        let _ = active.handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }
}

/// Opens (or replaces) the WebRTC live screen viewer window.
pub(crate) fn open(request: ScreenViewerRequest, cx: &mut App) {
    ensure_state(cx);
    close(None, cx);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));
    let webrtc_active = Arc::new(AtomicBool::new(false));

    let (webrtc_tx, mut webrtc_rx) = mpsc::unbounded::<ViewerEvent>();
    let (ui_tx, ui_rx) = mpsc::unbounded::<StreamEvent>();

    let settings = Settings::load(&crate::storage_path());
    let ice_config = ScreenShareIceConfig::load(&settings);

    crate::webrtc_screen::start_viewer_session(
        request.history.clone(),
        request.peer_id.clone(),
        request.session_id.clone(),
        ice_config.clone(),
        paused_flag.clone(),
        webrtc_tx,
    );

    // Bridge WebRTC events into the unified `StreamEvent` channel and mark WebRTC active
    // on the first decoded video frame so the legacy HTTP fallback stays dormant.
    {
        let ui_tx_bridge = ui_tx.clone();
        let webrtc_active_bridge = webrtc_active.clone();
        cx.background_spawn(async move {
            while let Some(ev) = webrtc_rx.next().await {
                let mapped = match ev {
                    ViewerEvent::Frame {
                        image,
                        width,
                        height,
                        fps,
                        rtt_ms,
                        decode_ms,
                        route_label,
                    } => {
                        webrtc_active_bridge.store(true, Ordering::Release);
                        StreamEvent::Frame {
                            image,
                            width,
                            height,
                            route_label,
                            fps: Some(fps),
                            rtt_ms,
                            decode_ms: Some(decode_ms),
                        }
                    }
                    ViewerEvent::Status(msg) => StreamEvent::Status(msg),
                    ViewerEvent::Stopped(reason) => StreamEvent::Stopped(reason),
                };
                if ui_tx_bridge.unbounded_send(mapped).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    // Legacy HTTP fallback for older / Android peers that do not emit WebRTC offers.
    if !request.urls.is_empty() {
        spawn_legacy_http_fallback(
            request.urls.clone(),
            request.fps.clamp(1, 15),
            stop_flag.clone(),
            paused_flag.clone(),
            webrtc_active,
            ui_tx,
        );
    }

    let title = format!("屏幕共享 · {}", request.host_name);
    let session_id = request.session_id.clone();
    let stop_for_state = stop_flag.clone();
    let ice_summary = ice_config.summary_label();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1120.0), px(720.0)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(title)),
            appears_transparent: false,
            ..Default::default()
        }),
        window_min_size: Some(size(px(640.0), px(420.0))),
        focus: true,
        show: true,
        kind: WindowKind::Normal,
        ..Default::default()
    };

    if let Ok(handle) = cx.open_window(options, |_, cx| {
        cx.new(|cx| ScreenViewerView::new(request, ice_summary, stop_flag, paused_flag, ui_rx, cx))
    }) {
        cx.global_mut::<ScreenViewerState>().active = Some(ActiveScreenViewer {
            handle: handle.into(),
            session_id,
            stop_flag: stop_for_state,
        });
    } else {
        stop_for_state.store(true, Ordering::Relaxed);
        crate::webrtc_screen::stop_viewer(&session_id);
    }
}

enum StreamEvent {
    Frame {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
        route_label: String,
        fps: Option<f32>,
        rtt_ms: Option<u64>,
        decode_ms: Option<u64>,
    },
    Status(String),
    Stopped(String),
}

struct ScreenViewerView {
    peer_id: String,
    session_id: String,
    host_name: String,
    ice_summary: String,
    history: Arc<HistoryManager>,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    paused: bool,
    frame: Option<Arc<RenderImage>>,
    resolution: Option<(u32, u32)>,
    route_label: String,
    fps: f32,
    frame_timestamps: VecDeque<Instant>,
    rtt_ms: Option<u64>,
    decode_ms: Option<u64>,
    frame_count: u64,
    status_text: String,
    stopped: bool,
}

impl ScreenViewerView {
    fn new(
        request: ScreenViewerRequest,
        ice_summary: String,
        stop_flag: Arc<AtomicBool>,
        paused_flag: Arc<AtomicBool>,
        mut rx: mpsc::UnboundedReceiver<StreamEvent>,
        cx: &mut Context<Self>,
    ) -> Self {
        let stop_for_tick = stop_flag.clone();
        cx.spawn(async move |this, cx| {
            while let Some(first_event) = rx.next().await {
                // Coalesce any burst of pending frames so GPUI always uploads and paints
                // ONLY the absolute newest frame (zero UI queue latency).
                let mut latest_frame = None;
                let mut latest_status = None;
                let mut latest_stopped = None;

                let mut apply_raw = |ev: StreamEvent| match ev {
                    StreamEvent::Frame {
                        image,
                        width,
                        height,
                        route_label,
                        fps,
                        rtt_ms,
                        decode_ms,
                    } => {
                        latest_frame =
                            Some((image, width, height, route_label, fps, rtt_ms, decode_ms));
                    }
                    StreamEvent::Status(msg) => latest_status = Some(msg),
                    StreamEvent::Stopped(reason) => latest_stopped = Some(reason),
                };

                apply_raw(first_event);
                while let Ok(queued) = rx.try_recv() {
                    apply_raw(queued);
                }

                let alive = this.update(cx, |view, cx| {
                    if let Some((image, width, height, route_label, fps, rtt_ms, decode_ms)) =
                        latest_frame
                    {
                        // Explicitly evict the replaced frame from GPUI's GPU sprite atlas
                        // so 60 FPS video never leaks VRAM.
                        if let Some(old) = view.frame.replace(image) {
                            cx.drop_image(old, None);
                        }
                        let now = Instant::now();
                        view.frame_timestamps.push_back(now);
                        view.prune_and_update_fps(now, fps);
                        view.resolution = Some((width, height));
                        view.route_label = route_label;
                        if let Some(r) = rtt_ms {
                            view.rtt_ms = Some(r);
                        }
                        view.decode_ms = decode_ms;
                        view.frame_count = view.frame_count.saturating_add(1);
                        view.status_text = "连接中".to_string();
                    }
                    if let Some(msg) = latest_status {
                        view.status_text = msg;
                    }
                    if let Some(reason) = latest_stopped {
                        view.status_text = reason;
                        view.stopped = true;
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Keep the live FPS badge accurate even when frames stall or the screen is idle.
        cx.spawn(async move |this, cx| {
            while !stop_for_tick.load(Ordering::Relaxed) {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |view, cx| {
                    if view.frame.is_some() && !view.paused && !view.stopped {
                        view.prune_and_update_fps(Instant::now(), None);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            peer_id: request.peer_id,
            session_id: request.session_id,
            host_name: request.host_name,
            ice_summary,
            history: request.history,
            stop_flag,
            paused_flag,
            paused: false,
            frame: None,
            resolution: None,
            route_label: "WebRTC 握手中…".to_string(),
            fps: 0.0,
            frame_timestamps: VecDeque::with_capacity(96),
            rtt_ms: None,
            decode_ms: None,
            frame_count: 0,
            status_text: "正在建立 WebRTC H.264 60 FPS 连接…".to_string(),
            stopped: false,
        }
    }

    fn prune_and_update_fps(&mut self, now: Instant, decoder_fps: Option<f32>) {
        let cutoff = now.checked_sub(Duration::from_secs(1));
        while let Some(&front) = self.frame_timestamps.front() {
            if cutoff.is_some_and(|c| front < c) {
                self.frame_timestamps.pop_front();
            } else {
                break;
            }
        }
        let rolling = self.frame_timestamps.len() as f32;
        self.fps = match decoder_fps {
            Some(df) if df > 0.5 && rolling > 0.0 => df.max(rolling),
            _ => rolling,
        };
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.paused = !self.paused;
        self.paused_flag.store(self.paused, Ordering::Relaxed);
        self.status_text = if self.paused {
            "已暂停刷新".to_string()
        } else {
            "WebRTC 实时流中".to_string()
        };
        cx.notify();
    }

    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(old) = self.frame.take() {
            cx.drop_image(old, Some(window));
        }
        crate::webrtc_screen::stop_viewer(&self.session_id);
        self.history
            .stop_screen_share(&self.session_id, Some(&self.peer_id));
        if cx.has_global::<ScreenViewerState>()
            && cx
                .global::<ScreenViewerState>()
                .active
                .as_ref()
                .is_some_and(|a| a.session_id == self.session_id)
        {
            cx.global_mut::<ScreenViewerState>().active = None;
        }
        window.remove_window();
    }
}

impl Drop for ScreenViewerView {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        crate::webrtc_screen::stop_viewer(&self.session_id);
        self.history
            .stop_screen_share(&self.session_id, Some(&self.peer_id));
    }
}

impl Render for ScreenViewerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fps_rounded = self.fps.round() as u32;
        let fps_color = if fps_rounded >= 25 {
            ONLINE_GREEN
        } else if fps_rounded >= 10 {
            0xF59E0B
        } else {
            DANGER_RED
        };
        let fps_badge_text = if self.frame.is_some() {
            format!("{fps_rounded} FPS")
        } else {
            "-- FPS".to_string()
        };

        let metrics = if let Some((w, h)) = self.resolution {
            let mut parts = vec![format!("{w}×{h}")];
            if let Some(rtt) = self.rtt_ms {
                parts.push(format!("RTT {rtt} ms"));
            }
            if let Some(dec) = self.decode_ms {
                parts.push(format!("解码 {dec} ms"));
            }
            parts.join(" · ")
        } else {
            self.status_text.clone()
        };

        v_flex()
            .size_full()
            .bg(gpui::rgb(VIEWPORT_BG))
            .child(
                h_flex()
                    .w_full()
                    .px_3p5()
                    .py_2()
                    .gap_2p5()
                    .items_center()
                    .justify_between()
                    .bg(gpui::rgb(TOOLBAR_BG))
                    .border_b_1()
                    .border_color(gpui::white().opacity(0.08))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .min_w(px(0.0))
                            .child(div().size(px(8.0)).rounded_full().bg(if self.stopped {
                                gpui::rgb(DANGER_RED)
                            } else if self.frame.is_some() && !self.paused {
                                gpui::rgb(ONLINE_GREEN)
                            } else {
                                gpui::rgb(0xF59E0B)
                            }))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(gpui::white())
                                    .child(SharedString::from(self.host_name.clone())),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(5.0))
                                    .bg(gpui::white().opacity(0.08))
                                    .text_size(px(11.0))
                                    .text_color(gpui::white().opacity(0.85))
                                    .child(SharedString::from(self.route_label.clone())),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(5.0))
                                    .bg(gpui::rgb(fps_color).opacity(0.18))
                                    .text_size(px(11.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(gpui::rgb(fps_color))
                                    .child(SharedString::from(fps_badge_text)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(gpui::white().opacity(0.6))
                                    .child(SharedString::from(metrics)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .id("screen-viewer-pause")
                                    .px_2p5()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .bg(gpui::white().opacity(0.10))
                                    .hover(|s| s.bg(gpui::white().opacity(0.16)))
                                    .text_size(px(11.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::white())
                                    .child(if self.paused { "继续" } else { "暂停" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_pause(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("screen-viewer-disconnect")
                                    .px_2p5()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .bg(gpui::rgb(DANGER_RED).opacity(0.85))
                                    .hover(|s| s.bg(gpui::rgb(DANGER_RED)))
                                    .text_size(px(11.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::white())
                                    .child("断开屏幕")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.disconnect(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_2()
                    .child(match &self.frame {
                        Some(frame) => img(frame.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .into_any_element(),
                        None => v_flex()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_color(gpui::white().opacity(0.55))
                                    .child(Icon::new(IconName::Monitor).large()),
                            )
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::white().opacity(0.9))
                                    .child(SharedString::from(self.status_text.clone())),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(gpui::white().opacity(0.5))
                                    .child(SharedString::from(format!(
                                        "网络策略：{}",
                                        self.ice_summary
                                    ))),
                            )
                            .into_any_element(),
                    }),
            )
    }
}

/// Legacy HTTP JPEG fallback that only activates if a peer never starts WebRTC within
/// [`LEGACY_FALLBACK_GRACE`] (e.g. an older desktop build or Android host).
fn spawn_legacy_http_fallback(
    urls: Vec<String>,
    fps: u8,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    webrtc_active: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<StreamEvent>,
) {
    std::thread::spawn(move || {
        let wait_started = Instant::now();
        while wait_started.elapsed() < LEGACY_FALLBACK_GRACE {
            if stop_flag.load(Ordering::Relaxed) || webrtc_active.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if stop_flag.load(Ordering::Relaxed) || webrtc_active.load(Ordering::Acquire) {
            return;
        }

        let _ = tx.unbounded_send(StreamEvent::Status(
            "对端未启用 WebRTC，已回退兼容 HTTP 画面流…".into(),
        ));

        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(2500)))
            .http_status_as_error(false)
            .build()
            .new_agent();
        let frame_interval = Duration::from_millis(1000 / u64::from(fps.max(1)));
        let mut active_idx = 0usize;

        while !stop_flag.load(Ordering::Relaxed) && !webrtc_active.load(Ordering::Acquire) {
            if paused_flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(120));
                continue;
            }
            let started = Instant::now();
            let url = &urls[active_idx];
            match agent.get(url).call() {
                Ok(mut resp) => {
                    let status = resp.status().as_u16();
                    if status == 410 || status == 403 {
                        let _ = tx.unbounded_send(StreamEvent::Stopped(
                            "屏幕共享会话已由对端结束或令牌已失效".into(),
                        ));
                        break;
                    }
                    if status == 200
                        && let Ok(bytes) = resp
                            .body_mut()
                            .with_config()
                            .limit(MAX_FRAME_BYTES)
                            .read_to_vec()
                        && let Some((image, w, h)) = crate::icons::png_to_render_image(&bytes, 1920)
                    {
                        if webrtc_active.load(Ordering::Acquire) {
                            break;
                        }
                        let latency_ms = started.elapsed().as_millis() as u64;
                        let host = extract_url_host(url).unwrap_or_else(|| "direct".into());
                        if tx
                            .unbounded_send(StreamEvent::Frame {
                                image,
                                width: w.round() as u32,
                                height: h.round() as u32,
                                route_label: format!("HTTP 兼容 · {host}"),
                                fps: None,
                                rtt_ms: Some(latency_ms),
                                decode_ms: None,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Err(_) => {
                    if urls.len() > 1 {
                        active_idx = (active_idx + 1) % urls.len();
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            }

            let elapsed = started.elapsed();
            if elapsed < frame_interval {
                std::thread::sleep(frame_interval - elapsed);
            }
        }
    });
}

fn extract_url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    let host = authority.split(':').next()?.trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_direct_host_from_screen_url() {
        assert_eq!(
            extract_url_host("http://192.168.1.10:31776/screen/scr:1/tok/frame.jpg").as_deref(),
            Some("192.168.1.10")
        );
        assert_eq!(
            extract_url_host("http://10.0.0.10:31776/screen/scr:1/tok/frame.jpg").as_deref(),
            Some("10.0.0.10")
        );
    }
}
