//! Multi-device chat & chunked file-copy tab (`对话`).
//!
//! Renders direct 1:1 threads, multi-device groups (`+ 拉群`), inline image
//! previews, and P2P file-copy cards with live transfer progress and local
//! open/reveal actions.

use std::path::{Path, PathBuf};

use chrono::{Local, TimeZone};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, Sizable};
use manis_pocket_core::chat::{
    ChatMessage, Conversation, ConversationKind, FileShare, MessageKind, ShareAccessMode,
    TrustTier, format_byte_size,
};

use crate::gpui::{
    self, AnyElement, Entity, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div, img, px,
};
use crate::panel::HistoryPanel;
use crate::panel::tabs::{
    ACCENT_BLUE, DeviceSnapshot, HEADER_STRIP_BG, INK_MUTED, INK_PRIMARY, INK_SUBTLE, ONLINE_GREEN,
    PanelTab,
};
use crate::{h_flex, v_flex};

const WARN_AMBER: u32 = 0xD97706;

/// View model passed into [`render_chat_tab`] from `HistoryPanel`.
pub(crate) struct ChatViewProps<'a> {
    pub(crate) snapshot: &'a DeviceSnapshot,
    pub(crate) conversations: &'a [Conversation],
    pub(crate) active_conversation_id: Option<&'a str>,
    pub(crate) messages: &'a [ChatMessage],
    pub(crate) file_shares: &'a [FileShare],
    pub(crate) creating_group: bool,
    pub(crate) group_draft_members: &'a [String],
    pub(crate) share_drawer_open: bool,
    pub(crate) share_draft_mode: ShareAccessMode,
    pub(crate) chat_input: &'a Entity<InputState>,
    pub(crate) group_name_input: &'a Entity<InputState>,
    pub(crate) scroll_handle: &'a ScrollHandle,
    pub(crate) status_hint: Option<&'a str>,
}

/// Renders the full `对话` tab: conversation strip, optional group-creation bar,
/// scrollable message timeline, and bottom composer.
pub(crate) fn render_chat_tab(
    props: ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let active_conv = props
        .active_conversation_id
        .and_then(|id| props.conversations.iter().find(|c| c.id == id));

    let mut root = v_flex().size_full().bg(gpui::white()).overflow_hidden();

    // 1. Top conversation strip + `+ 拉群` toggle.
    root = root.child(render_conversation_strip(&props, cx));

    // 2. Inline group-creation sheet when active.
    if props.creating_group {
        root = root.child(render_group_creator(&props, cx));
    }

    // 3. Active thread or empty-state quick start.
    match active_conv {
        Some(conv) => {
            root = root
                .child(render_conversation_banner(conv, props.snapshot))
                .child(render_message_list(
                    conv,
                    props.messages,
                    props.file_shares,
                    props.scroll_handle,
                    cx,
                ))
                .child(render_composer(
                    conv,
                    props.chat_input,
                    props.share_drawer_open,
                    props.share_draft_mode,
                    props.status_hint,
                    cx,
                ));
        }
        None => {
            root = root.child(render_empty_chat_state(props.snapshot, cx));
        }
    }

    root.into_any_element()
}

