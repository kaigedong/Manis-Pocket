//! Tabbed hub shell and non-clipboard tabs (`对话`, `共享`, `设备`).
//!
//! Styled in a clean light macOS inset-grouped language: `#F3F3F5` outer shell,
//! compact top brand/action bar, segmented white-pill tabs, and white rounded
//! content cards with subtle dividers and signal indicators.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, Sizable};
use manis_pocket_core::chat::{FileShare, TrustTier, format_byte_size};

use crate::collab::{self, CollabCapabilities, KvmEdge, KvmRuntimeStatus, ScreenShareEngine};
use crate::gpui::{
    self, AnyElement, Entity, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use crate::panel::HistoryPanel;
use crate::panel::chat::{mount_webdav_url, open_remote_url, reveal_local_file};
use crate::peers::PairedPeer;
use crate::settings::Settings;
use crate::sync_runtime::{DiscoveredPeer, PendingPairing, SyncStatus};
use crate::{h_flex, icons, open_settings_pane, settings_ui, v_flex};

/// Surface & ink palette shared across the tabbed popup shell.
pub(crate) const HEADER_STRIP_BG: u32 = 0xF6F6F8;
pub(crate) const INK_PRIMARY: u32 = 0x1D1D1F;
pub(crate) const INK_MUTED: u32 = 0x6E6E73;
pub(crate) const INK_SUBTLE: u32 = 0x8E8E93;
pub(crate) const ACCENT_BLUE: u32 = 0x0A84FF;
pub(crate) const ONLINE_GREEN: u32 = 0x24A148;

/// Top-level tabs shown in the segmented pill bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PanelTab {
    #[default]
    Clipboard,
    Chat,
    Shares,
    Devices,
}

