//! WeChat-style multi-device hub (`对话`).
//!
//! Three-level navigation:
//! 1. **Contact / Conversation List**: Every paired device (as a friend) plus
//!    group chats, with online dot, last message preview, timestamp, unread
//!    badge, and active KVM / file-share badges.
//! 2. **Friend / Group Chat Room**: Back button, clickable device/group header
//!    and `···` info button, scrollable message timeline (text, inline images,
//!    file copies, WebDAV share cards), and a WeChat-style `+` action drawer
//!    uniting **发图片**, **发文件**, **文件共享**, **屏幕共享**, and **键鼠控制**.
//! 3. **Chat Info (`聊天信息` / `群聊信息`)**: WeChat-style member avatar grid
//!    with a `+` tile to add other paired devices (creating a named group from a
//!    1:1 device chat or inviting more devices into an existing group) and inline
//!    group naming / renaming synced across all members.

use std::path::{Path, PathBuf};

use chrono::{Local, TimeZone};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, Sizable};
use manis_pocket_core::chat::{
    ChatMessage, Conversation, ConversationKind, FileShare, MessageKind, ShareAccessMode,
    TrustTier, format_byte_size,
};

use crate::collab::{self, KvmEdge, KvmRuntimeStatus};
use crate::gpui::{
    self, AnyElement, Entity, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div, img, px,
};
use crate::panel::HistoryPanel;
use crate::panel::tabs::{
    ACCENT_BLUE, CANVAS_BG, DeviceSnapshot, HEADER_STRIP_BG, INK_MUTED, INK_PRIMARY, INK_SUBTLE,
    ONLINE_GREEN, PanelTab, TRACK_BG, UNREAD_RED,
};
use crate::peers::PairedPeer;
use crate::settings::Settings;
use crate::{h_flex, v_flex};

const WARN_AMBER: u32 = 0xD97706;
const TILE_EMERALD: u32 = 0x10B981;
const TILE_AMBER: u32 = 0xF59E0B;
const TILE_INDIGO: u32 = 0x6366F1;
const TILE_TEAL: u32 = 0x0D9488;
/// Gap (5 minutes) that inserts a centered WeChat-style timestamp divider in the timeline.
const TIME_CLUSTER_GAP_MS: i64 = 5 * 60 * 1000;

/// Expandable tray below the WeChat composer inside an active chat room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChatComposerPanel {
    #[default]
    None,
    /// WeChat-style `+` grid: 发图片 / 发文件 / 文件共享 / 屏幕共享 / 键鼠控制.
    MoreGrid,
    /// Inline HTTP/WebDAV file-share creator + active shares manager for this chat.
    FileShare,
    /// Inline built-in P2P KVM control panel for this `SelfDevice` friend.
    KvmControl,
}

/// Sub-view inside an active conversation (WeChat-style `聊天信息` / `群聊信息`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChatInfoMode {
    /// Normal chat room timeline and composer.
    #[default]
    Closed,
    /// WeChat-style `聊天信息` / `群聊信息` overview (member avatar grid + `+` + group name).
    Overview,
    /// Picking additional paired devices to start a named group (from DM) or add to a group.
    AddingMembers,
    /// Inline group-name editor inside `群聊信息`.
    RenamingGroup,
}

/// View model passed into [`render_chat_tab`] from `HistoryPanel`.
pub(crate) struct ChatViewProps<'a> {
    pub(crate) snapshot: &'a DeviceSnapshot,
    pub(crate) settings: &'a Settings,
    pub(crate) conversations: &'a [Conversation],
    pub(crate) active_conversation_id: Option<&'a str>,
    pub(crate) messages: &'a [ChatMessage],
    pub(crate) file_shares: &'a [FileShare],
    pub(crate) share_port: Option<u16>,
    pub(crate) kvm_status: &'a KvmRuntimeStatus,
    pub(crate) chat_info_mode: ChatInfoMode,
    pub(crate) group_draft_members: &'a [String],
    pub(crate) chat_panel: ChatComposerPanel,
    pub(crate) share_draft_mode: ShareAccessMode,
    pub(crate) chat_input: &'a Entity<InputState>,
    pub(crate) group_name_input: &'a Entity<InputState>,
    pub(crate) chat_list_scroll_handle: &'a ScrollHandle,
    pub(crate) chat_info_scroll_handle: &'a ScrollHandle,
    pub(crate) scroll_handle: &'a ScrollHandle,
    pub(crate) status_hint: Option<&'a str>,
}

/// One row in the outer WeChat-style friend/device & group list.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContactRow {
    key: String,
    title: String,
    kind: ConversationKind,
    peer_id: Option<String>,
    conversation_id: Option<String>,
    trust_tier: Option<TrustTier>,
    is_online: bool,
    unread_count: i64,
    preview: String,
    updated_at: i64,
    active_shares: usize,
    kvm_edge: Option<KvmEdge>,
    member_count: usize,
}

/// Synthesizes a WeChat-style sorted contact list combining every paired device
/// (even before the first message is sent) and every multi-device group chat.
fn build_contact_rows(
    snapshot: &DeviceSnapshot,
    conversations: &[Conversation],
    file_shares: &[FileShare],
    settings: &Settings,
    kvm_status: &KvmRuntimeStatus,
) -> Vec<ContactRow> {
    let kvm_edges = collab::load_kvm_edges(settings);
    let mut rows = Vec::new();

    // 1. Every paired device appears as a friend in the outer list.
    for peer in &snapshot.paired {
        let dm = conversations.iter().find(|c| {
            c.kind == ConversationKind::Direct
                && c.member_peer_ids.iter().any(|m| m == &peer.peer_id)
        });
        let conv_id = dm.map(|c| c.id.clone());
        let active_shares = conv_id
            .as_deref()
            .map(|cid| {
                file_shares
                    .iter()
                    .filter(|s| s.conversation_id == cid && s.is_active())
                    .count()
            })
            .unwrap_or(0);
        let kvm_edge = if peer.trust_tier == TrustTier::SelfDevice && kvm_status.running {
            kvm_edges
                .get(&peer.peer_id)
                .copied()
                .filter(|&e| e != KvmEdge::Disabled)
        } else {
            None
        };
        let preview = dm
            .map(|c| c.last_message_preview.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if peer.is_online {
                    if peer.trust_tier == TrustTier::SelfDevice {
                        "在线 · 点击发消息、文件共享、控屏或键鼠协同".to_string()
                    } else {
                        "好友在线 · 点击发消息、传图片或文件共享".to_string()
                    }
                } else {
                    "离线 · 点击进入会话或重新连接".to_string()
                }
            });

        rows.push(ContactRow {
            key: format!("peer-{}", peer.peer_id),
            title: peer.label(),
            kind: ConversationKind::Direct,
            peer_id: Some(peer.peer_id.clone()),
            conversation_id: conv_id,
            trust_tier: Some(peer.trust_tier),
            is_online: peer.is_online,
            unread_count: dm.map(|c| c.unread_count.max(0)).unwrap_or(0),
            preview,
            updated_at: dm.map(|c| c.updated_at).unwrap_or(0),
            active_shares,
            kvm_edge,
            member_count: 2,
        });
    }

    // 2. Group conversations (plus any orphaned DM history whose peer was later unpaired).
    for conv in conversations {
        if conv.kind == ConversationKind::Direct {
            let already_listed = conv
                .member_peer_ids
                .iter()
                .any(|mid| snapshot.paired.iter().any(|paired| &paired.peer_id == mid));
            if already_listed {
                continue;
            }
        }
        let active_shares = file_shares
            .iter()
            .filter(|s| s.conversation_id == conv.id && s.is_active())
            .count();
        let is_online = is_conversation_online(conv, snapshot);
        let preview = if !conv.last_message_preview.trim().is_empty() {
            conv.last_message_preview.trim().to_string()
        } else {
            format!("群聊 · {} 台设备", conv.member_peer_ids.len() + 1)
        };
        rows.push(ContactRow {
            key: format!("conv-{}", conv.id),
            title: conv.title.clone(),
            kind: conv.kind,
            peer_id: None,
            conversation_id: Some(conv.id.clone()),
            trust_tier: None,
            is_online,
            unread_count: conv.unread_count.max(0),
            preview,
            updated_at: conv.updated_at,
            active_shares,
            kvm_edge: None,
            member_count: conv.member_peer_ids.len() + 1,
        });
    }

    rows.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.is_online.cmp(&a.is_online))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });

    rows
}

/// Renders the full WeChat-style `对话` tab:
/// - When no conversation is open: outer friend/device & group list.
/// - When a friend/group is clicked: drill-down chat room (or its `聊天信息` / `群聊信息` view).
pub(crate) fn render_chat_tab(
    props: ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let active_conv = props
        .active_conversation_id
        .and_then(|id| props.conversations.iter().find(|c| c.id == id));

    match active_conv {
        Some(conv) if props.chat_info_mode != ChatInfoMode::Closed => {
            render_chat_info_view(conv, &props, cx)
        }
        Some(conv) => render_chat_room(conv, &props, cx),
        None => render_contact_list_view(&props, cx),
    }
}

fn render_contact_list_view(
    props: &ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut root = v_flex()
        .size_full()
        .bg(gpui::rgb(CANVAS_BG))
        .overflow_hidden();

    let total_friends = props.snapshot.paired.len();
    let online_friends = props.snapshot.online_count();
    let subtitle = if total_friends == 0 {
        "尚未添加好友设备".to_string()
    } else {
        format!("在线 {online_friends} / 共 {total_friends} 台")
    };

    // 1. Clean white top bar (group creation happens inside a device chat like WeChat).
    let header = h_flex()
        .w_full()
        .px_4()
        .py_2p5()
        .gap_2()
        .items_center()
        .justify_between()
        .bg(gpui::white())
        .border_b_1()
        .border_color(gpui::black().opacity(0.06))
        .child(
            h_flex()
                .gap_2()
                .items_baseline()
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(gpui::rgb(INK_PRIMARY))
                        .child("好友与设备"),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(gpui::rgb(INK_SUBTLE))
                        .child(SharedString::from(subtitle)),
                ),
        );

    root = root.child(header);

    // 2. Optional feedback banner.
    if let Some(hint) = props.status_hint
        && !hint.trim().is_empty()
    {
        root = root.child(
            div()
                .mx_3()
                .mt_2p5()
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

    // 4. Inset-grouped white card holding the WeChat friend/conversation list.
    let rows = build_contact_rows(
        props.snapshot,
        props.conversations,
        props.file_shares,
        props.settings,
        props.kvm_status,
    );

    if rows.is_empty() {
        root = root.child(render_empty_chat_state(cx));
    } else {
        let mut scroller = v_flex()
            .id("chat-contact-list-scroll")
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .px_3()
            .py_3()
            .overflow_y_scroll()
            .track_scroll(props.chat_list_scroll_handle);

        let mut card = v_flex()
            .w_full()
            .rounded(px(13.0))
            .bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.06))
            .shadow_xs()
            .overflow_hidden();

        for (idx, row) in rows.into_iter().enumerate() {
            if idx > 0 {
                card = card.child(
                    div()
                        .ml(px(68.0))
                        .h(px(1.0))
                        .bg(gpui::black().opacity(0.055)),
                );
            }
            card = card.child(render_contact_row(row, cx));
        }

        scroller = scroller.child(card);
        root = root.child(scroller);
    }

    root.into_any_element()
}