fn render_conversation_strip(
    props: &ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut strip = h_flex()
        .w_full()
        .px_3()
        .py_2()
        .gap_1p5()
        .items_center()
        .bg(gpui::rgb(0xFBFBFD))
        .border_b_1()
        .border_color(gpui::black().opacity(0.06));

    let mut pills = h_flex().flex_1().min_w(px(0.0)).gap_1p5().flex_wrap();

    if props.conversations.is_empty() {
        pills = pills.child(
            div()
                .text_size(px(12.0))
                .text_color(gpui::rgb(INK_SUBTLE))
                .child("暂无对话"),
        );
    } else {
        for conv in props.conversations {
            let selected = props.active_conversation_id == Some(conv.id.as_str());
            let conv_id = conv.id.clone();
            let online = is_conversation_online(conv, props.snapshot);

            let mut pill = h_flex()
                .id(SharedString::from(format!("chat-conv-{}", conv.id)))
                .px_2p5()
                .py_1()
                .gap_1p5()
                .items_center()
                .rounded(px(7.0))
                .cursor_pointer()
                .text_size(px(12.0));

            pill = if selected {
                pill.bg(gpui::white())
                    .text_color(gpui::rgb(INK_PRIMARY))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .border_1()
                    .border_color(gpui::black().opacity(0.09))
                    .shadow_xs()
            } else {
                pill.bg(gpui::black().opacity(0.04))
                    .text_color(gpui::rgb(INK_MUTED))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .hover(|s| {
                        s.bg(gpui::black().opacity(0.07))
                            .text_color(gpui::rgb(INK_PRIMARY))
                    })
            };

            if conv.kind == ConversationKind::Group {
                pill = pill.child(
                    div()
                        .text_color(if selected {
                            gpui::rgb(ACCENT_BLUE)
                        } else {
                            gpui::rgb(INK_SUBTLE)
                        })
                        .child(Icon::new(IconName::Users).xsmall()),
                );
            } else {
                pill = pill.child(div().size(px(6.0)).rounded(px(3.0)).bg(if online {
                    gpui::rgb(ONLINE_GREEN)
                } else {
                    gpui::rgb(INK_SUBTLE).opacity(0.45)
                }));
            }

            pill = pill.child(
                div()
                    .max_w(px(120.0))
                    .truncate()
                    .child(SharedString::from(conv.title.clone())),
            );

            if conv.unread_count > 0 && !selected {
                pill = pill.child(
                    div()
                        .px_1p5()
                        .rounded(px(8.0))
                        .bg(gpui::rgb(ACCENT_BLUE))
                        .text_size(px(10.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(gpui::white())
                        .child(SharedString::from(conv.unread_count.to_string())),
                );
            }

            pills = pills.child(pill.on_click(cx.listener(move |this, _, window, cx| {
                this.select_conversation(conv_id.clone(), window, cx);
            })));
        }
    }

    strip = strip.child(pills);

    if !props.snapshot.paired.is_empty() {
        let active = props.creating_group;
        strip = strip.child(
            div()
                .id("chat-new-group-btn")
                .flex_shrink_0()
                .px_2p5()
                .py_1()
                .rounded(px(7.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .bg(if active {
                    gpui::rgb(ACCENT_BLUE)
                } else {
                    gpui::rgb(ACCENT_BLUE).opacity(0.10)
                })
                .text_color(if active {
                    gpui::white()
                } else {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                })
                .hover(|s| {
                    s.bg(if active {
                        gpui::rgb(ACCENT_BLUE).opacity(0.90)
                    } else {
                        gpui::rgb(ACCENT_BLUE).opacity(0.16)
                    })
                })
                .child(if active { "收起" } else { "+ 拉群" })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_group_creator(window, cx);
                })),
        );
    }

    strip.into_any_element()
}

fn render_group_creator(
    props: &ChatViewProps<'_>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut box_el = v_flex()
        .w_full()
        .px_3()
        .py_2p5()
        .gap_2()
        .bg(gpui::rgb(HEADER_STRIP_BG))
        .border_b_1()
        .border_color(gpui::black().opacity(0.08));

    let can_create = !props.group_draft_members.is_empty();

    box_el = box_el.child(
        h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .px_2p5()
                    .py_1()
                    .rounded(px(7.0))
                    .bg(gpui::white())
                    .border_1()
                    .border_color(gpui::black().opacity(0.10))
                    .child(Input::new(props.group_name_input).appearance(false)),
            )
            .child(
                div()
                    .id("chat-create-group-confirm")
                    .px_3()
                    .py_1p5()
                    .rounded(px(7.0))
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .bg(if can_create {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                    } else {
                        gpui::black().opacity(0.08)
                    })
                    .text_color(if can_create {
                        gpui::white()
                    } else {
                        gpui::Hsla::from(gpui::rgb(INK_SUBTLE))
                    })
                    .cursor_pointer()
                    .child("创建群聊")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_group_creation(window, cx);
                    })),
            ),
    );

    let mut chips = h_flex()
        .w_full()
        .gap_1p5()
        .flex_wrap()
        .items_center()
        .child(
            div()
                .text_size(px(11.0))
                .text_color(gpui::rgb(INK_MUTED))
                .child("选择成员:"),
        );

    for peer in &props.snapshot.paired {
        let peer_id = peer.peer_id.clone();
        let chosen = props.group_draft_members.iter().any(|m| m == &peer_id);
        let label = format!("{} · {}", peer.label(), peer.trust_label());

        chips = chips.child(
            div()
                .id(SharedString::from(format!("group-member-{}", peer.peer_id)))
                .px_2()
                .py_0p5()
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .border_1()
                .border_color(if chosen {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                } else {
                    gpui::black().opacity(0.10)
                })
                .bg(if chosen {
                    gpui::Hsla::from(gpui::rgb(ACCENT_BLUE))
                } else {
                    gpui::white()
                })
                .text_color(if chosen {
                    gpui::white()
                } else {
                    gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
                })
                .child(SharedString::from(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_group_draft_member(peer_id.clone(), cx);
                })),
        );
    }

    box_el.child(chips).into_any_element()
}

