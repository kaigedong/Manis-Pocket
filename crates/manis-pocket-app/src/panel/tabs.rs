//! Tabbed hub shell (`剪贴板`, `对话`, `设备`).
//!
//! Styled in a clean light macOS inset-grouped language: `#F3F3F5` outer shell,
//! compact top brand/action bar, segmented white-pill tabs, and white rounded
//! content cards with subtle dividers and signal indicators.

use std::sync::{Arc, OnceLock};

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, Sizable};
use manis_pocket_core::chat::TrustTier;

use crate::gpui::{
    self, AnyElement, Entity, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use crate::panel::HistoryPanel;
use crate::peers::PairedPeer;
use crate::settings::Settings;
use crate::sync_runtime::{DiscoveredPeer, PendingPairing, SyncStatus};
use crate::{h_flex, icons, open_settings_pane, settings_ui, v_flex};

/// Surface & ink palette shared across the tabbed popup shell.
pub(crate) const HEADER_STRIP_BG: u32 = 0xF7F7F9;
pub(crate) const CANVAS_BG: u32 = 0xF5F6F8;
pub(crate) const TRACK_BG: u32 = 0xEBECEF;
pub(crate) const INK_PRIMARY: u32 = 0x1D1D1F;
pub(crate) const INK_MUTED: u32 = 0x6E6E73;
pub(crate) const INK_SUBTLE: u32 = 0x8E8E93;
pub(crate) const ACCENT_BLUE: u32 = 0x0A84FF;
pub(crate) const ONLINE_GREEN: u32 = 0x24A148;
pub(crate) const UNREAD_RED: u32 = 0xFF3B30;

/// Top-level tabs shown in the segmented pill bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PanelTab {
    #[default]
    Clipboard,
    Chat,
    Devices,
}

impl PanelTab {
    pub(crate) const ALL: [Self; 3] = [Self::Clipboard, Self::Chat, Self::Devices];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Clipboard => "剪贴板",
            Self::Chat => "对话",
            Self::Devices => "添加好友",
        }
    }

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Clipboard => "tab-clipboard",
            Self::Chat => "tab-chat",
            Self::Devices => "tab-devices",
        }
    }

    /// Maps `⌘1`..`⌘3` onto the corresponding tab.
    pub(crate) fn from_shortcut_key(key: &str) -> Option<Self> {
        match key {
            "1" => Some(Self::Clipboard),
            "2" => Some(Self::Chat),
            "3" => Some(Self::Devices),
            _ => None,
        }
    }
}

/// Whether the panel is running as an auto-dismissing menu-bar popup or a
/// persistent, resizable standalone hub window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PanelMode {
    #[default]
    Popup,
    Standalone,
}

/// Snapshot of live sync/device state rendered by the `设备`, `对话`, and `共享` tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeviceSnapshot {
    pub(crate) paired: Vec<PairedPeer>,
    pub(crate) discovered_unpaired: Vec<DiscoveredPeer>,
    pub(crate) pending: Vec<PendingPairing>,
    pub(crate) status: SyncStatus,
}

impl DeviceSnapshot {
    /// Assembles a deduplicated snapshot from paired records and live mDNS state.
    pub(crate) fn from_parts(
        paired: Vec<PairedPeer>,
        discovered: Vec<DiscoveredPeer>,
        pending: Vec<PendingPairing>,
        status: SyncStatus,
    ) -> Self {
        let discovered_unpaired = discovered
            .into_iter()
            .filter(|peer| !paired.iter().any(|known| known.peer_id == peer.peer_id))
            .collect();
        Self {
            paired,
            discovered_unpaired,
            pending,
            status,
        }
    }

    /// Number of currently online paired peers.
    pub(crate) fn online_count(&self) -> usize {
        self.paired.iter().filter(|peer| peer.is_online).count()
    }