fn render_contact_row(row: ContactRow, cx: &mut gpui::Context<HistoryPanel>) -> AnyElement {
    let is_group = row.kind == ConversationKind::Group;
    let is_friend = row.trust_tier == Some(TrustTier::Friend);
    let avatar_bg = if is_group {
        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.12)
    } else if row.is_online {
        gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12)
    } else {
        gpui::black().opacity(0.045)
    };
    let avatar_border = if is_group {
        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.18)
    } else if row.is_online {
        gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.22)
    } else {
        gpui::black().opacity(0.06)
    };
    let avatar_fg = if is_group {
        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
    } else if row.is_online {
        gpui::Hsla::from(gpui::rgb(0x1B7F37))
    } else {
        gpui::Hsla::from(gpui::rgb(INK_MUTED))
    };

    let avatar = div()
        .relative()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(42.0))
        .rounded(px(11.0))
        .bg(avatar_bg)
        .border_1()
        .border_color(avatar_border)
        .text_color(avatar_fg)
        .child(Icon::new(if is_group {
            IconName::Users
        } else {
            IconName::Monitor
        }))
        .child(
            div()
                .absolute()
                .right(px(-2.0))
                .bottom(px(-2.0))
                .size(px(11.0))
                .rounded_full()
                .bg(if row.is_online {
                    gpui::rgb(ONLINE_GREEN)
                } else {
                    gpui::rgb(0xC7C7CC)
                })
                .border_2()
                .border_color(gpui::white()),
        );

    let mut title_line = h_flex().w_full().gap_1p5().items_center().child(
        div()
            .truncate()
            .text_size(px(13.5))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(gpui::rgb(INK_PRIMARY))
            .child(SharedString::from(row.title.clone())),
    );

    let (tag_label, tag_bg, tag_fg) = if is_group {
        (
            format!("群聊 {}", row.member_count),
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.10),
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)),
        )
    } else if is_friend {
        (
            "好友".to_string(),
            gpui::Hsla::from(gpui::rgb(0xFF9F0A)).opacity(0.14),
            gpui::Hsla::from(gpui::rgb(0xB25000)),
        )
    } else {
        (
            "自用".to_string(),
            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.11),
            gpui::Hsla::from(gpui::rgb(0x1B7F37)),
        )
    };
    title_line = title_line.child(
        div()
            .flex_shrink_0()
            .px_1p5()
            .py(px(1.0))
            .rounded(px(5.0))
            .bg(tag_bg)
            .text_size(px(10.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(tag_fg)
            .child(SharedString::from(tag_label)),
    );

    if let Some(edge) = row.kvm_edge {
        title_line = title_line.child(
            div()
                .flex_shrink_0()
                .px_1p5()
                .py(px(1.0))
                .rounded(px(5.0))
                .bg(gpui::Hsla::from(gpui::rgb(TILE_TEAL)).opacity(0.14))
                .text_size(px(10.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::rgb(TILE_TEAL))
                .child(SharedString::from(format!("键鼠 {}", edge.label()))),
        );
    }

    if row.active_shares > 0 {
        title_line = title_line.child(
            div()
                .flex_shrink_0()
                .px_1p5()
                .py(px(1.0))
                .rounded(px(5.0))
                .bg(gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.12))
                .text_size(px(10.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::rgb(ACCENT_BLUE))
                .child(SharedString::from(format!("共享 {}", row.active_shares))),
        );
    }

    let time_str = if row.updated_at > 0 {
        format_chat_time(row.updated_at)
    } else {
        String::new()
    };

    let mut right_col = v_flex().flex_shrink_0().items_end().gap_1p5();
    if !time_str.is_empty() {
        right_col = right_col.child(
            div()
                .text_size(px(10.5))
                .text_color(gpui::rgb(INK_SUBTLE))
                .child(SharedString::from(time_str)),
        );
    }
    if row.unread_count > 0 {
        right_col = right_col.child(
            div()
                .min_w(px(18.0))
                .px_1p5()
                .py(px(1.0))
                .rounded_full()
                .bg(gpui::rgb(UNREAD_RED))
                .text_size(px(10.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::white())
                .child(SharedString::from(if row.unread_count > 99 {
                    "99+".to_string()
                } else {
                    row.unread_count.to_string()
                })),
        );
    } else {
        right_col = right_col.child(
            div()
                .text_color(gpui::rgb(INK_SUBTLE).opacity(0.65))
                .child(Icon::new(IconName::ChevronRight).xsmall()),
        );
    }

    let peer_id = row.peer_id.clone();
    let peer_title = row.title.clone();
    let conv_id = row.conversation_id.clone();

    h_flex()
        .id(SharedString::from(format!("chat-contact-{}", row.key)))
        .w_full()
        .px_3p5()
        .py_3()
        .gap_3()
        .items_center()
        .cursor_pointer()
        .hover(|s| s.bg(gpui::black().opacity(0.025)))
        .child(avatar)
        .child(
            v_flex()
                .flex_1()
                .min_w(px(0.0))
                .gap_1()
                .child(title_line)
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(gpui::rgb(INK_MUTED))
                        .child(SharedString::from(row.preview)),
                ),
        )
        .child(right_col)
        .on_click(cx.listener(move |this, _, window, cx| {
            if let Some(pid) = peer_id.clone() {
                this.open_dm_with_peer(pid, peer_title.clone(), window, cx);
            } else if let Some(cid) = conv_id.clone() {
                this.select_conversation(cid, window, cx);
            }
        }))
        .into_any_element()
}

/// Builds a WeChat-style default group title from the local device name and
/// selected remote device names when the user leaves the group name blank.
pub(crate) fn default_group_title(local_name: &str, remote_labels: &[String]) -> String {
    let mut names = Vec::new();
    let local = local_name.trim();
    if !local.is_empty() {
        names.push(local.to_string());
    }
    for label in remote_labels {
        let trimmed = label.trim();
        if !trimmed.is_empty() && !names.iter().any(|existing| existing == trimmed) {
            names.push(trimmed.to_string());
        }
    }
    let total = remote_labels.len() + 1;
    match names.len() {
        0 => format!("多端群聊 ({total})"),
        1..=3 => names.join("、"),
        _ => format!("{}、{} 等 {total} 台设备", names[0], names[1]),
    }
}

/// Returns paired peers that are not yet members of `conv` and can be added to
/// form a group (from a 1:1 DM) or expand an existing group.
fn selectable_peers_for_chat_info<'a>(
    conv: &Conversation,
    snapshot: &'a DeviceSnapshot,
) -> Vec<&'a PairedPeer> {
    snapshot
        .paired
        .iter()
        .filter(|peer| !conv.member_peer_ids.iter().any(|id| id == &peer.peer_id))
        .collect()
}

/// Renders the WeChat-style `聊天信息` (1:1 DM) or `群聊信息` (Group) drill-down view.
fn render_chat_info_view(
    conv: &Conversation,
    props: &ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    match props.chat_info_mode {
        ChatInfoMode::AddingMembers => render_chat_info_add_members(conv, props, cx),
        ChatInfoMode::Overview | ChatInfoMode::RenamingGroup | ChatInfoMode::Closed => {
            render_chat_info_overview(conv, props, cx)
        }
    }
}