impl PanelTab {
    pub(crate) const ALL: [Self; 4] = [Self::Clipboard, Self::Chat, Self::Shares, Self::Devices];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Clipboard => "剪贴板",
            Self::Chat => "对话",
            Self::Shares => "共享",
            Self::Devices => "设备",
        }
    }

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Clipboard => "tab-clipboard",
            Self::Chat => "tab-chat",
            Self::Shares => "tab-shares",
            Self::Devices => "tab-devices",
        }
    }

    /// Maps `⌘1`..`⌘4` onto the corresponding tab.
    pub(crate) fn from_shortcut_key(key: &str) -> Option<Self> {
        match key {
            "1" => Some(Self::Clipboard),
            "2" => Some(Self::Chat),
            "3" => Some(Self::Shares),
            "4" => Some(Self::Devices),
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

    /// Total actionable count shown as a quiet badge on the `设备` tab.
    pub(crate) fn badge_count(&self) -> usize {
        self.paired.len() + self.discovered_unpaired.len()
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

/// Renders the 4-tab segmented pill bar (`剪贴板` / `对话` / `共享` / `设备`).
pub(crate) fn render_tab_bar(
    active_tab: PanelTab,
    clipboard_count: usize,
    chat_unread: i64,
    active_shares_count: usize,
    devices_badge: usize,
    pending_count: usize,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut bar = h_flex().w_full().px_3().pb_2().gap_1();
    for tab in PanelTab::ALL {
        let selected = tab == active_tab;
        let count_text: Option<String> = match tab {
            PanelTab::Clipboard if clipboard_count > 0 => Some(clipboard_count.to_string()),
            PanelTab::Chat if chat_unread > 0 => Some(chat_unread.to_string()),
            PanelTab::Shares if active_shares_count > 0 => Some(active_shares_count.to_string()),
            PanelTab::Devices if devices_badge > 0 => Some(devices_badge.to_string()),
            _ => None,
        };
        let has_alert = (tab == PanelTab::Devices && pending_count > 0)
            || (tab == PanelTab::Chat && chat_unread > 0 && !selected);

        let mut pill = h_flex()
            .id(tab.id())
            .flex_1()
            .h(px(30.0))
            .items_center()
            .justify_center()
            .gap_1()
            .rounded(px(8.0))
            .cursor_pointer()
            .text_size(px(12.5))
            .child(div().child(tab.label()));

        if let Some(count) = count_text {
            pill = pill.child(
                div()
                    .text_size(px(11.5))
                    .text_color(gpui::rgb(INK_SUBTLE))
                    .child(SharedString::from(count)),
            );
        }
        if has_alert {
            pill = pill.child(
                div()
                    .size(px(6.0))
                    .rounded(px(3.0))
                    .bg(gpui::rgb(ACCENT_BLUE)),
            );
        }

        pill = if selected {
            pill.bg(gpui::white())
                .text_color(gpui::rgb(INK_PRIMARY))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .border_1()
                .border_color(gpui::black().opacity(0.06))
                .shadow_xs()
        } else {
            pill.text_color(gpui::rgb(INK_MUTED))
                .font_weight(gpui::FontWeight::MEDIUM)
                .hover(|style| {
                    style
                        .bg(gpui::black().opacity(0.04))
                        .text_color(gpui::rgb(INK_PRIMARY))
                })
        };

        bar = bar.child(pill.on_click(cx.listener(move |this, _, window, cx| {
            this.set_active_tab(tab, window, cx);
        })));
    }
    bar.into_any_element()
}

/// View model passed into [`render_devices_tab`] from `HistoryPanel`.
pub(crate) struct DevicesViewProps<'a> {
    pub(crate) snapshot: &'a DeviceSnapshot,
    pub(crate) settings: &'a Settings,
    pub(crate) add_peer_input: &'a Entity<InputState>,
    pub(crate) status_hint: Option<&'a str>,
    pub(crate) scroll_handle: &'a ScrollHandle,
}

/// Renders the `设备` tab with Bluetooth-style connection lifecycle controls
/// (manual connect/disconnect, auto-connect toggle, multi-NIC route book,
/// add-by-IP for LAN/ZeroTier, trust-tier isolation, and delete/unpair).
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
        .overflow_y_scroll()
        .track_scroll(scroll_handle);

    if let Some(hint) = status_hint
        && !hint.is_empty()
    {
        content = content.child(
            div()
                .w_full()
                .px_3p5()
                .py_1p5()
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.06))
                .border_b_1()
                .border_color(gpui::black().opacity(0.06))
                .text_size(px(11.5))
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(hint.to_string())),
        );
    }

    // 1. Pending pairing requests: distinguish outgoing ("waiting for peer")
    // from incoming ("peer asked to pair with us").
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
                format!("配对请求 · {title}"),
                format!("验证码：{}", request.pin),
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
                    .px_2p5()
                    .py_1()
                    .rounded(px(6.0))
                    .bg(gpui::rgb(ACCENT_BLUE))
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
                .px_2()
                .py_1()
                .rounded(px(6.0))
                .bg(gpui::black().opacity(0.06))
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
                .py_2p5()
                .gap_2()
                .items_center()
                .justify_between()
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.06))
                .border_b_1()
                .border_color(gpui::black().opacity(0.06))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(0.0))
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
                                .text_color(gpui::rgb(INK_MUTED))
                                .child(SharedString::from(subtitle)),
                        ),
                )
                .child(action_row),
        );
    }

    // 2. Local device identity & sync engine status row.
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
            "本机在线 · 已发现 {} 台",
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
    content = content.child(inset_row(
        "device-local-self",
        IconName::Laptop,
        &settings.sync_device_name,
        &local_status,
        Some(local_bars),
        true,
        move |_, _, cx| open_settings_pane(cx, Some(settings_ui::Pane::Sync)),
    ));

    // 2.5. Inline add-device / add-friend bar (works across LAN & ZeroTier NICs).
    content = content.child(
        h_flex()
            .w_full()
            .px_3p5()
            .py_2()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(gpui::black().opacity(0.06))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(Input::new(add_peer_input).xsmall().cleanable(true)),
            )
            .child(
                div()
                    .id("devices-add-peer-submit")
                    .px_2p5()
                    .py_1()
                    .rounded(px(6.0))
                    .bg(gpui::rgb(ACCENT_BLUE))
                    .hover(|s| s.opacity(0.9))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::white())
                    .child("添加直连")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_add_peer_address(window, cx);
                    })),
            ),
    );

    // 3. Paired devices & friends (Bluetooth-style connect / disconnect / auto-connect / unpair).
    if !snapshot.paired.is_empty() {
        content = content.child(section_label("已配对设备与好友 · 多网卡自动探测切换"));
        for peer in &snapshot.paired {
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
            let screen_peer_id = peer.peer_id.clone();
            let unpair_peer_id = peer.peer_id.clone();

            let mut top_actions = h_flex().gap_1p5().items_center().child(
                div()
                    .id(SharedString::from(format!("peer-conn-{}", peer.peer_id)))
                    .px_2()
                    .py_0p5()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .bg(if is_online {
                        gpui::black().opacity(0.06)
                    } else {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                    })
                    .text_color(if is_online {
                        gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
                    } else {
                        gpui::white()
                    })
                    .child(if is_online { "断开" } else { "连接" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_online {
                            this.disconnect_peer(conn_peer_id.clone(), cx);
                        } else {
                            this.connect_peer(conn_peer_id.clone(), cx);
                        }
                    })),
            );

            if !is_friend && is_online {
                top_actions = top_actions.child(
                    div()
                        .id(SharedString::from(format!("peer-screen-{}", peer.peer_id)))
                        .px_2()
                        .py_0p5()
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .bg(gpui::rgb(ONLINE_GREEN).opacity(0.12))
                        .text_color(gpui::rgb(0x1B7F37))
                        .hover(|s| s.bg(gpui::rgb(ONLINE_GREEN).opacity(0.20)))
                        .child("屏幕")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect_peer_screen(screen_peer_id.clone(), cx);
                        })),
                );
            }

            top_actions = top_actions.child(
                div()
                    .id(SharedString::from(format!("peer-chat-{}", peer.peer_id)))
                    .px_2()
                    .py_0p5()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                    .text_color(gpui::rgb(ACCENT_BLUE))
                    .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.18)))
                    .child("对话")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_dm_with_peer(
                            dm_peer_id.clone(),
                            dm_peer_name.clone(),
                            window,
                            cx,
                        );
                    })),
            );

            content = content.child(
                v_flex()
                    .w_full()
                    .px_3p5()
                    .py_2()
                    .gap_1p5()
                    .border_b_1()
                    .border_color(gpui::black().opacity(0.06))
                    .hover(|style| style.bg(gpui::black().opacity(0.02)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(24.0))
                                    .rounded(px(6.0))
                                    .bg(if is_online {
                                        gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12)
                                    } else {
                                        gpui::black().opacity(0.05)
                                    })
                                    .text_color(if is_online {
                                        gpui::Hsla::from(gpui::rgb(0x1B7F37))
                                    } else {
                                        gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
                                    })
                                    .child(Icon::new(IconName::Monitor).xsmall()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::rgb(INK_PRIMARY))
                                    .child(SharedString::from(label)),
                            )
                            .child(signal_bars(bars))
                            .child(top_actions),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .pl(px(32.0))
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
                                                "自动连:开"
                                            } else {
                                                "自动连:关"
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
    }

    // 4. Discovered unpaired devices on LAN.
    if !snapshot.discovered_unpaired.is_empty() {
        content = content.child(section_label("附近发现"));
        for peer in &snapshot.discovered_unpaired {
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
                    .px_2()
                    .py_0p5()
                    .rounded(px(6.0))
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
                    .px_2p5()
                    .py_0p5()
                    .rounded(px(6.0))
                    .bg(gpui::rgb(ACCENT_BLUE))
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::white())
                    .cursor_pointer()
                    .child("配对")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request_pairing(peer_id.clone(), cx);
                    }))
                    .into_any_element()
            };
            content = content.child(
                h_flex()
                    .w_full()
                    .px_3p5()
                    .py_2p5()
                    .gap_2p5()
                    .items_center()
                    .border_b_1()
                    .border_color(gpui::black().opacity(0.06))
                    .hover(|style| style.bg(gpui::black().opacity(0.025)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                            .text_color(gpui::rgb(ACCENT_BLUE))
                            .child(Icon::new(IconName::Wifi).xsmall()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child(SharedString::from(title)),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(gpui::rgb(INK_SUBTLE))
                            .child(SharedString::from(crate::peers::short_peer_id(
                                &peer.peer_id,
                            ))),
                    )
                    .child(action_el),
            );
        }
    }

    // 5. Helpful action row when no remote devices are paired yet.
    if snapshot.paired.is_empty() && snapshot.discovered_unpaired.is_empty() {
        let hint = if settings.sync_enabled {
            "同一局域网下开启同步的设备会自动出现在这里，也可在设置里手动输入地址直连。"
        } else {
            "开启多设备同步后，即可自动发现局域网终端并配对，后续用于群聊、文件共享与键鼠协同。"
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

/// View model passed into [`render_shares_tab`] from `HistoryPanel`.
pub(crate) struct SharesViewProps<'a> {
    pub(crate) snapshot: &'a DeviceSnapshot,
    pub(crate) settings: &'a Settings,
    pub(crate) file_shares: &'a [FileShare],
    pub(crate) share_port: Option<u16>,
    pub(crate) collab_caps: &'a CollabCapabilities,
    pub(crate) kvm_status: &'a KvmRuntimeStatus,
    pub(crate) collab_hint: Option<&'a str>,
    pub(crate) scroll_handle: &'a ScrollHandle,
}

/// Renders the live `共享` tab (hosted & received HTTP Range / WebDAV network
/// shares with instant RO/RW toggle and revocation, plus Phase 4 KVM/Screen controls).
pub(crate) fn render_shares_tab(
    props: SharesViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let SharesViewProps {
        snapshot,
        settings,
        file_shares,
        share_port,
        collab_caps,
        kvm_status,
        collab_hint,
        scroll_handle,
    } = props;
    let mut content = v_flex()
        .id("shares-tab-scroll")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(scroll_handle);

    let status_text = if settings.sync_enabled && snapshot.status.listening.is_some() {
        match share_port {
            Some(port) => format!("HTTP/WebDAV :{port} · 在线 {} 台", snapshot.online_count()),
            None => format!("已就绪 · 在线 {} 台", snapshot.online_count()),
        }
    } else if settings.sync_enabled {
        "同步启动中".to_string()
    } else {
        "请先开启同步".to_string()
    };
    let bars = if settings.sync_enabled && snapshot.status.listening.is_some() {
        if snapshot.online_count() > 0 { 3 } else { 2 }
    } else {
        0
    };

    content = content.child(inset_row(
        "share-network-status",
        IconName::Wifi,
        "局域网协同与 WebDAV 通道",
        &status_text,
        Some(bars),
        true,
        move |_, _, cx| open_settings_pane(cx, Some(settings_ui::Pane::Sync)),
    ));

    let local_shares: Vec<&FileShare> = file_shares.iter().filter(|s| s.is_local).collect();
    let remote_shares: Vec<&FileShare> = file_shares.iter().filter(|s| !s.is_local).collect();

    if local_shares.is_empty() && remote_shares.is_empty() {
        content = content.child(
            v_flex()
                .w_full()
                .px_4()
                .py_4()
                .gap_1p5()
                .items_center()
                .border_b_1()
                .border_color(gpui::black().opacity(0.06))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(gpui::rgb(INK_PRIMARY))
                        .child("暂无网络共享"),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(gpui::rgb(INK_MUTED))
                        .child("在「对话」页点击网络共享图标，即可零拷贝分享文件或挂载目录（默认只读，随时撤销）。"),
                )
                .child(
                    div()
                        .id("shares-goto-chat-btn")
                        .mt_1()
                        .px_3()
                        .py_1()
                        .rounded(px(7.0))
                        .bg(gpui::rgb(ACCENT_BLUE))
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(gpui::white())
                        .cursor_pointer()
                        .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.88)))
                        .child("前往对话发起共享")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_active_tab(PanelTab::Chat, window, cx);
                        })),
                ),
        );
    } else {
        if !local_shares.is_empty() {
            content = content.child(section_label("我共享出去的"));
            for share in local_shares {
                content = content.child(render_share_center_row(share, cx));
            }
        }
        if !remote_shares.is_empty() {
            content = content.child(section_label("收到的网络共享"));
            for share in remote_shares {
                content = content.child(render_share_center_row(share, cx));
            }
        }
    }

    if let Some(hint) = collab_hint
        && !hint.is_empty()
    {
        content = content.child(
            div()
                .w_full()
                .px_3p5()
                .py_1p5()
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.06))
                .border_b_1()
                .border_color(gpui::black().opacity(0.06))
                .text_size(px(11.5))
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(hint.to_string())),
        );
    }

    content = content
        .child(section_label("键鼠共享（KVM · lan-mouse）"))
        .child(render_kvm_section(
            snapshot,
            settings,
            collab_caps,
            kvm_status,
            cx,
        ))
        .child(section_label("屏幕共享 / 远程控制"))
        .child(render_screen_share_section(
            snapshot,
            settings,
            collab_caps,
            cx,
        ));

    content.into_any_element()
}