    /// Total actionable count shown as a quiet badge on the `添加好友` tab
    /// (nearby discovered devices + pending incoming requests).
    pub(crate) fn badge_count(&self) -> usize {
        self.discovered_unpaired.len() + self.incoming_pending_count()
    }

    /// Number of incoming pairing requests waiting for our explicit acceptance.
    pub(crate) fn incoming_pending_count(&self) -> usize {
        self.pending.iter().filter(|p| !p.outgoing).count()
    }
}

/// Decodes and caches the embedded Manis Pocket brand mark once for the header.
pub(crate) fn brand_icon() -> Option<Arc<gpui_kit::RenderImage>> {
    static BRAND: OnceLock<Option<Arc<gpui_kit::RenderImage>>> = OnceLock::new();
    BRAND
        .get_or_init(|| {
            let bytes = include_bytes!("../../assets/tray/tray-manispocket.png");
            icons::png_to_render_image(bytes, 44).map(|(render, _, _)| render)
        })
        .clone()
}

/// Small 3-bar signal strength glyph matching the compact `magpie` list rows.
pub(crate) fn signal_bars(active_bars: u8) -> AnyElement {
    let heights = [4.0_f32, 7.0, 10.0];
    let mut row = h_flex().items_end().gap(px(2.0)).h(px(11.0));
    for (idx, h) in heights.into_iter().enumerate() {
        let lit = (idx as u8) < active_bars;
        row = row.child(div().w(px(2.5)).h(px(h)).rounded(px(1.0)).bg(if lit {
            gpui::rgb(INK_PRIMARY).opacity(0.85)
        } else {
            gpui::rgb(INK_SUBTLE).opacity(0.30)
        }));
    }
    row.into_any_element()
}

/// Subtle square icon button for the top-right header toolbar (`↻`, `↗`, `⚙`).
pub(crate) fn header_icon_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .text_color(gpui::rgb(INK_MUTED))
        .hover(|style| {
            style
                .bg(gpui::black().opacity(0.06))
                .text_color(gpui::rgb(INK_PRIMARY))
        })
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(tooltip).build(window, cx)
        })
        .child(Icon::new(icon).small())
        .on_click(on_click)
        .into_any_element()
}