fn render_chat_info_overview(
    conv: &Conversation,
    props: &ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let is_group = conv.kind == ConversationKind::Group;
    let remote_peer = direct_peer_for_conversation(conv, props.snapshot);
    let total_members = conv.member_peer_ids.len() + 1;
    let header_title = if is_group {
        format!("群聊信息 ({total_members})")
    } else {
        "聊天信息".to_string()
    };

    let mut root = v_flex()
        .size_full()
        .bg(gpui::rgb(CANVAS_BG))
        .overflow_hidden();

    // 1. Clean top navigation bar.
    root = root.child(
        h_flex()
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2()
            .items_center()
            .bg(gpui::white())
            .border_b_1()
            .border_color(gpui::black().opacity(0.06))
            .child(
                h_flex()
                    .id("chat-info-back")
                    .flex_shrink_0()
                    .px_1p5()
                    .py_1()
                    .gap_0p5()
                    .items_center()
                    .rounded(px(7.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.09)))
                    .text_size(px(12.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::rgb(ACCENT_BLUE))
                    .child(Icon::new(IconName::ChevronLeft).small())
                    .child("返回")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_chat_info(window, cx);
                    })),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(13.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(gpui::rgb(INK_PRIMARY))
                    .child(SharedString::from(header_title)),
            ),
    );

    // 2. Optional feedback banner.
    if let Some(hint) = props.status_hint
        && !hint.trim().is_empty()
    {
        root = root.child(
            div()
                .mx_3()
                .mt_2p5()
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

    let mut body = v_flex()
        .id("chat-info-scroll")
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .px_3()
        .py_3()
        .gap_3()
        .overflow_y_scroll()
        .track_scroll(props.chat_info_scroll_handle);

    // 3. Card 1: WeChat-style member avatar grid with trailing `+` tile.
    let mut member_grid = h_flex().w_full().flex_wrap().gap_3().items_start();

    let local_label = if props.settings.sync_device_name.trim().is_empty() {
        "本机".to_string()
    } else {
        props.settings.sync_device_name.trim().to_string()
    };
    member_grid = member_grid.child(render_member_avatar_tile(
        &local_label,
        true,
        true,
        IconName::Laptop,
    ));

    for peer_id in &conv.member_peer_ids {
        let matched = props.snapshot.paired.iter().find(|p| &p.peer_id == peer_id);
        let (label, online) = match matched {
            Some(peer) => (peer.label().to_string(), peer.is_online),
            None => (crate::peers::short_peer_id(peer_id), false),
        };
        member_grid = member_grid.child(render_member_avatar_tile(
            &label,
            online,
            false,
            IconName::Monitor,
        ));
    }

    // Trailing WeChat-style `+` tile to add other devices.
    let add_caption = if is_group { "添加" } else { "拉人建群" };
    member_grid = member_grid.child(
        v_flex()
            .id("chat-info-add-member-tile")
            .w(px(58.0))
            .items_center()
            .gap_1p5()
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                this.start_chat_info_add_members(window, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(44.0))
                    .rounded(px(11.0))
                    .bg(gpui::black().opacity(0.025))
                    .border_1()
                    .border_color(gpui::black().opacity(0.18))
                    .text_color(gpui::rgb(INK_MUTED))
                    .hover(|s| {
                        s.bg(gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.08))
                            .border_color(gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.45))
                            .text_color(gpui::rgb(ACCENT_BLUE))
                    })
                    .child(Icon::new(IconName::Plus)),
            )
            .child(
                div()
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_size(px(10.5))
                    .text_color(gpui::rgb(INK_MUTED))
                    .child(add_caption),
            ),
    );

    body = body.child(
        v_flex()
            .w_full()
            .p_3p5()
            .gap_2p5()
            .rounded(px(13.0))
            .bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.06))
            .shadow_xs()
            .child(member_grid)
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(gpui::rgb(INK_SUBTLE))
                    .child(if is_group {
                        "点击「+」可继续邀请其他已配对设备加入此群聊"
                    } else {
                        "点击「+」添加其他设备，直接发起多端群聊"
                    }),
            ),
    );

    // 4. Card 2: Group name row (editable) for groups, or device details + quick action for DMs.
    if is_group {
        let renaming = props.chat_info_mode == ChatInfoMode::RenamingGroup;
        let mut group_card = v_flex()
            .w_full()
            .rounded(px(13.0))
            .bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.06))
            .shadow_xs()
            .overflow_hidden();

        if renaming {
            group_card = group_card.child(
                v_flex()
                    .w_full()
                    .p_3p5()
                    .gap_2p5()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child("修改群聊名称"),
                    )
                    .child(
                        div()
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(8.0))
                            .bg(gpui::white())
                            .border_1()
                            .border_color(gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.55))
                            .child(Input::new(props.group_name_input).appearance(false)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("chat-info-rename-cancel")
                                    .px_3()
                                    .py_1()
                                    .rounded(px(7.0))
                                    .cursor_pointer()
                                    .bg(gpui::black().opacity(0.05))
                                    .hover(|s| s.bg(gpui::black().opacity(0.09)))
                                    .text_size(px(12.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::rgb(INK_PRIMARY))
                                    .child("取消")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_chat_info_submode(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("chat-info-rename-save")
                                    .px_3()
                                    .py_1()
                                    .rounded(px(7.0))
                                    .cursor_pointer()
                                    .bg(gpui::rgb(ACCENT_BLUE))
                                    .hover(|s| s.opacity(0.92))
                                    .text_size(px(12.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::white())
                                    .child("保存")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_group_rename(window, cx);
                                    })),
                            ),
                    ),
            );
        } else {
            group_card = group_card.child(
                h_flex()
                    .id("chat-info-group-name-row")
                    .w_full()
                    .px_3p5()
                    .py_3()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::black().opacity(0.03)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_group_rename(window, cx);
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child("群聊名称"),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(0.0))
                            .justify_end()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(gpui::rgb(INK_MUTED))
                                    .child(SharedString::from(conv.title.clone())),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(gpui::rgb(INK_SUBTLE))
                                    .child(Icon::new(IconName::Pencil).xsmall()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(gpui::rgb(INK_SUBTLE))
                                    .child(Icon::new(IconName::ChevronRight).xsmall()),
                            ),
                    ),
            );
        }

        body = body.child(group_card);
    } else {
        let device_name = remote_peer
            .map(|p| p.label().to_string())
            .unwrap_or_else(|| conv.title.clone());
        let identity_desc = match remote_peer {
            Some(peer) if peer.trust_tier == TrustTier::Friend => "好友 · 剪贴板隔离",
            _ => "自用设备 · 自动同步剪贴板",
        };
        let status_desc = match remote_peer {
            Some(peer) if peer.is_online => "在线",
            _ => "离线",
        };

        body = body.child(
            v_flex()
                .w_full()
                .rounded(px(13.0))
                .bg(gpui::white())
                .border_1()
                .border_color(gpui::black().opacity(0.06))
                .shadow_xs()
                .overflow_hidden()
                .child(render_info_kv_row("设备名称", &device_name))
                .child(div().mx_3p5().h(px(1.0)).bg(gpui::black().opacity(0.055)))
                .child(render_info_kv_row("设备身份", identity_desc))
                .child(div().mx_3p5().h(px(1.0)).bg(gpui::black().opacity(0.055)))
                .child(render_info_kv_row("连接状态", status_desc))
                .child(div().mx_3p5().h(px(1.0)).bg(gpui::black().opacity(0.055)))
                .child(
                    h_flex()
                        .id("chat-info-start-group-row")
                        .w_full()
                        .px_3p5()
                        .py_3()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.05)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_chat_info_add_members(window, cx);
                        }))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(gpui::rgb(ACCENT_BLUE))
                                .child(Icon::new(IconName::UserPlus).small())
                                .child("添加其他设备发起群聊"),
                        )
                        .child(
                            div()
                                .text_color(gpui::rgb(INK_SUBTLE))
                                .child(Icon::new(IconName::ChevronRight).xsmall()),
                        ),
                ),
        );
    }

    root.child(body).into_any_element()
}

fn render_info_kv_row(label: &str, value: &str) -> AnyElement {
    h_flex()
        .w_full()
        .px_3p5()
        .py_2p5()
        .gap_2()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_color(gpui::rgb(INK_MUTED))
                .child(SharedString::from(label.to_string())),
        )
        .child(
            div()
                .truncate()
                .text_size(px(12.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(value.to_string())),
        )
        .into_any_element()
}

fn render_member_avatar_tile(
    label: &str,
    is_online: bool,
    is_local: bool,
    icon: IconName,
) -> AnyElement {
    let avatar_bg = if is_local {
        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.12)
    } else if is_online {
        gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12)
    } else {
        gpui::black().opacity(0.05)
    };
    let avatar_fg = if is_local {
        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
    } else if is_online {
        gpui::Hsla::from(gpui::rgb(0x1B7F37))
    } else {
        gpui::Hsla::from(gpui::rgb(INK_MUTED))
    };

    v_flex()
        .w(px(58.0))
        .items_center()
        .gap_1p5()
        .child(
            div()
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(px(44.0))
                .rounded(px(11.0))
                .bg(avatar_bg)
                .border_1()
                .border_color(if is_local {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.22)
                } else if is_online {
                    gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.22)
                } else {
                    gpui::black().opacity(0.07)
                })
                .text_color(avatar_fg)
                .child(Icon::new(icon))
                .child(
                    div()
                        .absolute()
                        .right(px(-2.0))
                        .bottom(px(-2.0))
                        .size(px(10.0))
                        .rounded_full()
                        .bg(if is_online {
                            gpui::rgb(ONLINE_GREEN)
                        } else {
                            gpui::rgb(0xC7C7CC)
                        })
                        .border_2()
                        .border_color(gpui::white()),
                ),
        )
        .child(
            div()
                .w_full()
                .text_center()
                .truncate()
                .text_size(px(10.5))
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(if is_local {
                    format!("{label} (我)")
                } else {
                    label.to_string()
                })),
        )
        .into_any_element()
}

fn render_chat_info_add_members(
    conv: &Conversation,
    props: &ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let is_group = conv.kind == ConversationKind::Group;
    let candidates = selectable_peers_for_chat_info(conv, props.snapshot);
    let selected_count = props
        .group_draft_members
        .iter()
        .filter(|id| candidates.iter().any(|peer| &peer.peer_id == *id))
        .count();
    let can_submit = selected_count > 0;
    let total_after = conv.member_peer_ids.len() + 1 + selected_count;

    let mut root = v_flex()
        .size_full()
        .bg(gpui::rgb(CANVAS_BG))
        .overflow_hidden();

    // 1. Top bar.
    root = root.child(
        h_flex()
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2()
            .items_center()
            .bg(gpui::white())
            .border_b_1()
            .border_color(gpui::black().opacity(0.06))
            .child(
                h_flex()
                    .id("chat-info-add-back")
                    .flex_shrink_0()
                    .px_1p5()
                    .py_1()
                    .gap_0p5()
                    .items_center()
                    .rounded(px(7.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.09)))
                    .text_size(px(12.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::rgb(ACCENT_BLUE))
                    .child(Icon::new(IconName::ChevronLeft).small())
                    .child("返回")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_chat_info_submode(cx);
                    })),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(13.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(gpui::rgb(INK_PRIMARY))
                    .child(if is_group {
                        "添加群成员"
                    } else {
                        "发起群聊"
                    }),
            ),
    );

    if let Some(hint) = props.status_hint
        && !hint.trim().is_empty()
    {
        root = root.child(
            div()
                .mx_3()
                .mt_2p5()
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

    let mut body = v_flex()
        .id("chat-info-add-scroll")
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .px_3()
        .py_3()
        .gap_3()
        .overflow_y_scroll()
        .track_scroll(props.chat_info_scroll_handle);

    // 2. When creating a new group from a 1:1 DM, let the user give the group a name.
    if !is_group {
        body = body.child(
            v_flex()
                .w_full()
                .p_3()
                .gap_2()
                .rounded(px(13.0))
                .bg(gpui::white())
                .border_1()
                .border_color(gpui::black().opacity(0.06))
                .shadow_xs()
                .child(
                    h_flex()
                        .w_full()
                        .items_baseline()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(gpui::rgb(INK_PRIMARY))
                                .child("群聊名称"),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(gpui::rgb(INK_SUBTLE))
                                .child("选填，留空将按设备名自动命名"),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded(px(8.0))
                        .bg(gpui::rgb(CANVAS_BG))
                        .border_1()
                        .border_color(gpui::black().opacity(0.10))
                        .child(Input::new(props.group_name_input).appearance(false)),
                ),
        );
    }

    // 3. Candidate device picker card.
    let mut picker_card = v_flex()
        .w_full()
        .rounded(px(13.0))
        .bg(gpui::white())
        .border_1()
        .border_color(gpui::black().opacity(0.06))
        .shadow_xs()
        .overflow_hidden();

    let picker_hint = if is_group {
        format!("选择要加入「{}」的设备", conv.title)
    } else {
        format!("已包含：本机、{} · 选择要添加的其他设备", conv.title)
    };
    picker_card = picker_card.child(
        div()
            .w_full()
            .px_3p5()
            .py_2()
            .bg(gpui::rgb(HEADER_STRIP_BG))
            .border_b_1()
            .border_color(gpui::black().opacity(0.055))
            .text_size(px(11.0))
            .text_color(gpui::rgb(INK_MUTED))
            .child(SharedString::from(picker_hint)),
    );

    if candidates.is_empty() {
        picker_card = picker_card.child(
            v_flex()
                .w_full()
                .px_4()
                .py_6()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(gpui::rgb(INK_PRIMARY))
                        .child(if is_group {
                            "所有已配对设备均已在当前群聊中"
                        } else {
                            "暂无其他已配对设备"
                        }),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(gpui::rgb(INK_SUBTLE))
                        .child("可在「添加好友」标签页先配对更多设备"),
                ),
        );
    } else {
        for (idx, peer) in candidates.iter().enumerate() {
            if idx > 0 {
                picker_card = picker_card.child(
                    div()
                        .ml(px(50.0))
                        .h(px(1.0))
                        .bg(gpui::black().opacity(0.055)),
                );
            }
            let peer_id = peer.peer_id.clone();
            let chosen = props.group_draft_members.iter().any(|m| m == &peer_id);
            let is_friend = peer.trust_tier == TrustTier::Friend;
            let state_text = if peer.is_online { "在线" } else { "离线" };

            picker_card = picker_card.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "chat-info-pick-{}",
                        peer.peer_id
                    )))
                    .w_full()
                    .px_3p5()
                    .py_2p5()
                    .gap_2p5()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::black().opacity(0.03)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_group_draft_member(peer_id.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(20.0))
                            .rounded_full()
                            .border_1()
                            .border_color(if chosen {
                                gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                            } else {
                                gpui::black().opacity(0.22)
                            })
                            .bg(if chosen {
                                gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                            } else {
                                gpui::white()
                            })
                            .text_color(gpui::white())
                            .children(chosen.then(|| Icon::new(IconName::Check).xsmall())),
                    )
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(34.0))
                            .rounded(px(9.0))
                            .bg(if peer.is_online {
                                gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12)
                            } else {
                                gpui::black().opacity(0.05)
                            })
                            .text_color(if peer.is_online {
                                gpui::Hsla::from(gpui::rgb(0x1B7F37))
                            } else {
                                gpui::Hsla::from(gpui::rgb(INK_MUTED))
                            })
                            .child(Icon::new(IconName::Monitor).small())
                            .child(
                                div()
                                    .absolute()
                                    .right(px(-1.5))
                                    .bottom(px(-1.5))
                                    .size(px(9.0))
                                    .rounded_full()
                                    .bg(if peer.is_online {
                                        gpui::rgb(ONLINE_GREEN)
                                    } else {
                                        gpui::rgb(0xC7C7CC)
                                    })
                                    .border_2()
                                    .border_color(gpui::white()),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.0))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(gpui::rgb(INK_PRIMARY))
                                            .child(SharedString::from(peer.label().to_string())),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py(px(1.0))
                                            .rounded(px(5.0))
                                            .bg(if is_friend {
                                                gpui::Hsla::from(gpui::rgb(0xFF9F0A)).opacity(0.14)
                                            } else {
                                                gpui::Hsla::from(gpui::rgb(ONLINE_GREEN))
                                                    .opacity(0.11)
                                            })
                                            .text_size(px(10.0))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(if is_friend {
                                                gpui::Hsla::from(gpui::rgb(0xB25000))
                                            } else {
                                                gpui::Hsla::from(gpui::rgb(0x1B7F37))
                                            })
                                            .child(peer.trust_label()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(gpui::rgb(INK_SUBTLE))
                                    .child(state_text),
                            ),
                    ),
            );
        }
    }

    body = body.child(picker_card);
    root = root.child(body);

    // 4. Bottom sticky action bar.
    let summary_text = if selected_count == 0 {
        "请勾选至少一台设备".to_string()
    } else if is_group {
        format!("将添加 {selected_count} 台设备（共 {total_after} 台）")
    } else {
        format!("已选 {selected_count} 台新设备（共 {total_after} 台设备群聊）")
    };
    let confirm_label = if is_group {
        if selected_count > 0 {
            format!("确认添加 ({selected_count})")
        } else {
            "确认添加".to_string()
        }
    } else {
        "创建群聊".to_string()
    };

    let mut confirm_btn = div()
        .id("chat-info-confirm-add")
        .flex_shrink_0()
        .px_3p5()
        .py_1p5()
        .rounded(px(8.0))
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .bg(if can_submit {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
        } else {
            gpui::black().opacity(0.08)
        })
        .text_color(if can_submit {
            gpui::white()
        } else {
            gpui::Hsla::from(gpui::rgb(INK_SUBTLE))
        })
        .child(SharedString::from(confirm_label));

    if can_submit {
        confirm_btn = confirm_btn
            .cursor_pointer()
            .hover(|s| s.opacity(0.92))
            .on_click(cx.listener(|this, _, window, cx| {
                this.submit_chat_info_add_members(window, cx);
            }));
    }

    root.child(
        h_flex()
            .w_full()
            .px_3p5()
            .py_2p5()
            .gap_2()
            .items_center()
            .justify_between()
            .bg(gpui::white())
            .border_t_1()
            .border_color(gpui::black().opacity(0.07))
            .child(
                div()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(gpui::rgb(INK_MUTED))
                    .child(SharedString::from(summary_text)),
            )
            .child(confirm_btn),
    )
    .into_any_element()
}

