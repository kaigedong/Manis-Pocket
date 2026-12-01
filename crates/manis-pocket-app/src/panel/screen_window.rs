//! Serverless direct P2P screen-sharing viewer window.
//!
//! Unlike relay-based remote desktop architectures, Manis Pocket never uses a
//! central rendezvous or signaling server:
//! 1. Signaling (`ScreenShareRequest` / `ScreenShareOffer` / `ScreenShareStop`)
//!    runs directly over the authenticated Ed25519 libp2p connection.
//! 2. Frames stream directly from the remote host's embedded HTTP server
//!    (`/screen/<session_id>/<token>/frame.jpg`), automatically failing over
//!    across all advertised host interfaces (e.g. LAN `192.168.*`, ZeroTier `10.147.*`).
//! 3. Closing the window or clicking "断开屏幕" revokes the host's token immediately.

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

const MAX_FRAME_BYTES: u64 = 12 * 1024 * 1024;
const VIEWPORT_BG: u32 = 0x111215;
const TOOLBAR_BG: u32 = 0x1B1D22;
const ONLINE_GREEN: u32 = 0x22C55E;
const DANGER_RED: u32 = 0xEF4444;

/// Parameters for opening a direct P2P screen viewer window.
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
        let _ = active.handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }
}

/// Opens (or replaces) the serverless P2P live screen viewer window.
pub(crate) fn open(request: ScreenViewerRequest, cx: &mut App) {
    ensure_state(cx);
    close(None, cx);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::unbounded::<StreamEvent>();

    spawn_frame_fetcher(
        request.urls.clone(),
        request.fps.clamp(1, 15),
        stop_flag.clone(),
        paused_flag.clone(),
        tx,
    );

    let title = format!("屏幕共享 · {}", request.host_name);
    let session_id = request.session_id.clone();
    let stop_for_state = stop_flag.clone();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1040.0), px(680.0)),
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
        cx.new(|cx| ScreenViewerView::new(request, stop_flag, paused_flag, rx, cx))
    }) {
        cx.global_mut::<ScreenViewerState>().active = Some(ActiveScreenViewer {
            handle: handle.into(),
            session_id,
            stop_flag: stop_for_state,
        });
    } else {
        stop_for_state.store(true, Ordering::Relaxed);
    }
}

enum StreamEvent {
    Frame {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
        active_host: String,
        latency_ms: u64,
    },
    Status(String),
    Stopped(String),
}

struct ScreenViewerView {
    peer_id: String,
    session_id: String,
    host_name: String,
    candidate_hosts: Vec<String>,
    history: Arc<HistoryManager>,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    paused: bool,
    frame: Option<Arc<RenderImage>>,
    resolution: Option<(u32, u32)>,
    active_host: Option<String>,
    latency_ms: Option<u64>,
    frame_count: u64,
    status_text: String,
    stopped: bool,
}