/// Renders the 3-tab macOS-style recessed segmented control (`剪贴板` / `对话` / `添加好友`).
pub(crate) fn render_tab_bar(
    active_tab: PanelTab,
    clipboard_count: usize,
    chat_unread: i64,
    paired_count: usize,
    devices_badge: usize,
    pending_count: usize,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut track = h_flex()
        .w_full()
        .p(px(3.0))
        .gap(px(2.0))
        .rounded(px(10.0))
        .bg(gpui::rgb(TRACK_BG));

    for tab in PanelTab::ALL {
        let selected = tab == active_tab;
        let show_unread_pill = tab == PanelTab::Chat && chat_unread > 0;
        let count_text: Option<String> = match tab {
            PanelTab::Clipboard if clipboard_count > 0 => Some(clipboard_count.to_string()),
            PanelTab::Chat if !show_unread_pill && paired_count > 0 => {
                Some(paired_count.to_string())
            }
            PanelTab::Devices if devices_badge > 0 => Some(devices_badge.to_string()),
            _ => None,
        };
        let has_pending_dot = tab == PanelTab::Devices && pending_count > 0;

        let mut pill = h_flex()
            .id(tab.id())
            .flex_1()
            .h(px(28.0))
            .items_center()
            .justify_center()
            .gap_1p5()
            .rounded(px(7.5))
            .cursor_pointer()
            .text_size(px(12.5))
            .child(div().child(tab.label()));

        if show_unread_pill {
            pill = pill.child(
                div()
                    .px_1p5()
                    .py(px(1.0))
                    .rounded_full()
                    .bg(gpui::rgb(UNREAD_RED))
                    .text_size(px(10.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(gpui::white())
                    .child(SharedString::from(if chat_unread > 99 {
                        "99+".to_string()
                    } else {
                        chat_unread.to_string()
                    })),
            );
        } else if let Some(count) = count_text {
            pill = pill.child(
                div()
                    .text_size(px(11.0))
                    .text_color(if selected {
                        gpui::rgb(INK_MUTED)
                    } else {
                        gpui::rgb(INK_SUBTLE)
                    })
                    .child(SharedString::from(count)),
            );
        }
        if has_pending_dot {
            pill = pill.child(
                div()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(gpui::rgb(ACCENT_BLUE)),
            );
        }

        pill = if selected {
            pill.bg(gpui::white())
                .text_color(gpui::rgb(INK_PRIMARY))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .border_1()
                .border_color(gpui::black().opacity(0.05))
                .shadow_xs()
        } else {
            pill.text_color(gpui::rgb(INK_MUTED))
                .font_weight(gpui::FontWeight::MEDIUM)
                .hover(|style| {
                    style
                        .bg(gpui::white().opacity(0.55))
                        .text_color(gpui::rgb(INK_PRIMARY))
                })
        };

        track = track.child(pill.on_click(cx.listener(move |this, _, window, cx| {
            this.set_active_tab(tab, window, cx);
        })));
    }

    div()
        .w_full()
        .px_3()
        .pb_2p5()
        .child(track)
        .into_any_element()
}

/// View model passed into [`render_devices_tab`] from `HistoryPanel`.
pub(crate) struct DevicesViewProps<'a> {
    pub(crate) snapshot: &'a DeviceSnapshot,
    pub(crate) settings: &'a Settings,
    pub(crate) add_peer_input: &'a Entity<InputState>,
    pub(crate) status_hint: Option<&'a str>,
    pub(crate) scroll_handle: &'a ScrollHandle,
}

/// Renders the `添加好友` tab in a clean macOS inset-grouped card layout:
/// local device card, direct IP add-friend card, pending pairing approvals,
/// nearby LAN discovery, and already-added friend device management.
pub(crate) fn render_devices_tab(
    props: DevicesViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let DevicesViewProps {
        snapshot,
        settings,
        add_peer_input,
        status_hint,
        scroll_handle,
    } = props;
    let mut content = v_flex()
        .id("devices-tab-scroll")
        .size_full()
        .bg(gpui::rgb(CANVAS_BG))
        .px_3()
        .py_3()
        .gap_2p5()
        .overflow_y_scroll()
        .track_scroll(scroll_handle);

    if let Some(hint) = status_hint
        && !hint.is_empty()
    {
        content = content.child(
            div()
                .w_full()
                .px_3()
                .py_2()
                .rounded(px(10.0))
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.08))
                .border_1()
                .border_color(gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.18))
                .text_size(px(11.5))
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(hint.to_string())),
        );
    }

    // 1. Pending pairing requests (highlighted card at the very top).
    for request in &snapshot.pending {
        let accept_id = request.peer_id.clone();
        let accept_pin = request.pin.clone();
        let reject_id = request.peer_id.clone();
        let title = if request.display_name.trim().is_empty() {
            crate::peers::short_peer_id(&request.peer_id)
        } else {
            request.display_name.clone()
        };
        let (heading, subtitle) = if request.outgoing {
            (
                format!("等待对方确认 · {title}"),
                format!("请在对端核对验证码 {} 并点击接受", request.pin),
            )
        } else {
            (
                format!("好友请求 · {title}"),
                format!("核对验证码：{}", request.pin),
            )
        };
        let mut action_row = h_flex().gap_1p5();
        if !request.outgoing {
            action_row = action_row.child(
                div()
                    .id(SharedString::from(format!(
                        "pair-accept-{}",
                        request.peer_id
                    )))
                    .px_3()
                    .py_1()
                    .rounded(px(7.0))
                    .bg(gpui::rgb(ACCENT_BLUE))
                    .hover(|s| s.opacity(0.90))
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::white())
                    .cursor_pointer()
                    .child("接受")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.accept_pairing(accept_id.clone(), accept_pin.clone(), cx);
                    })),
            );
        }
        action_row = action_row.child(
            div()
                .id(SharedString::from(format!(
                    "pair-reject-{}",
                    request.peer_id
                )))
                .px_2p5()
                .py_1()
                .rounded(px(7.0))
                .bg(gpui::black().opacity(0.06))
                .hover(|s| s.bg(gpui::black().opacity(0.10)))
                .text_size(px(11.5))
                .text_color(gpui::rgb(INK_PRIMARY))
                .cursor_pointer()
                .child(if request.outgoing { "取消" } else { "拒绝" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.reject_pairing(reject_id.clone(), cx);
                })),
        );
        content = content.child(
            h_flex()
                .w_full()
                .px_3p5()
                .py_3()
                .gap_2p5()
                .items_center()
                .justify_between()
                .rounded(px(12.0))
                .bg(gpui::white())
                .border_1()
                .border_color(gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.32))
                .shadow_xs()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(gpui::rgb(INK_PRIMARY))
                                .child(SharedString::from(heading)),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(gpui::rgb(ACCENT_BLUE))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child(SharedString::from(subtitle)),
                        ),
                )
                .child(action_row),
        );
    }

    // 2. Local device identity card (click to rename in Sync settings).
    let has_active_peer = snapshot.online_count() > 0
        || snapshot
            .discovered_unpaired
            .iter()
            .any(|peer| peer.is_connected);
    let local_status = if !settings.sync_enabled {
        "同步未开启".to_string()
    } else if let Some(err) = &snapshot.status.last_error
        && !has_active_peer
    {
        format!("异常 · {err}")
    } else if snapshot.status.listening.is_some() {
        format!(
            "本机在线 · 附近发现 {} 台",
            snapshot.discovered_unpaired.len()
        )
    } else {
        "正在启动同步…".to_string()
    };
    let local_bars = if settings.sync_enabled && snapshot.status.listening.is_some() {
        3
    } else {
        0
    };
    content = content.child(
        div()
            .w_full()
            .rounded(px(12.0))
            .bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.06))
            .shadow_xs()
            .overflow_hidden()
            .child(inset_row(
                "device-local-self",
                IconName::Laptop,
                &settings.sync_device_name,
                &local_status,
                Some(local_bars),
                true,
                move |_, _, cx| open_settings_pane(cx, Some(settings_ui::Pane::Sync)),
            )),
    );

    // 3. Direct IP / address add-friend card.
    content = content.child(
        v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .rounded(px(12.0))
            .bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.06))
            .shadow_xs()
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::rgb(INK_MUTED))
                    .child("通过 IP 或地址添加好友（支持局域网 / 虚拟局域网）"),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(Input::new(add_peer_input).xsmall().cleanable(true)),
                    )
                    .child(
                        h_flex()
                            .id("devices-add-peer-submit")
                            .px_3()
                            .py_1p5()
                            .gap_1()
                            .items_center()
                            .rounded(px(8.0))
                            .bg(gpui::rgb(ACCENT_BLUE))
                            .hover(|s| s.opacity(0.90))
                            .cursor_pointer()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(gpui::white())
                            .child(Icon::new(IconName::UserPlus).xsmall())
                            .child("添加")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_peer_address(window, cx);
                            })),
                    ),
            ),
    );

    // 4. Nearby discovered unpaired devices (front & center right under IP add!).
    if !snapshot.discovered_unpaired.is_empty() {
        let mut card = v_flex()
            .w_full()
            .rounded(px(12.0))
            .bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.06))
            .shadow_xs()
            .overflow_hidden();

        for (idx, peer) in snapshot.discovered_unpaired.iter().enumerate() {
            let peer_id = peer.peer_id.clone();
            let pending_for_peer = snapshot
                .pending
                .iter()
                .find(|req| req.peer_id == peer.peer_id);
            let title = if peer.display_name.trim().is_empty() {
                crate::peers::short_peer_id(&peer.peer_id)
            } else {
                peer.display_name.clone()
            };
            let action_el = if let Some(req) = pending_for_peer {
                div()
                    .px_2p5()
                    .py_1()
                    .rounded(px(7.0))
                    .bg(gpui::black().opacity(0.05))
                    .text_size(px(11.5))
                    .text_color(gpui::rgb(INK_MUTED))
                    .child(if req.outgoing {
                        "等待确认…"
                    } else {
                        "待处理"
                    })
                    .into_any_element()
            } else {
                div()
                    .id(SharedString::from(format!(
                        "discover-pair-{}",
                        peer.peer_id
                    )))
                    .px_3()
                    .py_1()
                    .rounded(px(7.0))
                    .bg(gpui::rgb(ACCENT_BLUE))
                    .hover(|s| s.opacity(0.90))
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::white())
                    .cursor_pointer()
                    .child("加为好友")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request_pairing(peer_id.clone(), cx);
                    }))
                    .into_any_element()
            };
            if idx > 0 {
                card = card.child(
                    div()
                        .ml(px(52.0))
                        .h(px(1.0))
                        .bg(gpui::black().opacity(0.05)),
                );
            }
            card = card.child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2p5()
                    .gap_2p5()
                    .items_center()
                    .hover(|style| style.bg(gpui::black().opacity(0.025)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(32.0))
                            .rounded(px(9.0))
                            .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                            .text_color(gpui::rgb(ACCENT_BLUE))
                            .child(Icon::new(IconName::Wifi).small()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(gpui::rgb(INK_PRIMARY))
                                    .child(SharedString::from(title)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(gpui::rgb(INK_SUBTLE))
                                    .child(SharedString::from(crate::peers::short_peer_id(
                                        &peer.peer_id,
                                    ))),
                            ),
                    )
                    .child(action_el),
            );
        }

        content = content
            .child(section_label("附近发现 · 点击配对加为好友"))
            .child(card);
    }

    // 5. Already-added friend devices (clean inset grouped card).
    if !snapshot.paired.is_empty() {
        let mut card = v_flex()
            .w_full()
            .rounded(px(12.0))
            .bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.06))
            .shadow_xs()
            .overflow_hidden();

        for (idx, peer) in snapshot.paired.iter().enumerate() {
            let label = peer.label();
            let detail = peer.detail();
            let all_hosts = peer.known_hosts();
            let hosts_tip = if all_hosts.is_empty() {
                format!("设备公钥 ID：{}", peer.peer_id)
            } else {
                format!(
                    "已记录网卡（依次探测并自动更新）：\n{}",
                    all_hosts.join("\n")
                )
            };
            let bars = if peer.is_online { 3 } else { 0 };
            let is_friend = peer.trust_tier == TrustTier::Friend;
            let is_online = peer.is_online;
            let auto_connect = peer.auto_connect;

            let conn_peer_id = peer.peer_id.clone();
            let auto_peer_id = peer.peer_id.clone();
            let trust_peer_id = peer.peer_id.clone();
            let dm_peer_id = peer.peer_id.clone();
            let dm_peer_name = label.clone();
            let unpair_peer_id = peer.peer_id.clone();

            let top_actions = h_flex()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .id(SharedString::from(format!("peer-conn-{}", peer.peer_id)))
                        .px_2p5()
                        .py_0p5()
                        .rounded(px(7.0))
                        .cursor_pointer()
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .bg(if is_online {
                            gpui::black().opacity(0.055)
                        } else {
                            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                        })
                        .text_color(if is_online {
                            gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
                        } else {
                            gpui::white()
                        })
                        .hover(|s| {
                            if is_online {
                                s.bg(gpui::black().opacity(0.10))
                            } else {
                                s.opacity(0.90)
                            }
                        })
                        .child(if is_online { "断开" } else { "连接" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_online {
                                this.disconnect_peer(conn_peer_id.clone(), cx);
                            } else {
                                this.connect_peer(conn_peer_id.clone(), cx);
                            }
                        })),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("peer-chat-{}", peer.peer_id)))
                        .px_2p5()
                        .py_0p5()
                        .rounded(px(7.0))
                        .cursor_pointer()
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                        .text_color(gpui::rgb(ACCENT_BLUE))
                        .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.18)))
                        .child("发消息")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_dm_with_peer(
                                dm_peer_id.clone(),
                                dm_peer_name.clone(),
                                window,
                                cx,
                            );
                        })),
                );

            if idx > 0 {
                card = card.child(
                    div()
                        .ml(px(52.0))
                        .h(px(1.0))
                        .bg(gpui::black().opacity(0.05)),
                );
            }

            card = card.child(
                v_flex()
                    .w_full()
                    .px_3()
                    .py_2p5()
                    .gap_2()
                    .hover(|style| style.bg(gpui::black().opacity(0.018)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2p5()
                            .items_center()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(32.0))
                                    .rounded(px(9.0))
                                    .bg(if is_online {
                                        gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12)
                                    } else {
                                        gpui::black().opacity(0.05)
                                    })
                                    .text_color(if is_online {
                                        gpui::Hsla::from(gpui::rgb(0x1B7F37))
                                    } else {
                                        gpui::Hsla::from(gpui::rgb(INK_MUTED))
                                    })
                                    .child(Icon::new(IconName::Monitor).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(gpui::rgb(INK_PRIMARY))
                                    .child(SharedString::from(label)),
                            )
                            .child(signal_bars(bars))
                            .child(top_actions),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .pl(px(42.0))
                            .gap_1p5()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .id(SharedString::from(format!("peer-nic-{}", peer.peer_id)))
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(gpui::rgb(INK_SUBTLE))
                                    .tooltip(move |window, cx| {
                                        gpui_kit::component::tooltip::Tooltip::new(
                                            hosts_tip.clone(),
                                        )
                                        .build(window, cx)
                                    })
                                    .child(SharedString::from(detail)),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "peer-trust-{}",
                                                peer.peer_id
                                            )))
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(5.0))
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .bg(if is_friend {
                                                gpui::rgb(0xFF9F0A).opacity(0.14)
                                            } else {
                                                gpui::rgb(ONLINE_GREEN).opacity(0.12)
                                            })
                                            .text_color(if is_friend {
                                                gpui::rgb(0xB25000)
                                            } else {
                                                gpui::rgb(0x1B7F37)
                                            })
                                            .tooltip(move |window, cx| {
                                                let tip = if is_friend {
                                                    "好友模式：仅对话与文件，剪贴板/屏幕已隔离（点击切换为自用设备）"
                                                } else {
                                                    "自用设备：自动同步剪贴板 + KVM/屏幕（点击切换为好友隔离）"
                                                };
                                                gpui_kit::component::tooltip::Tooltip::new(tip)
                                                    .build(window, cx)
                                            })
                                            .child(peer.trust_label())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_peer_trust_tier(
                                                    trust_peer_id.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "peer-auto-{}",
                                                peer.peer_id
                                            )))
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(5.0))
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .bg(if auto_connect {
                                                gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                                                    .opacity(0.10)
                                            } else {
                                                gpui::black().opacity(0.05)
                                            })
                                            .text_color(if auto_connect {
                                                gpui::rgb(ACCENT_BLUE)
                                            } else {
                                                gpui::rgb(INK_SUBTLE)
                                            })
                                            .child(if auto_connect {
                                                "自动连"
                                            } else {
                                                "手动连"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_peer_auto_connect(
                                                    auto_peer_id.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "peer-del-{}",
                                                peer.peer_id
                                            )))
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(5.0))
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .bg(gpui::black().opacity(0.045))
                                            .hover(|s| s.bg(gpui::rgb(0xDC2626).opacity(0.14)))
                                            .text_color(gpui::rgb(INK_MUTED))
                                            .child("删除")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.unpair_peer(unpair_peer_id.clone(), cx);
                                            })),
                                    ),
                            ),
                    ),
            );
        }

        content = content.child(section_label("已添加的设备好友")).child(card);
    }

    // 6. Helpful action card when no remote devices are paired or discovered yet.
    if snapshot.paired.is_empty() && snapshot.discovered_unpaired.is_empty() {
        let hint = if settings.sync_enabled {
            "同一局域网下开启同步的设备会自动出现在这里，也可在上方直接输入 IP 添加。"
        } else {
            "开启多设备同步后，即可自动发现局域网终端并加为好友，用于对话、文件共享、控屏与键鼠协同。"
        };
        let cta = if settings.sync_enabled {
            "打开同步设置"
        } else {
            "去开启设备同步"
        };
        content = content.child(empty_guidance_block(
            IconName::Users,
            if settings.sync_enabled {
                "正在发现附近设备"
            } else {
                "尚未连接其他终端"
            },
            hint,
            cta,
            move |_, _, cx| open_settings_pane(cx, Some(settings_ui::Pane::Sync)),
        ));
    }

    content.into_any_element()
}