fn direct_peer_for_conversation<'a>(
    conv: &Conversation,
    snapshot: &'a DeviceSnapshot,
) -> Option<&'a PairedPeer> {
    if conv.kind != ConversationKind::Direct {
        return None;
    }
    conv.member_peer_ids
        .first()
        .and_then(|id| snapshot.paired.iter().find(|p| &p.peer_id == id))
}

fn render_chat_room(
    conv: &Conversation,
    props: &ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let remote_peer = direct_peer_for_conversation(conv, props.snapshot);

    v_flex()
        .size_full()
        .bg(gpui::white())
        .overflow_hidden()
        .child(render_chat_room_header(
            conv,
            remote_peer,
            props.snapshot,
            props.settings,
            props.file_shares,
            props.kvm_status,
            props.chat_panel,
            cx,
        ))
        .child(render_message_list(
            conv,
            props.messages,
            props.file_shares,
            props.scroll_handle,
            cx,
        ))
        .child(render_wechat_composer(
            conv,
            remote_peer,
            props.settings,
            props.file_shares,
            props.share_port,
            props.kvm_status,
            props.chat_input,
            props.chat_panel,
            props.share_draft_mode,
            props.status_hint,
            cx,
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_chat_room_header(
    conv: &Conversation,
    remote_peer: Option<&PairedPeer>,
    snapshot: &DeviceSnapshot,
    settings: &Settings,
    file_shares: &[FileShare],
    kvm_status: &KvmRuntimeStatus,
    chat_panel: ChatComposerPanel,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let subtitle = match conv.kind {
        ConversationKind::Direct => match remote_peer {
            Some(peer) if peer.trust_tier == TrustTier::Friend => {
                let state = if peer.is_online { "在线" } else { "离线" };
                format!("好友 · {state} · 剪贴板隔离")
            }
            Some(peer) => {
                let state = if peer.is_online { "在线" } else { "离线" };
                format!("自用设备 · {state}")
            }
            None => "1 对 1 对话".to_string(),
        },
        ConversationKind::Group => {
            let total = conv.member_peer_ids.len() + 1;
            let online = conv
                .member_peer_ids
                .iter()
                .filter(|id| {
                    snapshot
                        .paired
                        .iter()
                        .any(|p| &p.peer_id == *id && p.is_online)
                })
                .count();
            format!("群聊 · {total} 台设备（{online} 台在线）")
        }
    };
    let online = is_conversation_online(conv, snapshot);

    let conv_active_shares = file_shares
        .iter()
        .filter(|s| s.conversation_id == conv.id && s.is_active())
        .count();

    let kvm_edge = remote_peer
        .filter(|p| p.trust_tier == TrustTier::SelfDevice && kvm_status.running)
        .and_then(|p| collab::load_kvm_edges(settings).get(&p.peer_id).copied())
        .filter(|&e| e != KvmEdge::Disabled);

    let mut right_actions = h_flex().flex_shrink_0().gap_1p5().items_center();

    if let Some(peer) = remote_peer
        && !peer.is_online
    {
        let conn_id = peer.peer_id.clone();
        right_actions = right_actions.child(
            div()
                .id("chat-header-connect-peer")
                .px_2()
                .py_0p5()
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(gpui::rgb(ACCENT_BLUE))
                .hover(|s| s.opacity(0.9))
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::white())
                .child("连接")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.connect_peer(conn_id.clone(), cx);
                })),
        );
    }

    if let Some(edge) = kvm_edge {
        let selected = chat_panel == ChatComposerPanel::KvmControl;
        right_actions = right_actions.child(
            div()
                .id("chat-header-kvm-pill")
                .px_2()
                .py_0p5()
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if selected {
                    gpui::Hsla::from(gpui::rgb(ONLINE_GREEN))
                } else {
                    gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.14)
                })
                .text_size(px(10.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if selected {
                    gpui::white()
                } else {
                    gpui::Hsla::from(gpui::rgb(0x1B7F37))
                })
                .child(SharedString::from(format!("键鼠 {}", edge.label())))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_chat_panel(ChatComposerPanel::KvmControl, cx);
                })),
        );
    }

    if conv_active_shares > 0 {
        let selected = chat_panel == ChatComposerPanel::FileShare;
        right_actions = right_actions.child(
            div()
                .id("chat-header-share-pill")
                .px_2()
                .py_0p5()
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if selected {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                } else {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.12)
                })
                .text_size(px(10.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if selected {
                    gpui::white()
                } else {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                })
                .child(SharedString::from(format!("共享 {conv_active_shares}")))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_chat_panel(ChatComposerPanel::FileShare, cx);
                })),
        );
    }

    // WeChat-style `···` button on the top right opens `聊天信息` / `群聊信息`.
    right_actions = right_actions.child(
        div()
            .id("chat-header-more-info")
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(28.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .text_color(gpui::rgb(INK_MUTED))
            .hover(|s| {
                s.bg(gpui::black().opacity(0.06))
                    .text_color(gpui::rgb(INK_PRIMARY))
            })
            .child(Icon::new(IconName::Ellipsis).small())
            .on_click(cx.listener(|this, _, _, cx| {
                this.open_chat_info(cx);
            })),
    );

    let is_group = conv.kind == ConversationKind::Group;
    let mini_avatar = div()
        .relative()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(30.0))
        .rounded(px(8.0))
        .bg(if is_group {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.12)
        } else if online {
            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.12)
        } else {
            gpui::black().opacity(0.05)
        })
        .text_color(if is_group {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
        } else if online {
            gpui::Hsla::from(gpui::rgb(0x1B7F37))
        } else {
            gpui::Hsla::from(gpui::rgb(INK_MUTED))
        })
        .child(
            Icon::new(if is_group {
                IconName::Users
            } else {
                IconName::Monitor
            })
            .xsmall(),
        )
        .child(
            div()
                .absolute()
                .right(px(-1.5))
                .bottom(px(-1.5))
                .size(px(9.0))
                .rounded_full()
                .bg(if online {
                    gpui::rgb(ONLINE_GREEN)
                } else {
                    gpui::rgb(0xC7C7CC)
                })
                .border_2()
                .border_color(gpui::white()),
        );

    h_flex()
        .w_full()
        .px_2p5()
        .py_2()
        .gap_2()
        .items_center()
        .justify_between()
        .bg(gpui::white())
        .border_b_1()
        .border_color(gpui::black().opacity(0.06))
        .child(
            h_flex()
                .flex_1()
                .min_w(px(0.0))
                .gap_1p5()
                .items_center()
                .child(
                    h_flex()
                        .id("chat-back-to-list")
                        .flex_shrink_0()
                        .px_1p5()
                        .py_1()
                        .gap_0p5()
                        .items_center()
                        .rounded(px(7.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.09)))
                        .text_size(px(12.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(gpui::rgb(ACCENT_BLUE))
                        .child(Icon::new(IconName::ChevronLeft).small())
                        .child("返回")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.back_to_chat_list(cx);
                        })),
                )
                .child(
                    h_flex()
                        .id("chat-header-info-trigger")
                        .flex_1()
                        .min_w(px(0.0))
                        .px_1p5()
                        .py_0p5()
                        .gap_2()
                        .items_center()
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(gpui::black().opacity(0.045)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_chat_info(cx);
                        }))
                        .child(mini_avatar)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(13.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(gpui::rgb(INK_PRIMARY))
                                        .child(SharedString::from(conv.title.clone())),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(gpui::rgb(INK_SUBTLE))
                                        .child(SharedString::from(subtitle)),
                                ),
                        ),
                ),
        )
        .child(right_actions)
        .into_any_element()
}