fn render_kvm_section(
    snapshot: &DeviceSnapshot,
    settings: &Settings,
    caps: &CollabCapabilities,
    kvm_status: &KvmRuntimeStatus,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let edges = collab::load_kvm_edges(settings);
    let port = collab::load_kvm_port(settings);
    let self_peers: Vec<&PairedPeer> = snapshot
        .paired
        .iter()
        .filter(|p| p.trust_tier == TrustTier::SelfDevice)
        .collect();

    let (status_label, status_bg, status_fg): (String, gpui::Hsla, gpui::Hsla) =
        if kvm_status.running {
            (
                format!("运行中 · {} 台", kvm_status.active_clients),
                gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12),
                gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)),
            )
        } else if caps.lan_mouse_bin.is_some() {
            (
                format!("就绪 · :{port}"),
                gpui::black().opacity(0.05),
                gpui::Hsla::from(gpui::rgb(INK_MUTED)),
            )
        } else {
            (
                "未安装 lan-mouse".to_string(),
                gpui::black().opacity(0.05),
                gpui::Hsla::from(gpui::rgb(INK_SUBTLE)),
            )
        };

    let mut box_el = v_flex()
        .w_full()
        .border_b_1()
        .border_color(gpui::black().opacity(0.06))
        .child(
            h_flex()
                .w_full()
                .px_3p5()
                .py_2p5()
                .gap_2p5()
                .items_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(26.0))
                        .rounded(px(7.0))
                        .bg(if kvm_status.running {
                            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12)
                        } else {
                            gpui::black().opacity(0.04)
                        })
                        .text_color(if kvm_status.running {
                            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN))
                        } else {
                            gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
                        })
                        .child(Icon::new(IconName::Keyboard).xsmall()),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(gpui::rgb(INK_PRIMARY))
                                .child("跨屏键鼠协同（仅本人设备）"),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(gpui::rgb(INK_SUBTLE))
                                .child(if caps.lan_mouse_bin.is_some() {
                                    "鼠标滑过屏幕边缘无缝切屏 · 崩溃与主程序隔离"
                                } else {
                                    collab::kvm_install_hint()
                                }),
                        ),
                )
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(5.0))
                        .bg(status_bg)
                        .text_size(px(10.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(status_fg)
                        .child(SharedString::from(status_label)),
                )
                .child(share_row_btn(
                    "collab-kvm-toggle".to_string(),
                    if kvm_status.running {
                        "停止"
                    } else {
                        "启动"
                    },
                    !kvm_status.running && caps.lan_mouse_bin.is_some(),
                    cx.listener(|this, _, _, cx| {
                        this.toggle_kvm_sidecar(cx);
                    }),
                )),
        );

    if let Some(err) = &kvm_status.last_error {
        box_el = box_el.child(
            div()
                .px_3p5()
                .pb_2()
                .text_size(px(11.0))
                .text_color(gpui::rgb(0xD97706))
                .child(SharedString::from(err.clone())),
        );
    }

    if self_peers.is_empty() {
        box_el = box_el.child(
            div()
                .px_3p5()
                .pb_2p5()
                .text_size(px(11.5))
                .text_color(gpui::rgb(INK_SUBTLE))
                .child("配对一台「我的设备」后，可在这里配置它在当前屏幕的左 / 右 / 上 / 下方位。"),
        );
    } else {
        for peer in self_peers {
            let current_edge = edges.get(&peer.peer_id).copied().unwrap_or_default();
            let host =
                crate::sync_runtime::peer_lan_host(&peer.peer_id).or_else(|| peer.preferred_host());
            let subtitle = match &host {
                Some(ip) => format!("{} · {ip}", peer.label()),
                None => format!("{} · 等待局域网地址", peer.label()),
            };
            let mut edge_bar = h_flex().gap_1();
            for edge in KvmEdge::ALL {
                let selected = edge == current_edge;
                let peer_id = peer.peer_id.clone();
                edge_bar = edge_bar.child(
                    div()
                        .id(SharedString::from(format!(
                            "kvm-edge-{}-{:?}",
                            peer.peer_id, edge
                        )))
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .bg(if selected {
                            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                        } else {
                            gpui::black().opacity(0.045)
                        })
                        .text_color(if selected {
                            gpui::white()
                        } else {
                            gpui::Hsla::from(gpui::rgb(INK_MUTED))
                        })
                        .hover(|s| {
                            if selected {
                                s.bg(gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.90))
                            } else {
                                s.bg(gpui::black().opacity(0.08))
                            }
                        })
                        .child(edge.label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_kvm_peer_edge(peer_id.clone(), edge, cx);
                        })),
                );
            }
            box_el = box_el.child(
                h_flex()
                    .w_full()
                    .px_3p5()
                    .pb_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(gpui::rgb(INK_MUTED))
                            .child(SharedString::from(subtitle)),
                    )
                    .child(edge_bar),
            );
        }
    }

    box_el.into_any_element()
}