/// Renders the single-row minimal footer matching the `magpie` bottom bar.
pub(crate) fn render_minimal_footer(
    active_tab: PanelTab,
    visible_count: usize,
    checked_count: usize,
    snapshot: &DeviceSnapshot,
    sync_enabled: bool,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let status_label = if active_tab == PanelTab::Clipboard && checked_count > 0 {
        format!("已选 {checked_count} 项 · 回车按顺序粘贴")
    } else if sync_enabled {
        let online = snapshot.online_count();
        if online > 0 {
            format!("在线 {online} 台 · ⌘1-3 切页")
        } else {
            format!("{visible_count} 条记录 · 等待设备连接")
        }
    } else {
        format!("{visible_count} 条记录 · ⌘1-3 切页")
    };

    let dot_color = if sync_enabled && snapshot.online_count() > 0 {
        gpui::rgb(ONLINE_GREEN)
    } else {
        gpui::rgb(INK_SUBTLE).opacity(0.45)
    };

    h_flex()
        .w_full()
        .h(px(34.0))
        .px_3()
        .bg(gpui::rgb(HEADER_STRIP_BG))
        .items_center()
        .justify_between()
        .border_t_1()
        .border_color(gpui::black().opacity(0.06))
        .text_size(px(12.0))
        .text_color(gpui::rgb(INK_MUTED))
        .child(
            h_flex()
                .items_center()
                .gap_2()
                .child(div().size(px(6.0)).rounded(px(3.0)).bg(dot_color))
                .child(div().child(SharedString::from(status_label))),
        )
        .child(
            h_flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .id("footer-about")
                        .cursor_pointer()
                        .hover(|style| style.text_color(gpui::rgb(INK_PRIMARY)))
                        .child("关于")
                        .on_click(cx.listener(|_, _, _, cx| crate::open_about(cx))),
                )
                .child(
                    div()
                        .id("footer-quit")
                        .cursor_pointer()
                        .hover(|style| style.text_color(gpui::rgb(INK_PRIMARY)))
                        .child("退出")
                        .on_click(cx.listener(|_, _, _, cx| {
                            crate::collab::stop_kvm();
                            cx.quit();
                        })),
                ),
        )
        .into_any_element()
}