fn render_message_list(
    conv: &Conversation,
    messages: &[ChatMessage],
    file_shares: &[FileShare],
    scroll_handle: &ScrollHandle,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut scroller = v_flex()
        .id("chat-message-scroll")
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .px_3p5()
        .py_3p5()
        .gap_2()
        .bg(gpui::rgb(CANVAS_BG))
        .overflow_y_scroll()
        .track_scroll(scroll_handle);

    if messages.is_empty() {
        scroller = scroller.justify_center().items_center().child(
            v_flex()
                .items_center()
                .gap_2()
                .px_5()
                .py_6()
                .rounded(px(14.0))
                .bg(gpui::white().opacity(0.75))
                .border_1()
                .border_color(gpui::black().opacity(0.05))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(36.0))
                        .rounded(px(10.0))
                        .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                        .text_color(gpui::rgb(ACCENT_BLUE))
                        .child(Icon::new(IconName::MessageCircle).small()),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(gpui::rgb(INK_PRIMARY))
                        .child(SharedString::from(format!("开始和「{}」对话", conv.title))),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(gpui::rgb(INK_MUTED))
                        .child("点击下方「+」发图片、传文件、共享目录、屏幕共享或键鼠控制"),
                ),
        );
    } else {
        let is_group = conv.kind == ConversationKind::Group;
        let mut last_cluster_ts: Option<i64> = None;
        for (idx, msg) in messages.iter().enumerate() {
            let show_time_divider = match last_cluster_ts {
                None => true,
                Some(prev) => (msg.created_at - prev).abs() >= TIME_CLUSTER_GAP_MS,
            };
            if show_time_divider {
                let time_label = format_chat_time(msg.created_at);
                if !time_label.is_empty() {
                    scroller = scroller.child(
                        h_flex().w_full().py_1().justify_center().child(
                            div()
                                .px_2p5()
                                .py(px(2.0))
                                .rounded_full()
                                .bg(gpui::black().opacity(0.055))
                                .text_size(px(10.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(gpui::rgb(INK_MUTED))
                                .child(SharedString::from(time_label)),
                        ),
                    );
                }
                last_cluster_ts = Some(msg.created_at);
            }
            let is_last_outgoing = msg.is_outgoing && idx + 1 == messages.len();
            scroller = scroller.child(render_message_bubble(
                msg,
                file_shares,
                is_group,
                is_last_outgoing,
                cx,
            ));
        }
    }

    scroller.into_any_element()
}

fn render_message_bubble(
    msg: &ChatMessage,
    file_shares: &[FileShare],
    show_sender_name: bool,
    show_delivery_meta: bool,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let outgoing = msg.is_outgoing;

    let mut column = v_flex().max_w(px(336.0)).gap_1().items_start();
    if outgoing {
        column = column.items_end();
    }

    if !outgoing && show_sender_name && !msg.sender_name.trim().is_empty() {
        column = column.child(
            div()
                .px_1p5()
                .text_size(px(10.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::rgb(INK_MUTED))
                .child(SharedString::from(msg.sender_name.clone())),
        );
    }

    let bubble = match msg.kind {
        MessageKind::Text => {
            if outgoing {
                div()
                    .px_3p5()
                    .py_2()
                    .rounded(px(16.0))
                    .rounded_br(px(4.0))
                    .bg(gpui::rgb(ACCENT_BLUE))
                    .shadow_xs()
                    .text_size(px(13.0))
                    .text_color(gpui::white())
                    .child(SharedString::from(msg.body.clone()))
                    .into_any_element()
            } else {
                div()
                    .px_3p5()
                    .py_2()
                    .rounded(px(16.0))
                    .rounded_bl(px(4.0))
                    .bg(gpui::white())
                    .border_1()
                    .border_color(gpui::black().opacity(0.06))
                    .shadow_xs()
                    .text_size(px(13.0))
                    .text_color(gpui::rgb(INK_PRIMARY))
                    .child(SharedString::from(msg.body.clone()))
                    .into_any_element()
            }
        }
        MessageKind::Image => render_image_bubble(msg, outgoing, cx),
        MessageKind::FileCopy => render_file_card(msg, outgoing, cx),
        MessageKind::FileShare => {
            let share = msg
                .share_id
                .as_deref()
                .and_then(|sid| file_shares.iter().find(|s| s.id == sid));
            render_share_card(msg, share, outgoing, cx)
        }
    };

    column = column.child(bubble);

    if outgoing && (show_delivery_meta || msg.delivery_state != "delivered") {
        let delivered = msg.delivery_state == "delivered";
        let failed = msg.delivery_state == "failed";
        column = column.child(
            h_flex()
                .px_1()
                .gap_1()
                .items_center()
                .text_size(px(10.0))
                .text_color(if failed {
                    gpui::rgb(UNREAD_RED)
                } else {
                    gpui::rgb(INK_SUBTLE)
                })
                .children(delivered.then(|| Icon::new(IconName::CheckCheck).xsmall()))
                .child(delivery_label(&msg.delivery_state)),
        );
    }

    let mut row = h_flex().w_full();
    if outgoing {
        row = row.justify_end();
    } else {
        row = row.justify_start();
    }
    row.child(column).into_any_element()
}

fn render_image_bubble(
    msg: &ChatMessage,
    outgoing: bool,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let local_path = msg.local_path.as_deref().map(PathBuf::from);
    let exists = local_path.as_ref().is_some_and(|p| p.exists());
    let name = msg.file_name.clone().unwrap_or_else(|| msg.body.clone());
    let size_text = msg
        .file_size
        .map(|s| format_byte_size(s.max(0) as u64))
        .unwrap_or_default();

    let mut card = v_flex()
        .p_1p5()
        .gap_1p5()
        .rounded(px(14.0))
        .shadow_xs()
        .bg(if outgoing {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
        } else {
            gpui::white()
        });
    if !outgoing {
        card = card.border_1().border_color(gpui::black().opacity(0.06));
    }

    if let Some(path) = local_path.clone()
        && exists
    {
        let open_path = path.clone();
        card = card.child(
            div()
                .id(SharedString::from(format!("chat-img-{}", msg.id)))
                .cursor_pointer()
                .rounded(px(8.0))
                .overflow_hidden()
                .child(img(path).max_w(px(220.0)).max_h(px(160.0)).rounded(px(8.0)))
                .on_click(cx.listener(move |_, _, _, _| {
                    open_local_file(&open_path);
                })),
        );
    }

    card = card.child(
        h_flex()
            .px_1()
            .gap_2()
            .items_center()
            .justify_between()
            .text_size(px(11.0))
            .text_color(if outgoing {
                gpui::white().opacity(0.90)
            } else {
                gpui::Hsla::from(gpui::rgb(INK_MUTED))
            })
            .child(
                div()
                    .max_w(px(150.0))
                    .truncate()
                    .child(SharedString::from(name)),
            )
            .child(div().child(SharedString::from(size_text))),
    );

    card.into_any_element()
}

fn render_file_card(
    msg: &ChatMessage,
    outgoing: bool,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let name = msg.file_name.clone().unwrap_or_else(|| msg.body.clone());
    let size_text = msg
        .file_size
        .map(|s| format_byte_size(s.max(0) as u64))
        .unwrap_or_else(|| "未知大小".to_string());
    let state = msg.transfer_state.as_deref().unwrap_or("completed");
    let progress = msg.transfer_progress.clamp(0.0, 1.0);
    let status_text = transfer_status_text(state, progress);
    let in_flight = matches!(state, "sending" | "receiving");

    let mut card = v_flex()
        .w(px(256.0))
        .p_3()
        .gap_2()
        .rounded(px(13.0))
        .shadow_xs()
        .border_1()
        .border_color(if outgoing {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.22)
        } else {
            gpui::black().opacity(0.06)
        })
        .bg(gpui::white());

    card = card.child(
        h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(28.0))
                    .rounded(px(7.0))
                    .bg(gpui::rgb(ACCENT_BLUE).opacity(0.12))
                    .text_color(gpui::rgb(ACCENT_BLUE))
                    .child(Icon::new(IconName::FolderOpen).small()),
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
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(INK_MUTED))
                            .child(SharedString::from(format!("{size_text} · {status_text}"))),
                    ),
            ),
    );

    if in_flight {
        let bar_w = (224.0 * progress as f32).clamp(8.0, 224.0);
        card = card.child(
            div()
                .w(px(224.0))
                .h(px(4.0))
                .rounded(px(2.0))
                .bg(gpui::black().opacity(0.08))
                .overflow_hidden()
                .child(
                    div()
                        .w(px(bar_w))
                        .h_full()
                        .rounded(px(2.0))
                        .bg(gpui::rgb(ACCENT_BLUE)),
                ),
        );
    }

    if let Some(path_str) = &msg.local_path {
        let path = PathBuf::from(path_str);
        if (state == "completed" || outgoing) && path.exists() {
            let open_path = path.clone();
            let reveal_path = path;
            card = card.child(
                h_flex()
                    .gap_1p5()
                    .justify_end()
                    .child(
                        div()
                            .id(SharedString::from(format!("chat-open-{}", msg.id)))
                            .px_2()
                            .py_0p5()
                            .rounded(px(5.0))
                            .bg(gpui::white())
                            .border_1()
                            .border_color(gpui::black().opacity(0.10))
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .cursor_pointer()
                            .hover(|s| s.bg(gpui::black().opacity(0.04)))
                            .child("打开")
                            .on_click(cx.listener(move |_, _, _, _| {
                                open_local_file(&open_path);
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("chat-reveal-{}", msg.id)))
                            .px_2()
                            .py_0p5()
                            .rounded(px(5.0))
                            .bg(gpui::white())
                            .border_1()
                            .border_color(gpui::black().opacity(0.10))
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(INK_MUTED))
                            .cursor_pointer()
                            .hover(|s| {
                                s.bg(gpui::black().opacity(0.04))
                                    .text_color(gpui::rgb(INK_PRIMARY))
                            })
                            .child("定位文件")
                            .on_click(cx.listener(move |_, _, _, _| {
                                reveal_local_file(&reveal_path);
                            })),
                    ),
            );
        }
    }

    card.into_any_element()
}