fn render_screen_share_section(
    snapshot: &DeviceSnapshot,
    settings: &Settings,
    caps: &CollabCapabilities,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let preferred = collab::load_screen_engine(settings);
    let self_peers: Vec<&PairedPeer> = snapshot
        .paired
        .iter()
        .filter(|p| p.trust_tier == TrustTier::SelfDevice)
        .collect();

    let mut engine_pills = h_flex().gap_1();
    for engine in ScreenShareEngine::ALL {
        let selected = engine == preferred;
        let available = caps.is_available(engine);
        engine_pills = engine_pills.child(
            div()
                .id(SharedString::from(format!(
                    "screen-engine-{}",
                    engine.as_str()
                )))
                .px_1p5()
                .py_0p5()
                .rounded(px(5.0))
                .cursor_pointer()
                .text_size(px(10.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .bg(if selected {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                } else {
                    gpui::black().opacity(0.045)
                })
                .text_color(if selected {
                    gpui::white()
                } else if available {
                    gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
                } else {
                    gpui::Hsla::from(gpui::rgb(INK_SUBTLE))
                })
                .child(engine.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_screen_share_engine(engine, cx);
                })),
        );
    }

    let engine_subtitle = match preferred {
        ScreenShareEngine::NativeP2p => "无中转服务器 · P2P 多网卡直连（LAN / ZeroTier）",
        ScreenShareEngine::Vnc => "可选直连外部客户端 · 系统 VNC",
        ScreenShareEngine::Moonlight => "可选直连外部客户端 · Moonlight",
        ScreenShareEngine::RustDesk => "可选直连外部客户端 · RustDesk 直连 IP",
    };

    let mut box_el = v_flex().w_full().pb_2().child(
        h_flex()
            .w_full()
            .px_3p5()
            .py_2p5()
            .gap_2p5()
            .items_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(26.0))
                    .rounded(px(7.0))
                    .bg(gpui::black().opacity(0.04))
                    .text_color(gpui::rgb(INK_PRIMARY))
                    .child(Icon::new(IconName::Monitor).xsmall()),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child("免中转服务器 · 屏幕共享"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(INK_SUBTLE))
                            .child(engine_subtitle),
                    ),
            )
            .child(engine_pills),
    );

    if self_peers.is_empty() {
        box_el = box_el.child(
            div()
                .px_3p5()
                .pb_2()
                .text_size(px(11.5))
                .text_color(gpui::rgb(INK_SUBTLE))
                .child("配对「自用设备」后可一键 P2P 直连远程屏幕（无需任何中转服务器）。"),
        );
    } else {
        for peer in self_peers {
            let host =
                crate::sync_runtime::peer_lan_host(&peer.peer_id).or_else(|| peer.preferred_host());
            let peer_id = peer.peer_id.clone();
            let peer_name = peer.label();
            let detail = match &host {
                Some(ip) if peer.is_online => format!("{peer_name} · 已连接 ({ip})"),
                Some(ip) => format!("{peer_name} · 未连接 ({ip})"),
                None if peer.is_online => format!("{peer_name} · 已连接"),
                None => format!("{peer_name} · 未连接"),
            };
            let primary = if preferred == ScreenShareEngine::NativeP2p {
                peer.is_online
            } else {
                host.is_some()
            };
            box_el = box_el.child(
                h_flex()
                    .w_full()
                    .px_3p5()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child(SharedString::from(detail)),
                    )
                    .child(share_row_btn(
                        format!("screen-connect-{}", peer.peer_id),
                        "直连屏幕",
                        primary,
                        cx.listener(move |this, _, _, cx| {
                            this.connect_peer_screen(peer_id.clone(), cx);
                        }),
                    )),
            );
        }
    }

    box_el.into_any_element()
}