fn section_label(title: &'static str) -> AnyElement {
    div()
        .w_full()
        .px_1p5()
        .pt_1()
        .text_size(px(11.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(gpui::rgb(INK_SUBTLE))
        .child(title)
        .into_any_element()
}

fn inset_row(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    title: &str,
    right_detail: &str,
    bars: Option<u8>,
    show_chevron: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let mut row = h_flex()
        .id(id)
        .w_full()
        .px_3()
        .py_2p5()
        .gap_2p5()
        .items_center()
        .cursor_pointer()
        .hover(|style| style.bg(gpui::black().opacity(0.025)))
        .child(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded(px(9.0))
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                .text_color(gpui::rgb(ACCENT_BLUE))
                .child(Icon::new(icon).small()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(72.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(13.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(title.to_string())),
        )
        .child(
            div()
                .max_w(px(210.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(11.5))
                .text_color(gpui::rgb(INK_SUBTLE))
                .child(SharedString::from(right_detail.to_string())),
        );

    if let Some(level) = bars {
        row = row.child(div().flex_shrink_0().child(signal_bars(level)));
    }
    if show_chevron {
        row = row.child(
            div()
                .flex_shrink_0()
                .text_color(gpui::rgb(INK_SUBTLE).opacity(0.75))
                .child(Icon::new(IconName::ChevronRight).xsmall()),
        );
    }

    row.on_click(on_click).into_any_element()
}

fn empty_guidance_block(
    icon: IconName,
    title: &'static str,
    body: &'static str,
    button_label: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .px_6()
        .py_6()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(34.0))
                .rounded(px(9.0))
                .bg(gpui::black().opacity(0.04))
                .text_color(gpui::rgb(INK_MUTED))
                .child(Icon::new(icon).small()),
        )
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(gpui::rgb(INK_MUTED))
                .child(body),
        )
        .child(
            div()
                .id("devices-empty-cta")
                .mt_1()
                .px_3()
                .py_1()
                .rounded(px(7.0))
                .bg(gpui::rgb(ACCENT_BLUE))
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::white())
                .cursor_pointer()
                .child(button_label)
                .on_click(on_click),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_map_to_the_three_tabs() {
        assert_eq!(PanelTab::from_shortcut_key("1"), Some(PanelTab::Clipboard));
        assert_eq!(PanelTab::from_shortcut_key("2"), Some(PanelTab::Chat));
        assert_eq!(PanelTab::from_shortcut_key("3"), Some(PanelTab::Devices));
        assert_eq!(PanelTab::from_shortcut_key("4"), None);
    }

    #[test]
    fn device_snapshot_filters_already_paired_peers_out_of_discovered() {
        let paired = vec![
            PairedPeer {
                peer_id: "peer-1".into(),
                display_name: "Mac mini".into(),
                is_online: true,
                trust_tier: manis_pocket_core::chat::TrustTier::SelfDevice,
                addresses: vec!["/ip4/192.168.1.10/tcp/31774".into()],
                last_good_addr: Some("/ip4/192.168.1.10/tcp/31774".into()),
                auto_connect: true,
            },
            PairedPeer {
                peer_id: "peer-2".into(),
                display_name: "LinuxDesktop".into(),
                is_online: false,
                trust_tier: manis_pocket_core::chat::TrustTier::Friend,
                addresses: vec!["/ip4/10.0.0.10/tcp/31774".into()],
                last_good_addr: None,
                auto_connect: false,
            },
        ];
        let discovered = vec![
            DiscoveredPeer {
                peer_id: "peer-1".into(),
                display_name: "Mac mini".into(),
                is_connected: true,
                lan_host: Some("192.168.1.10".into()),
            },
            DiscoveredPeer {
                peer_id: "peer-3".into(),
                display_name: "Studio".into(),
                is_connected: false,
                lan_host: None,
            },
        ];

        let snap =
            DeviceSnapshot::from_parts(paired, discovered, Vec::new(), SyncStatus::default());
        assert_eq!(snap.online_count(), 1);
        assert_eq!(snap.discovered_unpaired.len(), 1);
        assert_eq!(snap.discovered_unpaired[0].peer_id, "peer-3");
        assert_eq!(snap.badge_count(), 1);
    }
}