fn render_share_card(
    msg: &ChatMessage,
    share: Option<&FileShare>,
    outgoing: bool,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let name = share
        .map(|s| s.display_name.clone())
        .or_else(|| msg.file_name.clone())
        .unwrap_or_else(|| msg.body.clone());
    let is_dir = share.is_some_and(|s| s.is_dir);
    let active = share.is_some_and(FileShare::is_active);
    let access_mode = share.map(|s| s.access_mode).unwrap_or_default();
    let size_text = if is_dir {
        "文件夹".to_string()
    } else {
        let bytes = share
            .map(|s| s.size_bytes)
            .or_else(|| msg.file_size.map(|v| v.max(0) as u64))
            .unwrap_or(0);
        format_byte_size(bytes)
    };

    let (badge_text, badge_bg, badge_fg): (&str, gpui::Hsla, gpui::Hsla) = if !active {
        (
            "已停止共享",
            gpui::black().opacity(0.06),
            gpui::Hsla::from(gpui::rgb(INK_SUBTLE)),
        )
    } else if access_mode.is_read_write() {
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

    let mut card = v_flex()
        .w(px(274.0))
        .p_3()
        .gap_2()
        .rounded(px(13.0))
        .shadow_xs()
        .border_1()
        .border_color(if !active {
            gpui::black().opacity(0.06)
        } else if outgoing {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.24)
        } else {
            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.24)
        })
        .bg(if !active {
            gpui::white().opacity(0.80)
        } else {
            gpui::white()
        });

    card = card.child(
        h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(28.0))
                    .rounded(px(7.0))
                    .bg(if active {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.12)
                    } else {
                        gpui::black().opacity(0.05)
                    })
                    .text_color(if active {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                    } else {
                        gpui::Hsla::from(gpui::rgb(INK_SUBTLE))
                    })
                    .child(Icon::new(IconName::FolderSync).small()),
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
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(gpui::rgb(INK_MUTED))
                            .child(SharedString::from(format!(
                                "{size_text} · HTTP/WebDAV 免下载"
                            ))),
                    ),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(5.0))
                    .bg(badge_bg)
                    .text_size(px(10.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(badge_fg)
                    .child(badge_text),
            ),
    );

    if let Some(share) = share
        && active
    {
        let mut actions = h_flex().gap_1p5().justify_end().flex_wrap();
        if share.is_local {
            let toggle_id = share.id.clone();
            let toggle_label = if access_mode.is_read_write() {
                "切为只读"
            } else {
                "允许读写"
            };
            let revoke_id = share.id.clone();
            if let Some(root) = share.root_path.as_deref() {
                let reveal_path = PathBuf::from(root);
                actions = actions.child(share_action_chip(
                    format!("chat-share-reveal-{}", msg.id),
                    "定位",
                    false,
                    cx.listener(move |_, _, _, _| {
                        reveal_local_file(&reveal_path);
                    }),
                ));
            }
            actions = actions.child(share_action_chip(
                format!("chat-share-mode-{}", msg.id),
                toggle_label,
                false,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_file_share_access_mode(toggle_id.clone(), cx);
                }),
            ));
            actions = actions.child(share_action_chip(
                format!("chat-share-revoke-{}", msg.id),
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
                    .child(share_action_chip(
                        format!("chat-share-mount-{}", msg.id),
                        "原生挂载",
                        true,
                        cx.listener(move |_, _, _, _| {
                            mount_webdav_url(&mount_url);
                        }),
                    ))
                    .child(share_action_chip(
                        format!("chat-share-browse-{}", msg.id),
                        "浏览器",
                        false,
                        cx.listener(move |_, _, _, _| {
                            open_remote_url(&open_url);
                        }),
                    ));
            } else {
                actions = actions.child(share_action_chip(
                    format!("chat-share-open-{}", msg.id),
                    "直接打开",
                    true,
                    cx.listener(move |_, _, _, _| {
                        open_remote_url(&open_url);
                    }),
                ));
            }
            actions = actions.child(share_action_chip(
                format!("chat-share-copy-{}", msg.id),
                "复制链接",
                false,
                cx.listener(move |this, _, _, cx| {
                    this.copy_share_url(copy_url.clone(), cx);
                }),
            ));
        }
        card = card.child(actions);
    }

    card.into_any_element()
}

fn share_action_chip(
    id: String,
    label: &'static str,
    primary: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let mut chip = div()
        .id(SharedString::from(id))
        .px_2p5()
        .py_1()
        .rounded(px(7.0))
        .text_size(px(11.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .cursor_pointer()
        .child(label)
        .on_click(on_click);

    chip = if primary {
        chip.bg(gpui::rgb(ACCENT_BLUE))
            .text_color(gpui::white())
            .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.88)))
    } else {
        chip.bg(gpui::white())
            .border_1()
            .border_color(gpui::black().opacity(0.09))
            .text_color(gpui::rgb(INK_PRIMARY))
            .hover(|s| s.bg(gpui::black().opacity(0.04)))
    };
    chip.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_wechat_composer(
    conv: &Conversation,
    remote_peer: Option<&PairedPeer>,
    settings: &Settings,
    file_shares: &[FileShare],
    share_port: Option<u16>,
    kvm_status: &KvmRuntimeStatus,
    chat_input: &Entity<InputState>,
    chat_panel: ChatComposerPanel,
    share_draft_mode: ShareAccessMode,
    status_hint: Option<&str>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut wrap = v_flex()
        .w_full()
        .bg(gpui::white())
        .border_t_1()
        .border_color(gpui::black().opacity(0.07));

    if let Some(hint) = status_hint
        && !hint.is_empty()
    {
        wrap = wrap.child(
            div()
                .w_full()
                .px_3p5()
                .py_1p5()
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.065))
                .border_b_1()
                .border_color(gpui::black().opacity(0.05))
                .text_size(px(11.0))
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(hint.to_string())),
        );
    }

    // 1. Refined macOS/WeChat pill composer bar: [ Pill Input ] [ (+) ] [ 发送 ]
    let plus_active = chat_panel != ChatComposerPanel::None;
    wrap = wrap.child(
        h_flex()
            .w_full()
            .px_3()
            .py_2p5()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .px_3p5()
                    .py_1()
                    .rounded(px(18.0))
                    .bg(gpui::rgb(CANVAS_BG))
                    .border_1()
                    .border_color(gpui::black().opacity(0.07))
                    .child(Input::new(chat_input).appearance(false)),
            )
            .child(
                div()
                    .id("chat-plus-drawer-btn")
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .size(px(32.0))
                    .rounded_full()
                    .bg(if plus_active {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                    } else {
                        gpui::rgb(CANVAS_BG).into()
                    })
                    .border_1()
                    .border_color(if plus_active {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                    } else {
                        gpui::black().opacity(0.08)
                    })
                    .text_color(if plus_active {
                        gpui::white()
                    } else {
                        gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
                    })
                    .cursor_pointer()
                    .hover(|s| {
                        if plus_active {
                            s.opacity(0.90)
                        } else {
                            s.bg(gpui::black().opacity(0.07))
                        }
                    })
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(
                            "更多功能：发图片、发文件、文件共享、屏幕共享、键鼠控制",
                        )
                        .build(window, cx)
                    })
                    .child(
                        Icon::new(if plus_active {
                            IconName::X
                        } else {
                            IconName::Plus
                        })
                        .small(),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_chat_more_panel(cx);
                    })),
            )
            .child(
                h_flex()
                    .id("chat-send-btn")
                    .flex_shrink_0()
                    .h(px(32.0))
                    .px_3p5()
                    .gap_1()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(gpui::rgb(ACCENT_BLUE))
                    .shadow_xs()
                    .text_size(px(12.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::white())
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::rgb(ACCENT_BLUE).opacity(0.88)))
                    .child("发送")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.send_current_chat_text(window, cx);
                    })),
            ),
    );

    // 2. WeChat-style bottom expandable panel.
    match chat_panel {
        ChatComposerPanel::None => {}
        ChatComposerPanel::MoreGrid => {
            wrap = wrap.child(render_wechat_more_grid(
                conv,
                remote_peer,
                file_shares,
                kvm_status,
                cx,
            ));
        }
        ChatComposerPanel::FileShare => {
            wrap = wrap.child(render_inline_file_share_panel(
                conv,
                file_shares,
                share_port,
                share_draft_mode,
                cx,
            ));
        }
        ChatComposerPanel::KvmControl => {
            wrap = wrap.child(render_inline_kvm_panel(
                remote_peer,
                settings,
                kvm_status,
                cx,
            ));
        }
    }

    wrap.into_any_element()
}

fn render_wechat_more_grid(
    conv: &Conversation,
    remote_peer: Option<&PairedPeer>,
    file_shares: &[FileShare],
    kvm_status: &KvmRuntimeStatus,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let is_self_device = remote_peer.is_some_and(|p| p.trust_tier == TrustTier::SelfDevice);
    let peer_online = remote_peer.is_some_and(|p| p.is_online);
    let active_shares = file_shares
        .iter()
        .filter(|s| s.conversation_id == conv.id && s.is_active())
        .count();

    let screen_peer_id = remote_peer.map(|p| p.peer_id.clone());
    let share_label = if active_shares > 0 {
        format!("共享({active_shares})")
    } else {
        "文件共享".to_string()
    };
    let kvm_label = if kvm_status.running && is_self_device {
        "键鼠·运行".to_string()
    } else {
        "键鼠控制".to_string()
    };

    h_flex()
        .w_full()
        .px_3p5()
        .py_3p5()
        .gap_2()
        .bg(gpui::rgb(CANVAS_BG))
        .border_t_1()
        .border_color(gpui::black().opacity(0.06))
        .child(wechat_action_tile(
            "wechat-act-image",
            IconName::Image,
            TILE_EMERALD,
            "发图片".to_string(),
            true,
            false,
            "选择图片直接发送预览",
            cx.listener(|this, _, window, cx| {
                this.pick_and_send_chat_images(window, cx);
            }),
        ))
        .child(wechat_action_tile(
            "wechat-act-file",
            IconName::FileText,
            TILE_AMBER,
            "发文件".to_string(),
            true,
            false,
            "P2P 点对点发送文件副本",
            cx.listener(|this, _, window, cx| {
                this.pick_and_send_chat_files(window, cx);
            }),
        ))
        .child(wechat_action_tile(
            "wechat-act-share",
            IconName::FolderSync,
            ACCENT_BLUE,
            share_label,
            true,
            active_shares > 0,
            "HTTP / WebDAV 零拷贝共享文件与文件夹",
            cx.listener(|this, _, _, cx| {
                this.open_chat_panel(ChatComposerPanel::FileShare, cx);
            }),
        ))
        .child(wechat_action_tile(
            "wechat-act-screen",
            IconName::Cast,
            TILE_INDIGO,
            "屏幕共享".to_string(),
            is_self_device && peer_online,
            false,
            if !is_self_device {
                "出于隐私隔离，仅「自用设备」支持屏幕共享"
            } else if !peer_online {
                "设备当前离线，请先点击顶部「连接」"
            } else {
                "内置 P2P 免中转直连远程屏幕"
            },
            cx.listener(move |this, _, _, cx| {
                if let Some(pid) = screen_peer_id.clone() {
                    this.connect_peer_screen(pid, cx);
                } else {
                    this.set_chat_hint("屏幕共享仅支持 1 对 1「自用设备」会话".to_string(), cx);
                }
            }),
        ))
        .child(wechat_action_tile(
            "wechat-act-kvm",
            IconName::Keyboard,
            TILE_TEAL,
            kvm_label,
            is_self_device,
            kvm_status.running && is_self_device,
            if is_self_device {
                "内置 P2P 跨屏键鼠协同（Ctrl+Alt+Esc 释放）"
            } else {
                "出于隐私隔离，仅「自用设备」支持键鼠控制"
            },
            cx.listener(move |this, _, _, cx| {
                if is_self_device {
                    this.open_chat_panel(ChatComposerPanel::KvmControl, cx);
                } else {
                    this.set_chat_hint("键鼠控制仅支持 1 对 1「自用设备」会话".to_string(), cx);
                }
            }),
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn wechat_action_tile(
    id: &'static str,
    icon: IconName,
    accent: u32,
    label: String,
    enabled: bool,
    highlighted: bool,
    tooltip: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let icon_bg = if highlighted {
        gpui::Hsla::from(gpui::rgb(accent)).opacity(0.14)
    } else if enabled {
        gpui::white()
    } else {
        gpui::white().opacity(0.65)
    };
    let icon_fg = if enabled || highlighted {
        gpui::Hsla::from(gpui::rgb(accent))
    } else {
        gpui::Hsla::from(gpui::rgb(INK_SUBTLE)).opacity(0.55)
    };

    let mut tile_box = div()
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .size(px(48.0))
        .rounded(px(14.0))
        .bg(icon_bg)
        .border_1()
        .border_color(if highlighted {
            gpui::Hsla::from(gpui::rgb(accent)).opacity(0.35)
        } else {
            gpui::black().opacity(0.06)
        })
        .shadow_xs()
        .text_color(icon_fg)
        .hover(|s| {
            if enabled {
                s.bg(gpui::Hsla::from(gpui::rgb(accent)).opacity(0.10))
                    .border_color(gpui::Hsla::from(gpui::rgb(accent)).opacity(0.30))
            } else {
                s
            }
        })
        .child(Icon::new(icon));

    if highlighted {
        tile_box = tile_box.child(
            div()
                .absolute()
                .top(px(5.0))
                .right(px(5.0))
                .size(px(7.0))
                .rounded_full()
                .bg(gpui::rgb(ONLINE_GREEN)),
        );
    }

    v_flex()
        .id(id)
        .flex_1()
        .min_w(px(0.0))
        .gap_1p5()
        .items_center()
        .cursor_pointer()
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(tooltip).build(window, cx)
        })
        .child(tile_box)
        .child(
            div()
                .truncate()
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if enabled {
                    gpui::rgb(INK_PRIMARY)
                } else {
                    gpui::rgb(INK_SUBTLE)
                })
                .child(SharedString::from(label)),
        )
        .on_click(on_click)
        .into_any_element()
}