fn render_share_center_row(share: &FileShare, cx: &mut gpui::Context<HistoryPanel>) -> AnyElement {
    const WARN_AMBER: u32 = 0xD97706;
    let active = share.is_active();
    let rw = share.access_mode.is_read_write();
    let size_part = if share.is_dir {
        "WebDAV 目录".to_string()
    } else {
        format!("{} · HTTP Range", format_byte_size(share.size_bytes))
    };
    let subtitle = if share.is_local {
        size_part
    } else {
        format!("来自 {} · {size_part}", share.owner_name)
    };
    let (badge_label, badge_bg, badge_fg): (&str, gpui::Hsla, gpui::Hsla) = if !active {
        (
            "已停止",
            gpui::black().opacity(0.05),
            gpui::Hsla::from(gpui::rgb(INK_SUBTLE)),
        )
    } else if rw {
        (
            "可读写",
            gpui::Hsla::from(gpui::rgb(WARN_AMBER)).opacity(0.14),
            gpui::Hsla::from(gpui::rgb(WARN_AMBER)),
        )
    } else {
        (
            "只读",
            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12),
            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)),
        )
    };

    let mut row = v_flex()
        .w_full()
        .px_3p5()
        .py_2p5()
        .gap_1p5()
        .border_b_1()
        .border_color(gpui::black().opacity(0.06))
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
                        .size(px(26.0))
                        .rounded(px(7.0))
                        .bg(if active {
                            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.10)
                        } else {
                            gpui::black().opacity(0.04)
                        })
                        .text_color(if active {
                            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                        } else {
                            gpui::Hsla::from(gpui::rgb(INK_SUBTLE))
                        })
                        .child(Icon::new(IconName::FolderSync).xsmall()),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if active {
                                    gpui::rgb(INK_PRIMARY)
                                } else {
                                    gpui::rgb(INK_MUTED)
                                })
                                .child(SharedString::from(share.display_name.clone())),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.0))
                                .text_color(gpui::rgb(INK_SUBTLE))
                                .child(SharedString::from(subtitle)),
                        ),
                )
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(5.0))
                        .bg(badge_bg)
                        .text_size(px(10.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(badge_fg)
                        .child(badge_label),
                ),
        );

    if active {
        let mut actions = h_flex().w_full().pl(px(36.0)).gap_1p5().flex_wrap();
        if share.is_local {
            let toggle_id = share.id.clone();
            let revoke_id = share.id.clone();
            let toggle_label = if rw { "切为只读" } else { "允许读写" };
            actions = actions.child(share_row_btn(
                format!("shr-row-mode-{}", share.id),
                toggle_label,
                false,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_file_share_access_mode(toggle_id.clone(), cx);
                }),
            ));
            if let Some(url) = share.primary_url() {
                let copy_url = url.to_string();
                actions = actions.child(share_row_btn(
                    format!("shr-row-copy-{}", share.id),
                    "复制链接",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.copy_share_url(copy_url.clone(), cx);
                    }),
                ));
            }
            if let Some(root) = share.root_path.as_deref() {
                let reveal_path = PathBuf::from(root);
                actions = actions.child(share_row_btn(
                    format!("shr-row-reveal-{}", share.id),
                    "定位",
                    false,
                    cx.listener(move |_, _, _, _| {
                        reveal_local_file(&reveal_path);
                    }),
                ));
            }
            actions = actions.child(share_row_btn(
                format!("shr-row-revoke-{}", share.id),
                "停止共享",
                false,
                cx.listener(move |this, _, _, cx| {
                    this.revoke_file_share(revoke_id.clone(), cx);
                }),
            ));
        } else if let Some(url) = share.primary_url() {
            let open_url = url.to_string();
            let copy_url = url.to_string();
            if share.is_dir {
                let mount_url = url.to_string();
                actions = actions
                    .child(share_row_btn(
                        format!("shr-row-mount-{}", share.id),
                        "原生挂载",
                        true,
                        cx.listener(move |_, _, _, _| {
                            mount_webdav_url(&mount_url);
                        }),
                    ))
                    .child(share_row_btn(
                        format!("shr-row-browse-{}", share.id),
                        "浏览器",
                        false,
                        cx.listener(move |_, _, _, _| {
                            open_remote_url(&open_url);
                        }),
                    ));
            } else {
                actions = actions.child(share_row_btn(
                    format!("shr-row-open-{}", share.id),
                    "直接打开",
                    true,
                    cx.listener(move |_, _, _, _| {
                        open_remote_url(&open_url);
                    }),
                ));
            }
            actions = actions.child(share_row_btn(
                format!("shr-row-copy-{}", share.id),
                "复制链接",
                false,
                cx.listener(move |this, _, _, cx| {
                    this.copy_share_url(copy_url.clone(), cx);
                }),
            ));
        }
        row = row.child(actions);
    }

    row.into_any_element()
}