impl ScreenViewerView {
    fn new(
        request: ScreenViewerRequest,
        stop_flag: Arc<AtomicBool>,
        paused_flag: Arc<AtomicBool>,
        mut rx: mpsc::UnboundedReceiver<StreamEvent>,
        cx: &mut Context<Self>,
    ) -> Self {
        let candidate_hosts: Vec<String> = request
            .urls
            .iter()
            .filter_map(|u| extract_url_host(u))
            .collect();
        let initial_status = if candidate_hosts.is_empty() {
            "对端未提供可用直连地址".to_string()
        } else {
            format!(
                "正在 P2P 直连（无中转服务器）· 尝试 {}…",
                candidate_hosts.join(" / ")
            )
        };

        cx.spawn(async move |this, cx| {
            while let Some(event) = rx.next().await {
                let alive = this.update(cx, |view, cx| {
                    match event {
                        StreamEvent::Frame {
                            image,
                            width,
                            height,
                            active_host,
                            latency_ms,
                        } => {
                            view.frame = Some(image);
                            view.resolution = Some((width, height));
                            view.active_host = Some(active_host);
                            view.latency_ms = Some(latency_ms);
                            view.frame_count = view.frame_count.saturating_add(1);
                            view.status_text = "P2P 直连中".to_string();
                        }
                        StreamEvent::Status(msg) => {
                            view.status_text = msg;
                        }
                        StreamEvent::Stopped(reason) => {
                            view.status_text = reason;
                            view.stopped = true;
                        }
                    }
                    cx.notify();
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
            candidate_hosts,
            history: request.history,
            stop_flag,
            paused_flag,
            paused: false,
            frame: None,
            resolution: None,
            active_host: None,
            latency_ms: None,
            frame_count: 0,
            status_text: initial_status,
            stopped: false,
        }
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.paused = !self.paused;
        self.paused_flag.store(self.paused, Ordering::Relaxed);
        self.status_text = if self.paused {
            "已暂停刷新".to_string()
        } else {
            "P2P 直连中".to_string()
        };
        cx.notify();
    }

    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_flag.store(true, Ordering::Relaxed);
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
        self.history
            .stop_screen_share(&self.session_id, Some(&self.peer_id));
    }
}

impl Render for ScreenViewerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let route_badge = match &self.active_host {
            Some(host) => format!("直连 {host} · 无中转服务器"),
            None => "无中转服务器 · 探测网卡中".to_string(),
        };
        let metrics = match (self.resolution, self.latency_ms) {
            (Some((w, h)), Some(ms)) => format!("{w}×{h} · {ms} ms · #{}", self.frame_count),
            _ => self.status_text.clone(),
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
                                    .child(SharedString::from(route_badge)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(gpui::white().opacity(0.55))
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
                                        "候选网卡：{}",
                                        if self.candidate_hosts.is_empty() {
                                            "无".to_string()
                                        } else {
                                            self.candidate_hosts.join(", ")
                                        }
                                    ))),
                            )
                            .into_any_element(),
                    }),
            )
    }
}

fn spawn_frame_fetcher(
    urls: Vec<String>,
    fps: u8,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<StreamEvent>,
) {
    std::thread::spawn(move || {
        if urls.is_empty() {
            let _ = tx.unbounded_send(StreamEvent::Stopped("对端没有可用的直连网卡地址".into()));
            return;
        }
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(2500)))
            .http_status_as_error(false)
            .build()
            .new_agent();
        let frame_interval = Duration::from_millis(1000 / u64::from(fps.max(1)));
        let mut active_idx = 0usize;
        let mut consecutive_failures = 0usize;

        while !stop_flag.load(Ordering::Relaxed) {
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
                    if status == 200 {
                        if let Ok(bytes) = resp
                            .body_mut()
                            .with_config()
                            .limit(MAX_FRAME_BYTES)
                            .read_to_vec()
                            && let Some((image, w, h)) =
                                crate::icons::png_to_render_image(&bytes, 1920)
                        {
                            consecutive_failures = 0;
                            let latency_ms = started.elapsed().as_millis() as u64;
                            let active_host =
                                extract_url_host(url).unwrap_or_else(|| "direct".into());
                            if tx
                                .unbounded_send(StreamEvent::Frame {
                                    image,
                                    width: w.round() as u32,
                                    height: h.round() as u32,
                                    active_host,
                                    latency_ms,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    } else {
                        consecutive_failures += 1;
                        let _ = tx.unbounded_send(StreamEvent::Status(format!(
                            "对端屏幕采集暂不可用 (HTTP {status})，重试中…"
                        )));
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
                Err(_) => {
                    consecutive_failures += 1;
                    // Automatically fail over to the next NIC (e.g. LAN -> ZeroTier)!
                    if urls.len() > 1 {
                        active_idx = (active_idx + 1) % urls.len();
                        let next_host = extract_url_host(&urls[active_idx]).unwrap_or_default();
                        let _ = tx.unbounded_send(StreamEvent::Status(format!(
                            "当前网卡不通，自动切换下一网卡：{next_host}…"
                        )));
                    } else {
                        let _ = tx.unbounded_send(StreamEvent::Status(format!(
                            "直连超时，重试中…（第 {consecutive_failures} 次）"
                        )));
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
            extract_url_host("http://192.168.3.12:31776/screen/scr:1/tok/frame.jpg").as_deref(),
            Some("192.168.3.12")
        );
        assert_eq!(
            extract_url_host("http://10.147.20.140:31776/screen/scr:1/tok/frame.jpg").as_deref(),
            Some("10.147.20.140")
        );
    }
}