fn render_inline_file_share_panel(
    conv: &Conversation,
    file_shares: &[FileShare],
    share_port: Option<u16>,
    share_draft_mode: ShareAccessMode,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let is_rw = share_draft_mode.is_read_write();
    let conv_shares: Vec<&FileShare> = file_shares
        .iter()
        .filter(|s| s.conversation_id == conv.id && s.is_active())
        .collect();
    let port_label = share_port
        .map(|p| format!("HTTP/WebDAV :{p}"))
        .unwrap_or_else(|| "HTTP/WebDAV".to_string());

    let mut card = v_flex()
        .w_full()
        .p_3()
        .gap_2p5()
        .rounded(px(13.0))
        .bg(gpui::white())
        .border_1()
        .border_color(gpui::black().opacity(0.06))
        .shadow_xs()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(22.0))
                                .rounded(px(6.0))
                                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.12))
                                .text_color(gpui::rgb(ACCENT_BLUE))
                                .child(Icon::new(IconName::FolderSync).xsmall()),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(gpui::rgb(INK_PRIMARY))
                                .child("文件共享"),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(gpui::rgb(INK_SUBTLE))
                                .child(SharedString::from(port_label)),
                        ),
                )
                .child(share_action_chip(
                    "chat-share-panel-back".to_string(),
                    "‹ 返回",
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.open_chat_panel(ChatComposerPanel::MoreGrid, cx);
                    }),
                )),
        )
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .p(px(2.5))
                        .gap(px(2.0))
                        .rounded(px(8.0))
                        .bg(gpui::rgb(TRACK_BG))
                        .child(
                            div()
                                .id("share-mode-ro")
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .text_size(px(11.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .bg(if !is_rw {
                                    gpui::white()
                                } else {
                                    gpui::transparent_black()
                                })
                                .text_color(if !is_rw {
                                    gpui::rgb(0x1B7F37)
                                } else {
                                    gpui::rgb(INK_MUTED)
                                })
                                .child("只读")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_share_draft_mode(ShareAccessMode::ReadOnly, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("share-mode-rw")
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .text_size(px(11.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .bg(if is_rw {
                                    gpui::white()
                                } else {
                                    gpui::transparent_black()
                                })
                                .text_color(if is_rw {
                                    gpui::rgb(WARN_AMBER)
                                } else {
                                    gpui::rgb(INK_MUTED)
                                })
                                .child("可读写")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_share_draft_mode(ShareAccessMode::ReadWrite, cx);
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(share_action_chip(
                            "share-pick-file-btn".to_string(),
                            "共享文件",
                            true,
                            cx.listener(|this, _, window, cx| {
                                this.pick_and_share_path(false, window, cx);
                            }),
                        ))
                        .child(share_action_chip(
                            "share-pick-dir-btn".to_string(),
                            "共享文件夹",
                            false,
                            cx.listener(|this, _, window, cx| {
                                this.pick_and_share_path(true, window, cx);
                            }),
                        )),
                ),
        )
        .children(is_rw.then(|| {
            div()
                .text_size(px(10.5))
                .text_color(gpui::rgb(WARN_AMBER))
                .child("可读写模式允许对端通过 WebDAV 直接修改目录内文件，可随时一键停止共享。")
        }));

    if !conv_shares.is_empty() {
        let mut list = v_flex()
            .w_full()
            .gap_1()
            .pt_1()
            .border_t_1()
            .border_color(gpui::black().opacity(0.06))
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::rgb(INK_SUBTLE))
                    .child(SharedString::from(format!(
                        "当前生效中的共享（{}）",
                        conv_shares.len()
                    ))),
            );
        for share in conv_shares.into_iter().take(4) {
            let role = if share.is_local { "本机" } else { "对端" };
            let mode = if share.access_mode.is_read_write() {
                "可读写"
            } else {
                "只读"
            };
            let title = format!("{} · {role} · {mode}", share.display_name);
            let mut row_actions = h_flex().flex_shrink_0().gap_1();
            if share.is_local {
                let toggle_id = share.id.clone();
                let revoke_id = share.id.clone();
                row_actions = row_actions
                    .child(share_action_chip(
                        format!("inline-share-mode-{}", share.id),
                        if share.access_mode.is_read_write() {
                            "切只读"
                        } else {
                            "切读写"
                        },
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_file_share_access_mode(toggle_id.clone(), cx);
                        }),
                    ))
                    .child(share_action_chip(
                        format!("inline-share-stop-{}", share.id),
                        "停止",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.revoke_file_share(revoke_id.clone(), cx);
                        }),
                    ));
            } else if let Some(url) = share.primary_url() {
                let open_url = url.to_string();
                let copy_url = url.to_string();
                if share.is_dir {
                    row_actions = row_actions.child(share_action_chip(
                        format!("inline-share-mount-{}", share.id),
                        "挂载",
                        true,
                        cx.listener(move |_, _, _, _| {
                            mount_webdav_url(&open_url);
                        }),
                    ));
                } else {
                    row_actions = row_actions.child(share_action_chip(
                        format!("inline-share-open-{}", share.id),
                        "打开",
                        true,
                        cx.listener(move |_, _, _, _| {
                            open_remote_url(&open_url);
                        }),
                    ));
                }
                row_actions = row_actions.child(share_action_chip(
                    format!("inline-share-copy-{}", share.id),
                    "复制",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.copy_share_url(copy_url.clone(), cx);
                    }),
                ));
            }
            list = list.child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(6.0))
                    .bg(gpui::white())
                    .border_1()
                    .border_color(gpui::black().opacity(0.06))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child(SharedString::from(title)),
                    )
                    .child(row_actions),
            );
        }
        card = card.child(list);
    }

    div()
        .w_full()
        .px_3()
        .py_2p5()
        .bg(gpui::rgb(CANVAS_BG))
        .border_t_1()
        .border_color(gpui::black().opacity(0.06))
        .child(card)
        .into_any_element()
}

fn render_inline_kvm_panel(
    remote_peer: Option<&PairedPeer>,
    settings: &Settings,
    kvm_status: &KvmRuntimeStatus,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let port = collab::load_kvm_port(settings);
    let edges = collab::load_kvm_edges(settings);

    let (status_label, status_bg, status_fg) = if kvm_status.running {
        (
            format!("运行中 :{port}"),
            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.14),
            gpui::Hsla::from(gpui::rgb(0x1B7F37)),
        )
    } else {
        (
            format!("已就绪 :{port}"),
            gpui::black().opacity(0.05),
            gpui::Hsla::from(gpui::rgb(INK_MUTED)),
        )
    };

    let mut card = v_flex()
        .w_full()
        .p_3()
        .gap_2p5()
        .rounded(px(13.0))
        .bg(gpui::white())
        .border_1()
        .border_color(gpui::black().opacity(0.06))
        .shadow_xs()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(22.0))
                                .rounded(px(6.0))
                                .bg(gpui::rgb(TILE_TEAL).opacity(0.13))
                                .text_color(gpui::rgb(TILE_TEAL))
                                .child(Icon::new(IconName::Keyboard).xsmall()),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(gpui::rgb(INK_PRIMARY))
                                .child("键鼠控制"),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py(px(1.5))
                                .rounded_full()
                                .bg(status_bg)
                                .text_size(px(10.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(status_fg)
                                .child(SharedString::from(status_label)),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(share_action_chip(
                            "collab-kvm-toggle".to_string(),
                            if kvm_status.running {
                                "停止"
                            } else {
                                "启动"
                            },
                            !kvm_status.running,
                            cx.listener(|this, _, _, cx| {
                                this.toggle_kvm(cx);
                            }),
                        ))
                        .child(share_action_chip(
                            "chat-kvm-panel-back".to_string(),
                            "‹ 返回",
                            false,
                            cx.listener(|this, _, _, cx| {
                                this.open_chat_panel(ChatComposerPanel::MoreGrid, cx);
                            }),
                        )),
                ),
        );

    if let Some(err) = &kvm_status.last_error {
        let mut warn_row = h_flex()
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2()
            .items_center()
            .justify_between()
            .rounded(px(8.0))
            .bg(gpui::rgb(WARN_AMBER).opacity(0.08))
            .border_1()
            .border_color(gpui::Hsla::from(gpui::rgb(WARN_AMBER)).opacity(0.22))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(px(10.5))
                    .text_color(gpui::rgb(WARN_AMBER))
                    .child(SharedString::from(err.clone())),
            );
        if cfg!(target_os = "macos") && !crate::clipboard::paste_permission() {
            warn_row = warn_row.child(share_action_chip(
                "collab-kvm-open-accessibility".to_string(),
                "前往授权",
                true,
                |_, _, _| {
                    let _ = crate::clipboard::open_paste_permission_settings();
                },
            ));
        }
        card = card.child(warn_row);
    }

    if let Some(peer) = remote_peer
        && peer.trust_tier == TrustTier::SelfDevice
    {
        let current_edge = edges.get(&peer.peer_id).copied().unwrap_or_default();
        let host =
            crate::sync_runtime::peer_lan_host(&peer.peer_id).or_else(|| peer.preferred_host());
        let subtitle = match host {
            Some(ip) => format!("屏幕方位（{ip}）"),
            None => "屏幕方位（等待局域网地址）".to_string(),
        };

        let mut edge_track = h_flex()
            .w_full()
            .p(px(2.5))
            .gap(px(2.0))
            .rounded(px(8.5))
            .bg(gpui::rgb(TRACK_BG));
        for edge in KvmEdge::ALL {
            let selected = edge == current_edge;
            let peer_id = peer.peer_id.clone();
            let mut seg = h_flex()
                .id(SharedString::from(format!(
                    "kvm-edge-{}-{:?}",
                    peer.peer_id, edge
                )))
                .flex_1()
                .py_1()
                .items_center()
                .justify_center()
                .rounded(px(6.5))
                .cursor_pointer()
                .text_size(px(11.0))
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .child(edge.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_kvm_peer_edge(peer_id.clone(), edge, cx);
                }));
            seg = if selected {
                seg.bg(gpui::white())
                    .text_color(gpui::rgb(ACCENT_BLUE))
                    .shadow_xs()
            } else {
                seg.text_color(gpui::rgb(INK_MUTED)).hover(|s| {
                    s.bg(gpui::white().opacity(0.55))
                        .text_color(gpui::rgb(INK_PRIMARY))
                })
            };
            edge_track = edge_track.child(seg);
        }

        card = card.child(
            v_flex()
                .w_full()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(gpui::rgb(INK_MUTED))
                        .child(SharedString::from(subtitle)),
                )
                .child(edge_track),
        );
    }

    card = card.child(
        div()
            .text_size(px(10.5))
            .text_color(gpui::rgb(INK_SUBTLE))
            .child("鼠标滑过对应屏幕边缘即可跨屏控制 · Ctrl+Alt+Esc 随时释放"),
    );

    div()
        .w_full()
        .px_3()
        .py_2p5()
        .bg(gpui::rgb(CANVAS_BG))
        .border_t_1()
        .border_color(gpui::black().opacity(0.06))
        .child(card)
        .into_any_element()
}