fn render_conversation_banner(conv: &Conversation, snapshot: &DeviceSnapshot) -> AnyElement {
    let subtitle = match conv.kind {
        ConversationKind::Direct => {
            let remote = conv
                .member_peer_ids
                .first()
                .and_then(|id| snapshot.paired.iter().find(|p| &p.peer_id == id));
            match remote {
                Some(peer) if peer.trust_tier == TrustTier::Friend => {
                    let state = if peer.is_online { "在线" } else { "离线" };
                    format!("好友 · {state} · 剪贴板已隔离")
                }
                Some(peer) => {
                    let state = if peer.is_online { "在线" } else { "离线" };
                    format!("自用设备 · {state}")
                }
                None => "1 对 1 对话".to_string(),
            }
        }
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

    h_flex()
        .w_full()
        .px_3p5()
        .py_1p5()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(gpui::black().opacity(0.05))
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::rgb(INK_PRIMARY))
                .child(SharedString::from(conv.title.clone())),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(gpui::rgb(INK_SUBTLE))
                .child(SharedString::from(subtitle)),
        )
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
        .py_3()
        .gap_2p5()
        .overflow_y_scroll()
        .track_scroll(scroll_handle);

    if messages.is_empty() {
        scroller = scroller.justify_center().items_center().child(
            v_flex()
                .items_center()
                .gap_1p5()
                .py_6()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(gpui::rgb(INK_PRIMARY))
                        .child(SharedString::from(format!("开始和「{}」对话", conv.title))),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(gpui::rgb(INK_SUBTLE))
                        .child("支持文字、图片、P2P 文件副本，以及免下载 HTTP/WebDAV 网络共享"),
                ),
        );
    } else {
        let is_group = conv.kind == ConversationKind::Group;
        for msg in messages {
            scroller = scroller.child(render_message_bubble(msg, file_shares, is_group, cx));
        }
    }

    scroller.into_any_element()
}