fn share_row_btn(
    id: String,
    label: &'static str,
    primary: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let mut btn = div()
        .id(SharedString::from(id))
        .px_2()
        .py_0p5()
        .rounded(px(5.0))
        .text_size(px(11.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .cursor_pointer()
        .child(label)
        .on_click(on_click);
    btn = if primary {
        btn.bg(gpui::rgb(ACCENT_BLUE))
            .text_color(gpui::white())
            .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.88)))
    } else {
        btn.bg(gpui::black().opacity(0.045))
            .text_color(gpui::rgb(INK_PRIMARY))
            .hover(|s| s.bg(gpui::black().opacity(0.08)))
    };
    btn.into_any_element()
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
            format!("在线 {online} 台 · ⌘1-4 切页")
        } else {
            format!("{visible_count} 条记录 · 等待设备连接")
        }
    } else {
        format!("{visible_count} 条记录 · ⌘1-4 切页")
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
        .px_3p5()
        .pt_2p5()
        .pb_1()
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
        .px_3p5()
        .py_2p5()
        .gap_2p5()
        .items_center()
        .border_b_1()
        .border_color(gpui::black().opacity(0.06))
        .cursor_pointer()
        .hover(|style| style.bg(gpui::black().opacity(0.03)))
        .child(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(24.0))
                .rounded(px(6.0))
                .bg(gpui::black().opacity(0.04))
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(Icon::new(icon).xsmall()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(72.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(13.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(title.to_string())),
        )
        .child(
            div()
                .max_w(px(230.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(12.0))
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
    fn shortcuts_map_to_the_four_tabs() {
        assert_eq!(PanelTab::from_shortcut_key("1"), Some(PanelTab::Clipboard));
        assert_eq!(PanelTab::from_shortcut_key("2"), Some(PanelTab::Chat));
        assert_eq!(PanelTab::from_shortcut_key("3"), Some(PanelTab::Shares));
        assert_eq!(PanelTab::from_shortcut_key("4"), Some(PanelTab::Devices));
        assert_eq!(PanelTab::from_shortcut_key("5"), None);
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
        assert_eq!(snap.badge_count(), 3);
    }
}