fn render_empty_chat_state(cx: &mut gpui::Context<HistoryPanel>) -> AnyElement {
    v_flex()
        .flex_1()
        .w_full()
        .px_6()
        .py_6()
        .gap_3()
        .items_center()
        .justify_center()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(44.0))
                .rounded(px(12.0))
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                .text_color(gpui::rgb(ACCENT_BLUE))
                .child(Icon::new(IconName::MessageSquare).small()),
        )
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::rgb(INK_PRIMARY))
                .child("还没有添加好友设备"),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(gpui::rgb(INK_MUTED))
                .child("先在「添加好友」页配对设备后，点击好友即可发消息、传图片、共享文件、控屏与键鼠协同。"),
        )
        .child(
            div()
                .id("chat-empty-goto-devices")
                .mt_1()
                .px_3p5()
                .py_1p5()
                .rounded(px(8.0))
                .bg(gpui::rgb(ACCENT_BLUE))
                .text_size(px(12.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::white())
                .cursor_pointer()
                .child("去添加好友")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_active_tab(PanelTab::Devices, window, cx);
                })),
        )
        .into_any_element()
}

fn is_conversation_online(conv: &Conversation, snapshot: &DeviceSnapshot) -> bool {
    conv.member_peer_ids.iter().any(|id| {
        snapshot
            .paired
            .iter()
            .any(|p| &p.peer_id == id && p.is_online)
    })
}

/// Returns true if `path` has a common raster image extension suitable for inline preview.
pub(crate) fn is_inline_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
    )
}

fn format_chat_time(epoch_ms: i64) -> String {
    Local
        .timestamp_millis_opt(epoch_ms)
        .single()
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_default()
}

fn delivery_label(state: &str) -> &'static str {
    match state {
        "delivered" => "已送达",
        "sent" => "已发送",
        "failed" => "发送失败",
        _ => "待连接",
    }
}

fn transfer_status_text(state: &str, progress: f64) -> String {
    let pct = (progress.clamp(0.0, 1.0) * 100.0).round() as u32;
    match state {
        "sending" => format!("发送中 {pct}%"),
        "receiving" => format!("接收中 {pct}%"),
        "completed" => "已完成".to_string(),
        "failed" => "传输失败".to_string(),
        _ => "等待发送".to_string(),
    }
}

fn open_local_file(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .spawn();
    }
}

pub(crate) fn reveal_local_file(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(parent) = path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
}

/// Opens a shared HTTP URL in the OS default browser / media player (zero download).
pub(crate) fn open_remote_url(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

/// Triggers native OS WebDAV mounting (Finder `mount volume` on macOS, GVFS `gio mount` on Linux, Explorer on Windows).
pub(crate) fn mount_webdav_url(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let escaped = url.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!("mount volume \"{escaped}\"");
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let dav_url = http_to_dav_url(url);
        let _ = std::process::Command::new("sh")
            .arg("-c")
            .arg("gio mount \"$1\" && xdg-open \"$1\"")
            .arg("_")
            .arg(dav_url)
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(url).spawn();
    }
}

/// Converts an `http://` or `https://` WebDAV URL to `dav://` or `davs://` for Linux GVFS.
#[allow(dead_code)]
pub(crate) fn http_to_dav_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("https://") {
        format!("davs://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("dav://{rest}")
    } else {
        url.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_inline_image_extensions_case_insensitively() {
        assert!(is_inline_image_path(Path::new("/tmp/photo.PNG")));
        assert!(is_inline_image_path(Path::new("/tmp/shot.jpeg")));
        assert!(is_inline_image_path(Path::new("/tmp/anim.webp")));
        assert!(!is_inline_image_path(Path::new("/tmp/movie.mp4")));
        assert!(!is_inline_image_path(Path::new("/tmp/archive.tar.gz")));
    }

    #[test]
    fn formats_delivery_and_transfer_labels() {
        assert_eq!(delivery_label("delivered"), "已送达");
        assert_eq!(delivery_label("sent"), "已发送");
        assert_eq!(delivery_label("pending"), "待连接");
        assert_eq!(transfer_status_text("receiving", 0.642), "接收中 64%");
        assert_eq!(transfer_status_text("completed", 1.0), "已完成");
    }

    #[test]
    fn converts_http_urls_to_dav_scheme_for_gvfs() {
        assert_eq!(
            http_to_dav_url("http://192.168.1.10:39001/s/id/tok/"),
            "dav://192.168.1.10:39001/s/id/tok/"
        );
        assert_eq!(
            http_to_dav_url("https://host/s/id/tok/"),
            "davs://host/s/id/tok/"
        );
    }

    #[test]
    fn contact_list_includes_all_paired_devices_and_groups_in_activity_order() {
        let paired = vec![
            PairedPeer {
                peer_id: "peer-a".into(),
                display_name: "LinuxDesktop".into(),
                is_online: true,
                trust_tier: TrustTier::SelfDevice,
                addresses: vec!["/ip4/192.168.1.10/tcp/31774".into()],
                last_good_addr: None,
                auto_connect: true,
            },
            PairedPeer {
                peer_id: "peer-b".into(),
                display_name: "FriendLaptop".into(),
                is_online: false,
                trust_tier: TrustTier::Friend,
                addresses: vec![],
                last_good_addr: None,
                auto_connect: true,
            },
        ];
        let snap = DeviceSnapshot::from_parts(
            paired,
            Vec::new(),
            Vec::new(),
            crate::sync_runtime::SyncStatus::default(),
        );
        let conversations = vec![
            Conversation {
                id: "dm:local:peer-b".into(),
                kind: ConversationKind::Direct,
                title: "FriendLaptop".into(),
                member_peer_ids: vec!["peer-b".into()],
                created_at: 1000,
                updated_at: 5000,
                unread_count: 2,
                last_message_preview: "hello from friend".into(),
            },
            Conversation {
                id: "grp:team".into(),
                kind: ConversationKind::Group,
                title: "Design Group".into(),
                member_peer_ids: vec!["peer-a".into(), "peer-b".into()],
                created_at: 1000,
                updated_at: 3000,
                unread_count: 0,
                last_message_preview: "group ping".into(),
            },
        ];
        let settings = Settings::default();
        let kvm_status = KvmRuntimeStatus::default();

        let rows = build_contact_rows(&snap, &conversations, &[], &settings, &kvm_status);
        assert_eq!(rows.len(), 3);
        // Most recent activity first (peer-b @ 5000), then group @ 3000, then new paired peer-a @ 0.
        assert_eq!(rows[0].title, "FriendLaptop");
        assert_eq!(rows[0].unread_count, 2);
        assert_eq!(rows[0].preview, "hello from friend");
        assert_eq!(rows[1].title, "Design Group");
        assert_eq!(rows[1].kind, ConversationKind::Group);
        assert_eq!(rows[2].title, "LinuxDesktop");
        assert!(rows[2].is_online);
    }

    #[test]
    fn default_group_title_uses_member_names_like_wechat() {
        assert_eq!(
            default_group_title("MacBook", &["Omarchy".into(), "iPhone".into()]),
            "MacBook、Omarchy、iPhone"
        );
        assert_eq!(
            default_group_title(
                "MacBook",
                &["Omarchy".into(), "iPhone".into(), "iPad".into()],
            ),
            "MacBook、Omarchy 等 4 台设备"
        );
        assert_eq!(default_group_title("", &[]), "多端群聊 (1)");
    }

    #[test]
    fn selectable_peers_excludes_current_conversation_members() {
        let paired = vec![
            PairedPeer {
                peer_id: "peer-a".into(),
                display_name: "Omarchy".into(),
                is_online: true,
                trust_tier: TrustTier::SelfDevice,
                addresses: vec![],
                last_good_addr: None,
                auto_connect: true,
            },
            PairedPeer {
                peer_id: "peer-b".into(),
                display_name: "iPhone".into(),
                is_online: true,
                trust_tier: TrustTier::SelfDevice,
                addresses: vec![],
                last_good_addr: None,
                auto_connect: true,
            },
            PairedPeer {
                peer_id: "peer-c".into(),
                display_name: "FriendPC".into(),
                is_online: false,
                trust_tier: TrustTier::Friend,
                addresses: vec![],
                last_good_addr: None,
                auto_connect: true,
            },
        ];
        let snap = DeviceSnapshot::from_parts(
            paired,
            Vec::new(),
            Vec::new(),
            crate::sync_runtime::SyncStatus::default(),
        );
        let dm = Conversation {
            id: "dm:local:peer-a".into(),
            kind: ConversationKind::Direct,
            title: "Omarchy".into(),
            member_peer_ids: vec!["peer-a".into()],
            created_at: 1000,
            updated_at: 1000,
            unread_count: 0,
            last_message_preview: String::new(),
        };
        let candidates: Vec<&str> = selectable_peers_for_chat_info(&dm, &snap)
            .into_iter()
            .map(|p| p.peer_id.as_str())
            .collect();
        assert_eq!(candidates, vec!["peer-b", "peer-c"]);
    }
}