fn render_message_bubble(
    msg: &ChatMessage,
    file_shares: &[FileShare],
    show_sender_name: bool,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let outgoing = msg.is_outgoing;
    let time_str = format_chat_time(msg.created_at);

    let mut column = v_flex().max_w(px(360.0)).gap_1().items_start();
    if outgoing {
        column = column.items_end();
    }

    if !outgoing && show_sender_name && !msg.sender_name.trim().is_empty() {
        column = column.child(
            div()
                .px_1()
                .text_size(px(10.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(gpui::rgb(INK_SUBTLE))
                .child(SharedString::from(msg.sender_name.clone())),
        );
    }

    let bubble = match msg.kind {
        MessageKind::Text => div()
            .px_3()
            .py_2()
            .rounded(px(12.0))
            .bg(if outgoing {
                gpui::rgb(ACCENT_BLUE)
            } else {
                gpui::rgb(0xF2F2F4)
            })
            .text_size(px(13.0))
            .text_color(if outgoing {
                gpui::white()
            } else {
                gpui::Hsla::from(gpui::rgb(INK_PRIMARY))
            })
            .child(SharedString::from(msg.body.clone()))
            .into_any_element(),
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

    let meta_text = if outgoing {
        format!("{time_str} · {}", delivery_label(&msg.delivery_state))
    } else {
        time_str
    };
    column = column.child(
        div()
            .px_1()
            .text_size(px(10.0))
            .text_color(gpui::rgb(INK_SUBTLE))
            .child(SharedString::from(meta_text)),
    );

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
        .rounded(px(12.0))
        .bg(if outgoing {
            gpui::rgb(ACCENT_BLUE)
        } else {
            gpui::rgb(0xF2F2F4)
        });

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
        .w(px(250.0))
        .p_2p5()
        .gap_2()
        .rounded(px(11.0))
        .border_1()
        .border_color(if outgoing {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.25)
        } else {
            gpui::black().opacity(0.08)
        })
        .bg(if outgoing {
            gpui::rgb(ACCENT_BLUE).opacity(0.08)
        } else {
            gpui::rgb(0xF8F8FA)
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
        .w(px(268.0))
        .p_2p5()
        .gap_2()
        .rounded(px(11.0))
        .border_1()
        .border_color(if !active {
            gpui::black().opacity(0.07)
        } else if outgoing {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.26)
        } else {
            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.24)
        })
        .bg(if !active {
            gpui::Hsla::from(gpui::rgb(0xF6F6F8))
        } else if outgoing {
            gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.06)
        } else {
            gpui::Hsla::from(gpui::rgb(0xF8FBF9))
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
        .px_2()
        .py_0p5()
        .rounded(px(5.0))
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
            .border_color(gpui::black().opacity(0.10))
            .text_color(gpui::rgb(INK_PRIMARY))
            .hover(|s| s.bg(gpui::black().opacity(0.04)))
    };
    chip.into_any_element()
}

fn render_composer(
    _conv: &Conversation,
    chat_input: &Entity<InputState>,
    share_drawer_open: bool,
    share_draft_mode: ShareAccessMode,
    status_hint: Option<&str>,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut wrap = v_flex()
        .w_full()
        .bg(gpui::rgb(0xFBFBFD))
        .border_t_1()
        .border_color(gpui::black().opacity(0.06));

    if share_drawer_open {
        let is_rw = share_draft_mode.is_read_write();
        wrap = wrap.child(
            v_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_1p5()
                .bg(gpui::rgb(HEADER_STRIP_BG))
                .border_b_1()
                .border_color(gpui::black().opacity(0.06))
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(gpui::rgb(INK_MUTED))
                                        .child("网络共享权限："),
                                )
                                .child(
                                    div()
                                        .id("share-mode-ro")
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(5.0))
                                        .cursor_pointer()
                                        .text_size(px(11.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .bg(if !is_rw {
                                            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.14)
                                        } else {
                                            gpui::white()
                                        })
                                        .text_color(if !is_rw {
                                            gpui::rgb(ONLINE_GREEN)
                                        } else {
                                            gpui::rgb(INK_MUTED)
                                        })
                                        .border_1()
                                        .border_color(if !is_rw {
                                            gpui::Hsla::from(gpui::rgb(ONLINE_GREEN)).opacity(0.32)
                                        } else {
                                            gpui::black().opacity(0.08)
                                        })
                                        .child("只读（推荐）")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_share_draft_mode(
                                                ShareAccessMode::ReadOnly,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    div()
                                        .id("share-mode-rw")
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(5.0))
                                        .cursor_pointer()
                                        .text_size(px(11.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .bg(if is_rw {
                                            gpui::Hsla::from(gpui::rgb(WARN_AMBER)).opacity(0.16)
                                        } else {
                                            gpui::white()
                                        })
                                        .text_color(if is_rw {
                                            gpui::rgb(WARN_AMBER)
                                        } else {
                                            gpui::rgb(INK_MUTED)
                                        })
                                        .border_1()
                                        .border_color(if is_rw {
                                            gpui::Hsla::from(gpui::rgb(WARN_AMBER)).opacity(0.35)
                                        } else {
                                            gpui::black().opacity(0.08)
                                        })
                                        .child("可读写")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_share_draft_mode(
                                                ShareAccessMode::ReadWrite,
                                                cx,
                                            );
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
                        .child("提示：可读写模式允许对端通过 WebDAV 直接修改或删除共享目录内文件，可随时一键停止共享。")
                })),
        );
    }

    if let Some(hint) = status_hint
        && !hint.is_empty()
    {
        wrap = wrap.child(
            div()
                .w_full()
                .px_3()
                .pt_1p5()
                .text_size(px(11.0))
                .text_color(gpui::rgb(INK_MUTED))
                .child(SharedString::from(hint.to_string())),
        );
    }

    wrap.child(
        h_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_1p5()
            .items_center()
            .child(
                div()
                    .id("chat-attach-file-btn")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded(px(7.0))
                    .bg(gpui::white())
                    .border_1()
                    .border_color(gpui::black().opacity(0.10))
                    .text_color(gpui::rgb(INK_MUTED))
                    .cursor_pointer()
                    .hover(|s| {
                        s.bg(gpui::black().opacity(0.04))
                            .text_color(gpui::rgb(INK_PRIMARY))
                    })
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new("发送图片或文件副本")
                            .build(window, cx)
                    })
                    .child(Icon::new(IconName::FolderOpen).small())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.pick_and_send_chat_files(window, cx);
                    })),
            )
            .child(
                div()
                    .id("chat-share-network-btn")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded(px(7.0))
                    .bg(if share_drawer_open {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.14)
                    } else {
                        gpui::white()
                    })
                    .border_1()
                    .border_color(if share_drawer_open {
                        gpui::Hsla::from(gpui::rgb(ACCENT_BLUE)).opacity(0.35)
                    } else {
                        gpui::black().opacity(0.10)
                    })
                    .text_color(if share_drawer_open {
                        gpui::rgb(ACCENT_BLUE)
                    } else {
                        gpui::rgb(INK_MUTED)
                    })
                    .cursor_pointer()
                    .hover(|s| {
                        s.bg(gpui::black().opacity(0.04))
                            .text_color(gpui::rgb(INK_PRIMARY))
                    })
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(
                            "网络共享（HTTP Range / WebDAV 免下载）",
                        )
                        .build(window, cx)
                    })
                    .child(Icon::new(IconName::FolderSync).small())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_share_drawer(cx);
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .px_2p5()
                    .py_1()
                    .rounded(px(8.0))
                    .bg(gpui::white())
                    .border_1()
                    .border_color(gpui::black().opacity(0.10))
                    .child(Input::new(chat_input).appearance(false)),
            )
            .child(
                div()
                    .id("chat-send-btn")
                    .px_3()
                    .py_1p5()
                    .rounded(px(8.0))
                    .bg(gpui::rgb(ACCENT_BLUE))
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
    )
    .into_any_element()
}

fn render_empty_chat_state(
    snapshot: &DeviceSnapshot,
    cx: &mut gpui::Context<HistoryPanel>,
) -> AnyElement {
    let mut box_el = v_flex()
        .flex_1()
        .w_full()
        .px_6()
        .py_6()
        .gap_3()
        .items_center()
        .justify_center();

    box_el = box_el
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(40.0))
                .rounded(px(11.0))
                .bg(gpui::rgb(ACCENT_BLUE).opacity(0.10))
                .text_color(gpui::rgb(ACCENT_BLUE))
                .child(Icon::new(IconName::MessageSquare).small()),
        )
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::rgb(INK_PRIMARY))
                .child("多终端对话与文件互传"),
        );

    if snapshot.paired.is_empty() {
        box_el = box_el
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(gpui::rgb(INK_MUTED))
                    .child("先在「设备」页配对一台终端或好友设备，即可在这里发消息、拉群、点对点传文件。"),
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
                    .child("前往设备页配对")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_active_tab(PanelTab::Devices, window, cx);
                    })),
            );
    } else {
        box_el = box_el.child(
            div()
                .text_size(px(12.0))
                .text_color(gpui::rgb(INK_MUTED))
                .child("点击下方已配对设备发起私聊，或点击右上角「+ 拉群」创建多端群聊。"),
        );

        let mut quick = h_flex().gap_2().flex_wrap().justify_center();
        for peer in &snapshot.paired {
            let peer_id = peer.peer_id.clone();
            let peer_name = peer.label();
            let label = format!("{} · {}", peer_name, peer.trust_label());
            let online = peer.is_online;
            quick = quick.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "chat-quick-dm-{}",
                        peer.peer_id
                    )))
                    .px_3()
                    .py_1p5()
                    .gap_1p5()
                    .items_center()
                    .rounded(px(8.0))
                    .bg(gpui::rgb(HEADER_STRIP_BG))
                    .border_1()
                    .border_color(gpui::black().opacity(0.08))
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::black().opacity(0.06)))
                    .child(div().size(px(6.0)).rounded(px(3.0)).bg(if online {
                        gpui::rgb(ONLINE_GREEN)
                    } else {
                        gpui::rgb(INK_SUBTLE).opacity(0.45)
                    }))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(gpui::rgb(INK_PRIMARY))
                            .child(SharedString::from(label)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_dm_with_peer(peer_id.clone(), peer_name.clone(), window, cx);
                    })),
            );
        }
        box_el = box_el.child(quick);
    }

    box_el.into_any_element()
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
            http_to_dav_url("http://192.168.3.101:39001/s/id/tok/"),
            "dav://192.168.3.101:39001/s/id/tok/"
        );
        assert_eq!(
            http_to_dav_url("https://host/s/id/tok/"),
            "davs://host/s/id/tok/"
        );
    }
}
