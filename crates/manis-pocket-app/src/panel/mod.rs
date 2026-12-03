//! The history panel: the list delegate that draws rows and the view that owns
//! the search field, the checked stack and the preview sidebar.
//!
//! Both live here rather than in `main` because the rendering rules — row
//! geometry, which entry is highlighted, and what a hover shows — belong together.

use crate::*;

mod chat;
mod list;
mod metrics;
pub(crate) mod preview_window;
pub(crate) mod screen_window;
mod tabs;
mod timeline;
mod zoom;

pub(crate) use list::HistoryList;
use metrics::*;
pub(crate) use metrics::{PANEL_MARGIN, TIMELINE_RAIL_WIDTH};
pub(crate) use tabs::{PanelMode, PanelTab};

/// Delay before opening the floating preview window from a closed state so
/// fast vertical mouse movement across rows never flashes a window.
const PREVIEW_OPEN_DELAY: std::time::Duration = std::time::Duration::from_millis(90);
/// Grace window after leaving a thumbnail so the pointer can cross the gap into
/// the floating preview window to zoom or click.
const PREVIEW_LEAVE_THUMB_DELAY: std::time::Duration = std::time::Duration::from_millis(220);
/// Short grace delay after leaving the floating preview window itself.
const PREVIEW_LEAVE_WINDOW_DELAY: std::time::Duration = std::time::Duration::from_millis(120);

/// Snapshot of the currently hovered image thumbnail and panel screen geometry.
#[derive(Clone, Debug)]
struct HoveredThumb {
    id: String,
    anchor: gpui::Bounds<gpui::Pixels>,
    panel_bounds: gpui::Bounds<gpui::Pixels>,
    visible_bounds: gpui::Bounds<gpui::Pixels>,
    display_id: Option<gpui_kit::DisplayId>,
}

pub(crate) struct HistoryPanel {
    history: Arc<HistoryManager>,
    /// Every entry's metadata, used as the search corpus.
    all_items: Vec<ClipboardItem>,
    input: Entity<InputState>,
    list: Entity<ListState<HistoryList>>,
    settings: settings::Settings,
    /// The preview sidebar, toggled with ⌃Space like the macOS build.
    preview_open: bool,
    /// When set, the list only shows entries copied from this application.
    active_app: Option<String>,
    /// Entries picked with ⌘-click, in pick order; the order is the paste order.
    checked: Vec<String>,
    /// Decoded preview images, keyed by entry id: decoding a PNG on every frame
    /// would make the panel stutter on large screenshots.
    /// Set while the footer's "clear everything" is waiting for a second click.
    /// How many rows the list is showing, mirrored so the render never has to
    /// read the list entity.
    visible_count: usize,
    /// The highlighted entry by id, for the same reason.
    selected_id: Option<String>,
    preview_images: std::collections::HashMap<
        String,
        Option<(std::sync::Arc<gpui_kit::RenderImage>, f32, f32)>,
    >,
    /// Currently hovered image thumbnail driving the standalone preview window.
    hovered_thumb: Option<HoveredThumb>,
    /// Whether the hover-intent delay has elapsed for `hovered_thumb`.
    preview_intent_ready: bool,
    /// Monotonic token cancelling stale preview open/close timers.
    preview_generation: u64,
    /// Pointer over the preview sidebar's picture while magnifying.
    sidebar_magnifier: Option<gpui::Point<gpui::Pixels>>,
    /// Zoom the user picked with the wheel or a pinch in the sidebar; `None`
    /// starts at the picture's native size.
    zoom_factor: Option<f32>,
    /// Near-native decodes for magnification, keyed by entry id. Decoded off
    /// the main thread because a large screenshot takes a noticeable moment.
    detail_images: std::collections::HashMap<String, Option<zoom::Picture>>,
    detail_loading: std::collections::HashSet<String>,
    /// Where the sidebar's picture was laid out.
    sidebar_probe: zoom::BoundsCell,
    /// Shared scroll handle of the history list, read at paint time by the
    /// left timeline rail so rendering never borrows `ListState`.
    scroll_handle: gpui_kit::base::VirtualListScrollHandle,
    /// Pre-computed chronological buckets & per-row timestamps for the left rail.
    timeline: std::sync::Arc<timeline::TimelineIndex>,
    /// Hover/scrub pointer state shared across frames for the timeline rail.
    timeline_interaction: timeline::TimelineInteraction,
    /// Floating menu-bar popup vs persistent standalone hub window.
    mode: PanelMode,
    /// Currently selected top-level tab in the segmented bar.
    active_tab: PanelTab,
    /// Cached snapshot of paired/discovered devices & sync status for the tabs.
    device_snapshot: tabs::DeviceSnapshot,
    /// Shared app updater state for the Manis-style top-bar update pill.
    updater: Option<Entity<updater::UpdateStore>>,
    /// Composer text box for the `对话` tab.
    chat_input: Entity<InputState>,
    /// Group-name text box shared by WeChat-style Chat Info (naming a new group or renaming an existing group).
    group_name_input: Entity<InputState>,
    /// Inline address input inside the `设备` tab for adding a LAN / ZeroTier device directly.
    add_peer_input: Entity<InputState>,
    /// Cached DM and group conversations ordered by most recent activity.
    conversations: Vec<manis_pocket_core::chat::Conversation>,
    /// Currently selected conversation ID in the `对话` tab.
    active_conversation_id: Option<String>,
    /// Chronological messages for `active_conversation_id`.
    chat_messages: Vec<manis_pocket_core::chat::ChatMessage>,
    /// Local and remote HTTP/WebDAV network file shares (Phase 3).
    file_shares: Vec<manis_pocket_core::chat::FileShare>,
    /// Active WeChat-style Chat Info sub-view inside the current conversation.
    chat_info_mode: chat::ChatInfoMode,
    /// Additional remote peer IDs selected when adding devices in Chat Info.
    group_draft_members: Vec<String>,
    /// Expandable WeChat-style tray inside the active chat room (`+` grid / FileShare / KVM).
    chat_panel: chat::ChatComposerPanel,
    /// Access permission selected for the next outgoing network share (defaults to ReadOnly).
    share_draft_mode: manis_pocket_core::chat::ShareAccessMode,
    /// Scroll handle for the outer WeChat friend/conversation list.
    chat_list_scroll_handle: gpui::ScrollHandle,
    /// Scroll handle for the WeChat-style `聊天信息` / `群聊信息` view.
    chat_info_scroll_handle: gpui::ScrollHandle,
    /// Scroll handle for the `对话` message timeline.
    chat_scroll_handle: gpui::ScrollHandle,
    /// Scroll handle for the `添加好友` tab.
    devices_scroll_handle: gpui::ScrollHandle,
    /// Brief feedback banner inside the `添加好友` tab (connect / disconnect / add-peer).
    device_status_hint: Option<String>,
    /// Brief feedback banner inside `对话` (file send, file share, screen share, KVM).
    chat_status_hint: Option<String>,
    /// Temporarily disables popup auto-dismiss while a native file picker is open.
    suppress_popup_blur: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl HistoryPanel {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_mode(PanelMode::Popup, PanelTab::Clipboard, window, cx)
    }

    pub(crate) fn new_with_mode(
        mode: PanelMode,
        initial_tab: PanelTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let database = storage_path();
        let history = history();
        let settings = settings::Settings::load(&database);
        // Metadata only: payloads are fetched on demand so startup does not
        // depend on how much content the history holds.
        let all_metadata = history.load_metadata().unwrap_or_default();
        let all_items = all_metadata.clone();

        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(SharedString::from("搜索剪贴板…")));
        let chat_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(SharedString::from("输入消息，回车发送…"))
        });
        let group_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(SharedString::from("输入群聊名称（留空则自动命名）"))
        });
        let add_peer_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(SharedString::from(
                "输入对端 IP（如 192.168.1.10 或 10.0.0.10）",
            ))
        });
        let suppress_popup_blur = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pins_position = settings.pins_position.clone();
        let arranged = rows::arrange(all_items.clone(), &pins_position, &settings.sort_by);
        // The panel opens with nothing highlighted: a highlighted row in the
        // accent blue sat right on the pinned block's blue rule and hid where the
        // pins end. The arrow keys start a selection; enter without one still
        // copies the newest entry.
        // The footer counts what the list shows. `refresh` keeps this current, but
        // it only runs when the query or the history changes, so the first paint
        // has to start from the entries the panel was built with.
        let visible_count = arranged.items.len();
        let timeline = std::sync::Arc::new(timeline::TimelineIndex::build(
            &arranged.items,
            &settings.sort_by,
            false,
            chrono::Local::now().fixed_offset(),
        ));
        let panel_handle = cx.entity().downgrade();
        let list = cx.new(|cx| {
            ListState::new(
                HistoryList {
                    items: arranged.items,
                    pinned_count: arranged.pinned_count,
                    selected: None,
                    history: history.clone(),
                    show_application_icons: settings.show_application_icons,
                    paste_by_default: settings.paste_by_default,
                    show_special_symbols: settings.show_special_symbols,
                    checked: Vec::new(),
                    highlight_background: settings.highlight_match != "bold",
                    highlights: std::collections::HashMap::new(),
                    hovered: None,
                    panel: Some(panel_handle),
                },
                window,
                cx,
            )
            // The delegate owns the highlighted row: `refresh` and `move_selection`
            // set it directly. A selectable list keeps a second copy and paints its
            // own background from it, which is what left a strip of the old row
            // behind after the keyboard moved the selection.
            .selectable(false)
        });
        let scroll_handle = list.read(cx).scroll_handle().clone();

        // The floating popup disappears as soon as it loses focus. Standalone
        // hub windows stay resident so users can browse devices or chat freely.
        if mode == PanelMode::Popup {
            let mut seen_active = false;
            let blur_guard = suppress_popup_blur.clone();
            cx.observe_window_activation(window, move |_this, window, _cx| {
                if window.is_window_active() {
                    seen_active = true;
                } else if seen_active && !blur_guard.load(std::sync::atomic::Ordering::Relaxed) {
                    window.remove_window();
                }
            })
            .detach();
        }

        // The search box is the clipboard tab's primary target: without focus
        // no input handler is registered, and macOS routes keystrokes straight
        // into the buffer instead of letting the IME compose.
        if initial_tab == PanelTab::Clipboard {
            let focus_handle = input.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        }

        // Subscribe to the process-wide sync engine (started once at app launch)
        // so opening and closing popups never spawns duplicate libp2p swarms.
        if settings.sync_enabled {
            sync_runtime::ensure_started(history.clone(), &settings);
        }
        let mut sync_rx = sync_runtime::subscribe();
        cx.spawn(async move |this, cx| {
            while let Some(notice) = sync_rx.next().await {
                if this
                    .update(cx, |this, cx| this.on_sync_notice(notice, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.refresh(cx);
            }
        })
        .detach();

        cx.subscribe_in(
            &chat_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                    this.send_current_chat_text(window, cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &group_name_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    match this.chat_info_mode {
                        chat::ChatInfoMode::AddingMembers => {
                            this.submit_chat_info_add_members(window, cx);
                        }
                        chat::ChatInfoMode::RenamingGroup => {
                            this.submit_group_rename(window, cx);
                        }
                        chat::ChatInfoMode::Closed | chat::ChatInfoMode::Overview => {}
                    }
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &add_peer_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_add_peer_address(window, cx);
                }
            },
        )
        .detach();

        let updater = updater::entity(cx);
        if let Some(store) = &updater {
            cx.observe(store, |_, _, cx| cx.notify()).detach();
        }

        let device_snapshot = load_device_snapshot(&history);
        let conversations = history.list_conversations().unwrap_or_default();
        // WeChat-style two-level navigation: always start on the friend/device list.
        let active_conversation_id = None;
        let chat_messages = Vec::new();
        let file_shares = history.list_file_shares().unwrap_or_default();

        Self {
            history,
            all_items,
            input,
            list,
            settings,
            preview_open: std::env::var("MANIS_POCKET_PREVIEW").is_ok(),
            active_app: None,
            // Screenshot/test hook: pre-check entries by id.
            checked: std::env::var("MANIS_POCKET_CHECKED")
                .ok()
                .map(|ids| {
                    ids.split(',')
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            visible_count,
            selected_id: None,
            preview_images: std::collections::HashMap::new(),
            hovered_thumb: None,
            preview_intent_ready: false,
            preview_generation: 0,
            sidebar_magnifier: None,
            zoom_factor: None,
            detail_images: std::collections::HashMap::new(),
            detail_loading: std::collections::HashSet::new(),
            sidebar_probe: zoom::BoundsCell::default(),
            scroll_handle,
            timeline,
            timeline_interaction: timeline::TimelineInteraction::default(),
            mode,
            active_tab: initial_tab,
            device_snapshot,
            updater,
            chat_input,
            group_name_input,
            add_peer_input,
            conversations,
            active_conversation_id,
            chat_messages,
            file_shares,
            chat_info_mode: chat::ChatInfoMode::Closed,
            group_draft_members: Vec::new(),
            chat_panel: chat::ChatComposerPanel::None,
            share_draft_mode: manis_pocket_core::chat::ShareAccessMode::ReadOnly,
            chat_list_scroll_handle: gpui::ScrollHandle::new(),
            chat_info_scroll_handle: gpui::ScrollHandle::new(),
            chat_scroll_handle: gpui::ScrollHandle::new(),
            devices_scroll_handle: gpui::ScrollHandle::new(),
            device_status_hint: None,
            chat_status_hint: None,
            suppress_popup_blur,
        }
    }

    /// Switches the active tab, keeping search focus and image preview tidy.
    pub(crate) fn set_active_tab(
        &mut self,
        tab: PanelTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab == tab {
            return;
        }
        if tab != PanelTab::Clipboard {
            self.cancel_image_preview(cx);
            self.device_snapshot = load_device_snapshot(&self.history);
        } else {
            let focus_handle = self.input.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
        self.active_tab = tab;
        if tab == PanelTab::Chat {
            self.reload_chat(self.active_conversation_id.is_some());
            if self.active_conversation_id.is_some() {
                let focus_handle = self.chat_input.read(cx).focus_handle(cx);
                window.focus(&focus_handle, cx);
                self.chat_scroll_handle.scroll_to_bottom();
            }
        }
        cx.notify();
    }

    pub(crate) fn request_pairing(&mut self, peer_id: String, cx: &mut Context<Self>) {
        sync_runtime::remember_pairing(&peer_id);
        self.history.sync_request_pairing(peer_id);
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    pub(crate) fn accept_pairing(&mut self, peer_id: String, pin: String, cx: &mut Context<Self>) {
        self.history.sync_accept_pairing(peer_id.clone(), pin);
        sync_runtime::forget_pairing(&peer_id);
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    pub(crate) fn reject_pairing(&mut self, peer_id: String, cx: &mut Context<Self>) {
        self.history.sync_reject_pairing(peer_id.clone());
        sync_runtime::forget_pairing(&peer_id);
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    /// Toggles a paired peer between `self_device` (clipboard + chat) and `friend`
    /// (chat/files only, clipboard strictly isolated).
    pub(crate) fn toggle_peer_trust_tier(&mut self, peer_id: String, cx: &mut Context<Self>) {
        let current = self
            .history
            .get_peer_trust_tier(&peer_id)
            .unwrap_or(manis_pocket_core::chat::TrustTier::SelfDevice);
        let next = match current {
            manis_pocket_core::chat::TrustTier::SelfDevice => {
                manis_pocket_core::chat::TrustTier::Friend
            }
            manis_pocket_core::chat::TrustTier::Friend => {
                manis_pocket_core::chat::TrustTier::SelfDevice
            }
        };
        if let Err(err) = self.history.set_peer_trust_tier(&peer_id, next) {
            eprintln!("failed to update peer trust tier: {err:?}");
        }
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    /// Bluetooth-style manual connect: clears manual disconnect pause and probes
    /// every saved network interface (LAN / ZeroTier) one by one until one succeeds.
    pub(crate) fn connect_peer(&mut self, peer_id: String, cx: &mut Context<Self>) {
        match self.history.connect_peer(&peer_id) {
            Ok(()) => {
                self.device_status_hint =
                    Some("正在按多网卡路由表依次尝试连接（LAN / ZeroTier）…".to_string());
            }
            Err(err) => {
                self.device_status_hint = Some(format!("发起连接失败：{err:?}"));
            }
        }
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    /// Bluetooth-style manual disconnect: closes the P2P session and pauses automatic
    /// reconnection until the user clicks「连接」again.
    pub(crate) fn disconnect_peer(&mut self, peer_id: String, cx: &mut Context<Self>) {
        match self.history.disconnect_peer(&peer_id) {
            Ok(()) => {
                self.device_status_hint =
                    Some("已手动断开连接（点击「连接」可重新接入）".to_string());
            }
            Err(err) => {
                self.device_status_hint = Some(format!("断开连接失败：{err:?}"));
            }
        }
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    /// Persists and applies whether `peer_id` automatically reconnects like a paired Bluetooth device.
    pub(crate) fn toggle_peer_auto_connect(&mut self, peer_id: String, cx: &mut Context<Self>) {
        let current = self
            .device_snapshot
            .paired
            .iter()
            .find(|p| p.peer_id == peer_id)
            .map(|p| p.auto_connect)
            .unwrap_or(true);
        let next = !current;
        match self.history.set_peer_auto_connect(&peer_id, next) {
            Ok(()) => {
                self.device_status_hint = Some(if next {
                    "已开启该设备的自动连接".to_string()
                } else {
                    "已关闭自动连接（后续仅在手动点击「连接」时接入）".to_string()
                });
            }
            Err(err) => {
                self.device_status_hint = Some(format!("更新自动连接设置失败：{err:?}"));
            }
        }
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    /// Forgets/deletes a paired device or friend and immediately disconnects it.
    pub(crate) fn unpair_peer(&mut self, peer_id: String, cx: &mut Context<Self>) {
        self.history.unpair(peer_id);
        self.device_status_hint = Some("已删除该设备 / 好友并断开连接".to_string());
        self.device_snapshot = load_device_snapshot(&self.history);
        cx.notify();
    }

    /// Dials a manually entered IP / IP:port / multiaddr (e.g. `10.0.0.10`) to add a device.
    pub(crate) fn submit_add_peer_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.add_peer_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        self.history.sync_add_peer_address(raw.clone());
        self.add_peer_input.update(cx, |input, cx| {
            input.set_value(SharedString::from(""), window, cx);
        });
        self.device_status_hint = Some(format!(
            "正在直连 {raw}… 对端响应后将出现在「附近发现」中可点击配对"
        ));
        cx.notify();
    }

    /// Opens or creates a 1:1 DM with `peer_id` and switches to the `对话` tab.
    pub(crate) fn open_dm_with_peer(
        &mut self,
        peer_id: String,
        peer_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.history.ensure_dm_conversation(&peer_id, &peer_name) {
            Ok(conv) => {
                self.active_conversation_id = Some(conv.id);
                self.chat_info_mode = chat::ChatInfoMode::Closed;
                self.group_draft_members.clear();
                self.chat_panel = chat::ChatComposerPanel::None;
                self.chat_status_hint = None;
                self.active_tab = PanelTab::Chat;
                self.cancel_image_preview(cx);
                self.device_snapshot = load_device_snapshot(&self.history);
                self.reload_chat(true);
                let focus_handle = self.chat_input.read(cx).focus_handle(cx);
                window.focus(&focus_handle, cx);
                self.chat_scroll_handle.scroll_to_bottom();
                cx.notify();
            }
            Err(err) => {
                self.chat_status_hint = Some(format!("无法创建对话：{err:?}"));
                cx.notify();
            }
        }
    }

    /// Switches the active conversation inside the `对话` tab and clears its unread badge.
    pub(crate) fn select_conversation(
        &mut self,
        conv_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_conversation_id = Some(conv_id);
        self.chat_info_mode = chat::ChatInfoMode::Closed;
        self.group_draft_members.clear();
        self.chat_panel = chat::ChatComposerPanel::None;
        self.chat_status_hint = None;
        self.reload_chat(true);
        let focus_handle = self.chat_input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        self.chat_scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    /// Returns from the active chat room back to the outer WeChat friend/device list.
    pub(crate) fn back_to_chat_list(&mut self, cx: &mut Context<Self>) {
        self.active_conversation_id = None;
        self.chat_info_mode = chat::ChatInfoMode::Closed;
        self.group_draft_members.clear();
        self.chat_panel = chat::ChatComposerPanel::None;
        self.chat_status_hint = None;
        self.chat_messages.clear();
        self.device_snapshot = load_device_snapshot(&self.history);
        self.reload_chat(false);
        cx.notify();
    }

    /// Toggles the WeChat-style `+` action drawer (or collapses any active sub-panel).
    pub(crate) fn toggle_chat_more_panel(&mut self, cx: &mut Context<Self>) {
        self.chat_panel = if self.chat_panel == chat::ChatComposerPanel::None {
            chat::ChatComposerPanel::MoreGrid
        } else {
            chat::ChatComposerPanel::None
        };
        cx.notify();
    }

    /// Switches the bottom WeChat drawer to a specific sub-panel (`MoreGrid` / `FileShare` / `KvmControl`).
    pub(crate) fn open_chat_panel(
        &mut self,
        panel: chat::ChatComposerPanel,
        cx: &mut Context<Self>,
    ) {
        self.chat_panel = panel;
        if panel == chat::ChatComposerPanel::FileShare {
            self.file_shares = self.history.list_file_shares().unwrap_or_default();
        }
        cx.notify();
    }

    /// Toggles a specific sub-panel open or closed (used by chat-header status pills).
    pub(crate) fn toggle_chat_panel(
        &mut self,
        panel: chat::ChatComposerPanel,
        cx: &mut Context<Self>,
    ) {
        if self.chat_panel == panel {
            self.chat_panel = chat::ChatComposerPanel::None;
        } else {
            self.open_chat_panel(panel, cx);
            return;
        }
        cx.notify();
    }

    /// Displays a transient feedback banner inside the `对话` tab.
    pub(crate) fn set_chat_hint(&mut self, message: String, cx: &mut Context<Self>) {
        self.chat_status_hint = Some(message);
        cx.notify();
    }

    /// Opens the WeChat-style `聊天信息` / `群聊信息` view for the active conversation.
    pub(crate) fn open_chat_info(&mut self, cx: &mut Context<Self>) {
        if self.active_conversation_id.is_none() {
            return;
        }
        self.device_snapshot = load_device_snapshot(&self.history);
        self.chat_panel = chat::ChatComposerPanel::None;
        self.chat_info_mode = chat::ChatInfoMode::Overview;
        self.group_draft_members.clear();
        self.chat_status_hint = None;
        cx.notify();
    }

    /// Returns from `聊天信息` / `群聊信息` back to the active chat room.
    pub(crate) fn close_chat_info(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_info_mode = chat::ChatInfoMode::Closed;
        self.group_draft_members.clear();
        self.chat_status_hint = None;
        let focus_handle = self.chat_input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    /// Enters the device picker inside `聊天信息` / `群聊信息` (`+` tile).
    pub(crate) fn start_chat_info_add_members(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conv_id) = self.active_conversation_id.as_deref() else {
            return;
        };
        let is_dm = self
            .conversations
            .iter()
            .find(|c| c.id == conv_id)
            .is_some_and(|c| c.kind == manis_pocket_core::chat::ConversationKind::Direct);

        self.device_snapshot = load_device_snapshot(&self.history);
        self.group_draft_members.clear();
        self.chat_status_hint = None;
        self.chat_info_mode = chat::ChatInfoMode::AddingMembers;
        if is_dm {
            self.group_name_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            let focus_handle = self.group_name_input.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
        cx.notify();
    }

    /// Cancels the member-picker or inline rename sub-mode back to `ChatInfoMode::Overview`.
    pub(crate) fn cancel_chat_info_submode(&mut self, cx: &mut Context<Self>) {
        self.chat_info_mode = chat::ChatInfoMode::Overview;
        self.group_draft_members.clear();
        self.chat_status_hint = None;
        cx.notify();
    }

    /// Toggles whether `peer_id` is selected to be added into the group.
    pub(crate) fn toggle_group_draft_member(&mut self, peer_id: String, cx: &mut Context<Self>) {
        if let Some(pos) = self.group_draft_members.iter().position(|m| m == &peer_id) {
            self.group_draft_members.remove(pos);
        } else {
            self.group_draft_members.push(peer_id);
        }
        cx.notify();
    }

    /// Confirms adding devices from Chat Info:
    /// - In a 1:1 device chat: creates a new named group combining the current device + selected devices.
    /// - In an existing group chat: adds the newly selected devices to the group and syncs to all peers.
    pub(crate) fn submit_chat_info_add_members(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conv) = self
            .active_conversation_id
            .as_deref()
            .and_then(|id| self.conversations.iter().find(|c| c.id == id))
            .cloned()
        else {
            return;
        };

        if self.group_draft_members.is_empty() {
            self.chat_status_hint = Some("请至少选择一台要添加的设备".to_string());
            cx.notify();
            return;
        }

        match conv.kind {
            manis_pocket_core::chat::ConversationKind::Direct => {
                let mut members: Vec<String> = conv.member_peer_ids.clone();
                for peer_id in &self.group_draft_members {
                    if !members.iter().any(|existing| existing == peer_id) {
                        members.push(peer_id.clone());
                    }
                }
                let raw_title = self.group_name_input.read(cx).value().to_string();
                let title = if raw_title.trim().is_empty() {
                    let member_labels: Vec<String> = members
                        .iter()
                        .map(|id| {
                            self.device_snapshot
                                .paired
                                .iter()
                                .find(|p| &p.peer_id == id)
                                .map(|p| p.label().to_string())
                                .unwrap_or_else(|| crate::peers::short_peer_id(id))
                        })
                        .collect();
                    chat::default_group_title(&self.settings.sync_device_name, &member_labels)
                } else {
                    raw_title.trim().to_string()
                };

                match self.history.create_group_conversation(&title, members) {
                    Ok(new_conv) => {
                        self.chat_info_mode = chat::ChatInfoMode::Closed;
                        self.group_draft_members.clear();
                        self.group_name_input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        self.active_conversation_id = Some(new_conv.id);
                        self.chat_status_hint = None;
                        self.reload_chat(true);
                        let focus_handle = self.chat_input.read(cx).focus_handle(cx);
                        window.focus(&focus_handle, cx);
                        cx.notify();
                    }
                    Err(err) => {
                        self.chat_status_hint = Some(format!("创建群聊失败：{err:?}"));
                        cx.notify();
                    }
                }
            }
            manis_pocket_core::chat::ConversationKind::Group => {
                let added_count = self.group_draft_members.len();
                match self
                    .history
                    .add_group_members(&conv.id, &self.group_draft_members)
                {
                    Ok(_) => {
                        self.chat_info_mode = chat::ChatInfoMode::Overview;
                        self.group_draft_members.clear();
                        self.chat_status_hint = Some(format!("已添加 {added_count} 台设备到群聊"));
                        self.reload_chat(true);
                        cx.notify();
                    }
                    Err(err) => {
                        self.chat_status_hint = Some(format!("添加成员失败：{err:?}"));
                        cx.notify();
                    }
                }
            }
        }
    }

    /// Starts inline group renaming inside `群聊信息`, pre-filling the current group title.
    pub(crate) fn start_group_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conv) = self
            .active_conversation_id
            .as_deref()
            .and_then(|id| self.conversations.iter().find(|c| c.id == id))
            .filter(|c| c.kind == manis_pocket_core::chat::ConversationKind::Group)
            .cloned()
        else {
            return;
        };
        self.chat_status_hint = None;
        self.chat_info_mode = chat::ChatInfoMode::RenamingGroup;
        self.group_name_input
            .update(cx, |input, cx| input.set_value(conv.title, window, cx));
        let focus_handle = self.group_name_input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    /// Saves the edited group title locally and broadcasts it to all group members.
    pub(crate) fn submit_group_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conv_id) = self.active_conversation_id.clone() else {
            return;
        };
        let new_title = self.group_name_input.read(cx).value().trim().to_string();
        if new_title.is_empty() {
            self.chat_status_hint = Some("群聊名称不能为空".to_string());
            cx.notify();
            return;
        }
        match self.history.rename_group_conversation(&conv_id, &new_title) {
            Ok(_) => {
                self.chat_info_mode = chat::ChatInfoMode::Overview;
                self.group_name_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.chat_status_hint = Some("群聊名称已更新并同步给群成员".to_string());
                self.reload_chat(true);
                cx.notify();
            }
            Err(err) => {
                self.chat_status_hint = Some(format!("修改群名失败：{err:?}"));
                cx.notify();
            }
        }
    }

    /// Sends the current text from `chat_input` to the active conversation.
    pub(crate) fn send_current_chat_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conv_id) = self.active_conversation_id.clone() else {
            return;
        };
        let text = self.chat_input.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let sender = self.settings.sync_device_name.clone();
        match self.history.send_chat_text(&conv_id, &sender, &text) {
            Ok(_) => {
                self.chat_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.chat_status_hint = None;
                self.reload_chat(true);
                self.chat_scroll_handle.scroll_to_bottom();
            }
            Err(err) => {
                self.chat_status_hint = Some(format!("发送失败：{err:?}"));
            }
        }
        cx.notify();
    }

    /// Opens the OS file picker to send images directly into the active conversation.
    pub(crate) fn pick_and_send_chat_images(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pick_and_send_chat_paths("选择要发送的图片（PNG / JPG / WebP / GIF）", window, cx);
    }

    /// Opens the OS file picker and sends each chosen image or file copy into the
    /// active conversation without dismissing the popup on focus loss.
    pub(crate) fn pick_and_send_chat_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_and_send_chat_paths("选择要发送的文件副本", window, cx);
    }

    fn pick_and_send_chat_paths(
        &mut self,
        prompt_text: &'static str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conv_id) = self.active_conversation_id.clone() else {
            return;
        };
        let sender = self.settings.sync_device_name.clone();
        let history = self.history.clone();
        let blur_guard = self.suppress_popup_blur.clone();
        blur_guard.store(true, std::sync::atomic::Ordering::Relaxed);

        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(prompt_text.into()),
        });

        cx.spawn(async move |this, cx| {
            let picked = rx.await.ok().and_then(|res| res.ok()).flatten();
            blur_guard.store(false, std::sync::atomic::Ordering::Relaxed);
            let Some(paths) = picked else {
                return;
            };
            let mut last_error: Option<String> = None;
            for path in paths {
                let res = if chat::is_inline_image_path(&path) {
                    history.send_chat_image(&conv_id, &sender, &path)
                } else {
                    history.send_chat_file(&conv_id, &sender, &path)
                };
                if let Err(err) = res {
                    last_error = Some(format!("发送 {} 失败：{err:?}", path.display()));
                }
            }
            let _ = this.update(cx, |panel, cx| {
                panel.chat_panel = chat::ChatComposerPanel::None;
                panel.chat_status_hint = last_error;
                panel.reload_chat(true);
                panel.chat_scroll_handle.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    /// Selects Read-Only or Read-Write for the next outgoing network share.
    pub(crate) fn set_share_draft_mode(
        &mut self,
        mode: manis_pocket_core::chat::ShareAccessMode,
        cx: &mut Context<Self>,
    ) {
        self.share_draft_mode = mode;
        cx.notify();
    }

    /// Opens the OS file or folder picker and shares the chosen path over the embedded
    /// HTTP Range + WebDAV server (zero file-copy transfer) into the active conversation.
    pub(crate) fn pick_and_share_path(
        &mut self,
        is_dir: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conv_id) = self.active_conversation_id.clone() else {
            return;
        };
        let sender = self.settings.sync_device_name.clone();
        let mode = self.share_draft_mode;
        let history = self.history.clone();
        let blur_guard = self.suppress_popup_blur.clone();
        blur_guard.store(true, std::sync::atomic::Ordering::Relaxed);

        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: !is_dir,
            directories: is_dir,
            multiple: false,
            prompt: Some(if is_dir {
                "选择要通过 WebDAV 共享的文件夹".into()
            } else {
                "选择要通过网络直连共享的文件".into()
            }),
        });

        cx.spawn(async move |this, cx| {
            let picked = rx.await.ok().and_then(|res| res.ok()).flatten();
            blur_guard.store(false, std::sync::atomic::Ordering::Relaxed);
            let Some(paths) = picked else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let result = history.share_path_in_conversation(&conv_id, &sender, &path, mode, None);
            let _ = this.update(cx, |panel, cx| {
                match result {
                    Ok((share, _)) => {
                        panel.chat_panel = chat::ChatComposerPanel::None;
                        panel.chat_status_hint = Some(format!(
                            "已发起网络共享：{}（{}）",
                            share.display_name,
                            if share.access_mode.is_read_write() {
                                "可读写"
                            } else {
                                "只读"
                            }
                        ));
                    }
                    Err(err) => {
                        panel.chat_status_hint = Some(format!("发起共享失败：{err:?}"));
                    }
                }
                panel.reload_chat(true);
                panel.chat_scroll_handle.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    /// Immediately revokes a network share locally (410 Gone) and notifies peers.
    pub(crate) fn revoke_file_share(&mut self, share_id: String, cx: &mut Context<Self>) {
        if let Err(err) = self.history.revoke_file_share(&share_id) {
            self.chat_status_hint = Some(format!("停止共享失败：{err:?}"));
        } else {
            self.chat_status_hint = Some("已停止网络共享（链接已立即失效）".to_string());
        }
        self.reload_chat(self.active_tab == PanelTab::Chat);
        cx.notify();
    }

    /// Toggles a local network share between Read-Only and Read-Write immediately.
    pub(crate) fn toggle_file_share_access_mode(
        &mut self,
        share_id: String,
        cx: &mut Context<Self>,
    ) {
        let next_mode = self
            .file_shares
            .iter()
            .find(|s| s.id == share_id)
            .map(|s| {
                if s.access_mode.is_read_write() {
                    manis_pocket_core::chat::ShareAccessMode::ReadOnly
                } else {
                    manis_pocket_core::chat::ShareAccessMode::ReadWrite
                }
            })
            .unwrap_or(manis_pocket_core::chat::ShareAccessMode::ReadOnly);

        if let Err(err) = self
            .history
            .set_file_share_access_mode(&share_id, next_mode)
        {
            self.chat_status_hint = Some(format!("切换权限失败：{err:?}"));
        } else {
            self.chat_status_hint = Some(format!(
                "已切换为{}",
                if next_mode.is_read_write() {
                    "可读写模式"
                } else {
                    "只读模式"
                }
            ));
        }
        self.reload_chat(self.active_tab == PanelTab::Chat);
        cx.notify();
    }

    /// Copies a share's HTTP/WebDAV URL to the system clipboard for browser, VLC, or Finder use.
    pub(crate) fn copy_share_url(&mut self, url: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(url));
        self.chat_status_hint = Some("已复制网络共享链接到剪贴板".to_string());
        cx.notify();
    }

    fn build_kvm_peer_entries(&self) -> Vec<crate::collab::KvmPeerEntry> {
        let edges = crate::collab::load_kvm_edges(&self.settings);
        self.device_snapshot
            .paired
            .iter()
            .map(|peer| crate::collab::KvmPeerEntry {
                display_name: peer.label(),
                host: sync_runtime::peer_lan_host(&peer.peer_id).or_else(|| peer.preferred_host()),
                edge: edges.get(&peer.peer_id).copied().unwrap_or_default(),
                is_self_device: peer.trust_tier == manis_pocket_core::chat::TrustTier::SelfDevice,
            })
            .collect()
    }

    /// Starts or stops the built-in P2P Software KVM engine.
    pub(crate) fn toggle_kvm(&mut self, cx: &mut Context<Self>) {
        if crate::collab::kvm_status().running {
            crate::collab::stop_kvm();
            self.chat_status_hint = Some("已停止内置键鼠控制".to_string());
        } else {
            let entries = self.build_kvm_peer_entries();
            let port = crate::collab::load_kvm_port(&self.settings);
            match crate::collab::start_kvm(port, &entries) {
                Ok(st) => {
                    self.chat_status_hint = Some(format!(
                        "已启动内置键鼠控制（UDP :{} · {} · 已配置 {} 台）",
                        st.port, st.backend_label, st.active_peers
                    ));
                }
                Err(err) => {
                    self.chat_status_hint = Some(err);
                }
            }
        }
        cx.notify();
    }

    /// Updates a `SelfDevice` peer's screen edge for built-in KVM and hot-reloads if active.
    pub(crate) fn set_kvm_peer_edge(
        &mut self,
        peer_id: String,
        edge: crate::collab::KvmEdge,
        cx: &mut Context<Self>,
    ) {
        crate::collab::save_kvm_edge(&mut self.settings, &storage_path(), &peer_id, edge);
        if crate::collab::kvm_status().running {
            let entries = self.build_kvm_peer_entries();
            let port = crate::collab::load_kvm_port(&self.settings);
            match crate::collab::start_kvm(port, &entries) {
                Ok(_) => {
                    self.chat_status_hint = Some(format!(
                        "已更新屏幕方位为「{}」并热重载内置 KVM",
                        edge.label()
                    ));
                }
                Err(err) => {
                    self.chat_status_hint = Some(err);
                }
            }
        } else {
            self.chat_status_hint = Some(format!("已保存屏幕方位：{}", edge.label()));
        }
        cx.notify();
    }

    /// One-click serverless remote display connection to a paired `SelfDevice`.
    ///
    /// Uses Manis Pocket's built-in P2P frame stream over libp2p with zero
    /// third-party clients or relay servers.
    pub(crate) fn connect_peer_screen(&mut self, peer_id: String, cx: &mut Context<Self>) {
        let peer_opt = self
            .device_snapshot
            .paired
            .iter()
            .find(|p| p.peer_id == peer_id)
            .cloned();
        let Some(peer) = peer_opt else {
            self.chat_status_hint = Some("未找到该配对设备".to_string());
            cx.notify();
            return;
        };
        if peer.trust_tier != manis_pocket_core::chat::TrustTier::SelfDevice {
            let msg = "出于安全隔离，仅支持连接「自用设备」的屏幕".to_string();
            self.chat_status_hint = Some(msg.clone());
            self.device_status_hint = Some(msg);
            cx.notify();
            return;
        }
        if !peer.is_online {
            let msg = "设备当前离线，请先点击「连接」后再直连屏幕".to_string();
            self.chat_status_hint = Some(msg.clone());
            self.device_status_hint = Some(msg);
            cx.notify();
            return;
        }
        match self
            .history
            .request_peer_screen_share(&peer_id, &self.settings.sync_device_name)
        {
            Ok(_) => {
                let msg = format!(
                    "已通过内置 P2P 直连向「{}」请求屏幕画面（无中转服务器）…",
                    peer.label()
                );
                self.chat_panel = chat::ChatComposerPanel::None;
                self.chat_status_hint = Some(msg.clone());
                self.device_status_hint = Some(msg);
            }
            Err(err) => {
                let msg = format!("发起 P2P 屏幕共享失败：{err:?}");
                self.chat_status_hint = Some(msg.clone());
                self.device_status_hint = Some(msg);
            }
        }
        cx.notify();
    }

    fn reload_chat(&mut self, mark_active_read: bool) {
        self.conversations = self.history.list_conversations().unwrap_or_default();
        self.file_shares = self.history.list_file_shares().unwrap_or_default();
        if let Some(active) = &self.active_conversation_id
            && !self.conversations.iter().any(|c| &c.id == active)
        {
            self.active_conversation_id = None;
            self.chat_info_mode = chat::ChatInfoMode::Closed;
            self.group_draft_members.clear();
        }
        if let Some(active_id) = self.active_conversation_id.clone() {
            if mark_active_read {
                let _ = self.history.mark_conversation_read(&active_id);
                if let Some(conv) = self.conversations.iter_mut().find(|c| c.id == active_id) {
                    conv.unread_count = 0;
                }
            }
            self.chat_messages = self
                .history
                .list_chat_messages(&active_id, 200)
                .unwrap_or_default();
        } else {
            self.chat_messages.clear();
        }
    }

    fn total_chat_unread(&self) -> i64 {
        self.conversations
            .iter()
            .map(|c| c.unread_count.max(0))
            .sum()
    }

    /// Reloads settings and history metadata from SQLite (called when an agent
    /// mutates clipboard state through the live Control API).
    pub(crate) fn reload_history(&mut self, cx: &mut Context<Self>) {
        self.settings = settings::Settings::load(&storage_path());
        self.all_items = self.history.load_metadata().unwrap_or_default();
        self.device_snapshot = load_device_snapshot(&self.history);
        self.reload_chat(self.active_tab == PanelTab::Chat);
        self.refresh(cx);
        cx.notify();
    }

    /// A peer changed the history (or the network state): reload and redraw.
    fn on_sync_notice(&mut self, notice: sync_runtime::SyncNotice, cx: &mut Context<Self>) {
        match notice {
            sync_runtime::SyncNotice::HistoryChanged => {
                self.all_items = self.history.load_metadata().unwrap_or_default();
                self.refresh(cx);
            }
            sync_runtime::SyncNotice::Listening(address) => {
                eprintln!("sync listening on {address}");
                self.settings = Settings::load(&storage_path());
                self.device_snapshot = load_device_snapshot(&self.history);
                cx.notify();
            }
            sync_runtime::SyncNotice::Error(message) => {
                eprintln!("sync error: {message}");
                self.device_snapshot = load_device_snapshot(&self.history);
                cx.notify();
            }
            sync_runtime::SyncNotice::PairingRequest { .. } => {
                self.device_snapshot = load_device_snapshot(&self.history);
                self.active_tab = PanelTab::Devices;
                self.cancel_image_preview(cx);
                cx.notify();
            }
            sync_runtime::SyncNotice::PeersChanged => {
                self.device_snapshot = load_device_snapshot(&self.history);
                cx.notify();
            }
            sync_runtime::SyncNotice::ChatUpdated { .. } => {
                let viewing_chat_room =
                    self.active_tab == PanelTab::Chat && self.active_conversation_id.is_some();
                self.reload_chat(viewing_chat_room);
                if viewing_chat_room {
                    self.chat_scroll_handle.scroll_to_bottom();
                }
                cx.notify();
            }
            sync_runtime::SyncNotice::ScreenShareOffered {
                peer_id,
                session_id,
                host_name,
                urls,
                fps,
            } => {
                let hint = format!("正在与「{host_name}」建立 WebRTC 60 FPS 屏幕连接…");
                self.chat_status_hint = Some(hint.clone());
                self.device_status_hint = Some(hint);
                screen_window::open(
                    screen_window::ScreenViewerRequest {
                        peer_id,
                        session_id,
                        host_name,
                        urls,
                        fps,
                        history: self.history.clone(),
                    },
                    cx,
                );
                cx.notify();
            }
            sync_runtime::SyncNotice::ScreenShareStopped { session_id } => {
                screen_window::close(Some(&session_id), cx);
                self.chat_status_hint = Some("远程屏幕共享已断开".to_string());
                cx.notify();
            }
        }
    }

    /// Records the highlighted entry and warms its preview.
    pub fn select_entry(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if self.selected_id == id {
            return;
        }
        self.selected_id = id;
        self.load_preview_image(cx);
        cx.notify();
    }

    /// The highlighted entry, resolved from the panel's own copy of the history.
    fn selected_item(&self) -> Option<ClipboardItem> {
        let id = self.selected_id.as_deref()?;
        self.all_items.iter().find(|item| item.id == id).cloned()
    }

    /// Moves the highlighted row and keeps it in view.
    fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        // Read outside the update so the panel's own state can move with it.
        // The delegate owns the highlighted row: `refresh` sets it directly, so
        // ListState::selected_index() stays None and using it made the first
        // press re-select the row that was already highlighted.
        let (count, current, ids) = {
            let state = self.list.read(cx);
            let delegate = state.delegate();
            (
                delegate.items.len(),
                delegate.selected.map(|ix| ix.row),
                delegate
                    .items
                    .iter()
                    .map(|item| item.id.clone())
                    .collect::<Vec<_>>(),
            )
        };
        if count == 0 {
            return;
        }
        let Some(next) = rows::next_row(current, delta, count) else {
            return;
        };
        self.selected_id = ids.get(next).cloned();
        self.load_preview_image(cx);
        // The list is about to scroll, which moves thumbnails out from under
        // the pointer.
        self.cancel_image_preview(cx);
        let list = self.list.clone();
        list.update(cx, |state, cx| {
            let ix = gpui_kit::base::IndexPath {
                section: 0,
                row: next,
                column: 0,
            };
            state.delegate_mut().selected = Some(ix);
            state.scroll_to_item(ix, gpui_kit::ScrollStrategy::Top, window, cx);
            cx.notify();
        });
        cx.notify();
        // The frame that was already in flight when the key arrived can still be
        // built from the previous selection, and on Wayland that frame is the one
        // that stays on screen: the row that lost the highlight keeps its left
        // corner painted. Asking for one more frame, drawn from a settled state,
        // repaints the row that just changed colour.
        cx.on_next_frame(window, |_panel, _window, cx| cx.notify());
    }

    /// Copies what the user is pointing at: the highlighted row, or the first one.
    fn confirm_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.list.clone();
        list.update(cx, |state, cx| {
            state.delegate_mut().confirm(false, window, cx);
        });
    }

    /// Pins or unpins the selected entry. Pins take the next free letter, which
    /// is what the row shows on its right.
    fn toggle_pin_selected(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.selected_item() else {
            return;
        };
        let used: Vec<String> = self
            .all_items
            .iter()
            .filter_map(|entry| entry.pin.clone())
            .collect();
        let pins = rows::available_pins(&used);
        let _ = self.history.toggle_pin(item.id.clone(), pins);
        self.reload(cx);
    }

    /// Deletes the selected entry and tells paired devices, like the macOS build.
    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.selected_item() else {
            return;
        };
        if self.history.delete(item.id.clone()).is_ok() {
            self.history.sync_broadcast_deletion(item.id.clone());
        }
        self.reload(cx);
    }

    /// Opens or closes the preview sidebar, widening the window to match.
    fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        self.preview_open = !self.preview_open;
        if self.preview_open {
            self.load_preview_image(cx);
        }
        // The next render resizes to fit the new width along with the content.
        cx.notify();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.all_items = self.history.load_metadata().unwrap_or_default();
        self.refresh(cx);
        cx.notify();
    }

    /// Applications present in the history, in the order they appear in the list
    /// (most recent first). The empty string is the "unknown source" bucket the
    /// SwiftUI bar shows separately, so it is kept.
    fn source_apps(&self) -> Vec<String> {
        let mut apps: Vec<String> = Vec::new();
        for item in &self.all_items {
            let Some(app) = item.application.clone() else {
                continue;
            };
            if app.is_empty() {
                continue;
            }
            if !apps.contains(&app) {
                apps.push(app);
            }
        }
        apps
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        // The rows are about to be replaced, so the thumbnail a card points at
        // may no longer be where the card was placed.
        self.cancel_image_preview(cx);
        // The image cache is filled from the current selection, so refresh it
        // whenever the list content changes.
        let query = self.input.read(cx).value().to_string();
        let pool = match &self.active_app {
            Some(app) => self
                .all_items
                .iter()
                .filter(|item| item.application.as_deref() == Some(app.as_str()))
                .cloned()
                .collect(),
            None => self.all_items.clone(),
        };
        let results = self
            .history
            .search(&query, pool, search_mode(&self.settings.search_mode));

        // Search results carry the matched ranges, which the rows draw as
        // highlights; keep them keyed by entry so the list can look them up.
        let mut highlights = std::collections::HashMap::new();
        let items: Vec<ClipboardItem> = results
            .into_iter()
            .map(|result| {
                if !result.ranges.is_empty() {
                    highlights.insert(
                        result.item.id.clone(),
                        result
                            .ranges
                            .iter()
                            .map(|range| (range.start.max(0) as usize, range.end.max(0) as usize))
                            .collect(),
                    );
                }
                result.item
            })
            .collect();

        let pins_position = self.settings.pins_position.clone();
        let sort_by = self.settings.sort_by.clone();
        let searching = !query.trim().is_empty();
        let arranged = rows::arrange(items, &pins_position, &sort_by);
        // Keep the panel's own view of the list: the render and the selection
        // resolve against these instead of reading the list entity.
        self.visible_count = arranged.items.len();
        self.timeline = std::sync::Arc::new(timeline::TimelineIndex::build(
            &arranged.items,
            &sort_by,
            searching,
            chrono::Local::now().fixed_offset(),
        ));
        self.timeline_interaction.reset_scrub();
        self.selected_id = self.list.update(cx, |state, cx| {
            let delegate = state.delegate_mut();
            delegate.highlights = highlights;
            delegate.replace_arranged(arranged);
            // The full list opens with nothing highlighted, like the panel itself.
            // A search highlights its best match, so it is clear what enter takes.
            delegate.selected = searching
                .then(|| rows::default_row(delegate.items.len(), delegate.pinned_count))
                .filter(|row| *row < delegate.items.len())
                .map(|row| IndexPath {
                    section: 0,
                    row,
                    column: 0,
                });
            cx.notify();
            delegate
                .selected
                .and_then(|ix| delegate.items.get(ix.row))
                .map(|item| item.id.clone())
        });
    }
}

impl HistoryPanel {
    /// The selected entry's picture in the `⌃Space` sidebar. The pointer magnifies it.
    fn preview_image(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let item = self.selected_item()?;
        if !matches!(rows::row_kind(&item), rows::RowKind::Image) {
            return None;
        }
        let (render, w, h) = self.preview_images.get(&item.id)?.clone()?;
        let max_width = (self.settings.preview_width as f32 - 24.0).max(80.0);
        let scale = (max_width / w).min(1.0);
        let (width, height) = (w * scale, h * scale);
        let detail = self.detail_images.get(&item.id).cloned().flatten();
        let zoom = self
            .sidebar_magnifier
            .map(|point| (point, self.zoom_factor_for(&item.id, width)));
        let frame = zoom::picture_box(
            render,
            detail.map(|(render, _, _)| render),
            width,
            height,
            zoom,
            self.sidebar_probe.clone(),
        );
        Some(
            self.with_sidebar_magnifier(frame, item.id.clone(), width, cx)
                .into_any_element(),
        )
    }

    /// The zoom in effect for a picture shown `shown_width` wide.
    fn zoom_factor_for(&self, id: &str, shown_width: f32) -> f32 {
        if let Some(factor) = self.zoom_factor {
            return factor;
        }
        // Until the detail decode lands, its width is unknown; the preview
        // decode is a fair stand-in, since it only differs for huge pictures.
        let native = self
            .detail_images
            .get(id)
            .cloned()
            .flatten()
            .or_else(|| self.preview_images.get(id).cloned().flatten())
            .map(|(_, width, _)| width)
            .unwrap_or(shown_width);
        zoom::default_factor(native, shown_width)
    }

    /// Turns the sidebar picture box into a magnifier: the pointer position
    /// drives the zoomed view, and the wheel or a pinch changes the zoom.
    fn with_sidebar_magnifier(
        &self,
        frame: gpui::Div,
        id: String,
        shown_width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let hover_id = id.clone();
        let scroll_id = id.clone();
        let pinch_id = id;
        frame
            .id("zoom-sidebar-picture")
            .cursor(gpui::CursorStyle::Crosshair)
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.ensure_detail_image(hover_id.clone(), cx);
                } else if this.sidebar_magnifier.is_some() {
                    this.sidebar_magnifier = None;
                    cx.notify();
                }
            }))
            .on_mouse_move(
                cx.listener(move |this, event: &gpui::MouseMoveEvent, _window, cx| {
                    let Some(bounds) = this.sidebar_probe.get() else {
                        return;
                    };
                    let next = zoom::local_point(bounds, event.position);
                    if this.sidebar_magnifier != Some(next) {
                        this.sidebar_magnifier = Some(next);
                        cx.notify();
                    }
                }),
            )
            .on_scroll(
                cx.listener(move |this, event: &gpui::ScrollEvent, _window, cx| {
                    let delta = event.delta.pixel_delta(px(16.0)).y.as_f32();
                    let current = this.zoom_factor_for(&scroll_id, shown_width);
                    this.zoom_factor = Some(zoom::adjust_factor(current, delta * 0.006));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_pinch(
                cx.listener(move |this, event: &gpui::PinchEvent, _window, cx| {
                    let current = this.zoom_factor_for(&pinch_id, shown_width);
                    this.zoom_factor = Some(zoom::adjust_factor(current, event.delta));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
    }

    /// Decodes an entry's picture near native size for the floating preview
    /// window and sidebar magnifier, off the main thread.
    fn ensure_detail_image(&mut self, id: String, cx: &mut Context<Self>) {
        if self.detail_images.contains_key(&id) || !self.detail_loading.insert(id.clone()) {
            return;
        }
        let history = self.history.clone();
        cx.spawn(async move |this, cx| {
            let task_id = id.clone();
            let decoded = cx
                .background_executor()
                .spawn(async move {
                    let bytes = history
                        .contents(task_id)
                        .ok()?
                        .into_iter()
                        .find(|content| content.content_type == "public.png")?
                        .value?;
                    icons::png_to_render_images(
                        &bytes,
                        &[zoom::PREVIEW_FIT_MAX_WIDTH, zoom::DETAIL_MAX_WIDTH],
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.detail_loading.remove(&id);
                let (preview, detail) = match decoded {
                    Some(mut pictures) if pictures.len() == 2 => {
                        let detail = pictures.pop();
                        (pictures.pop(), detail)
                    }
                    _ => (None, None),
                };
                if this.preview_images.len() > 32 {
                    this.preview_images.clear();
                }
                this.preview_images.insert(id.clone(), preview);
                // Near-native decodes are large; a handful is plenty.
                if this.detail_images.len() >= 4 {
                    this.detail_images.clear();
                }
                this.detail_images.insert(id.clone(), detail);

                let still_targeting = this
                    .hovered_thumb
                    .as_ref()
                    .is_some_and(|hovered| hovered.id == id && this.preview_intent_ready)
                    || preview_window::current_id(cx).as_deref() == Some(id.as_str());
                if still_targeting {
                    this.open_preview_if_ready(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A row thumbnail gained or lost the pointer.
    ///
    /// Opens the standalone floating preview window beside the panel so moving
    /// the pointer vertically across neighboring rows is never blocked.
    pub(crate) fn thumb_hovered(
        &mut self,
        id: String,
        anchor: Option<gpui::Bounds<gpui::Pixels>>,
        hovered: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            let Some(anchor) = anchor else {
                return;
            };
            let panel_bounds = window.window_bounds().get_bounds();
            let display = window.display(cx).or_else(|| cx.primary_display());
            let visible_bounds = display
                .as_ref()
                .map(|display| display.visible_bounds())
                .unwrap_or(panel_bounds);
            let display_id = display.map(|display| display.id());

            self.preview_generation = self.preview_generation.wrapping_add(1);
            let generation = self.preview_generation;
            let already_open = preview_window::is_open(cx);
            self.hovered_thumb = Some(HoveredThumb {
                id: id.clone(),
                anchor,
                panel_bounds,
                visible_bounds,
                display_id,
            });
            self.preview_intent_ready = already_open;
            self.ensure_detail_image(id, cx);

            if already_open {
                self.open_preview_if_ready(cx);
            } else {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(PREVIEW_OPEN_DELAY).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.preview_generation == generation && this.hovered_thumb.is_some() {
                            this.preview_intent_ready = true;
                            this.open_preview_if_ready(cx);
                        }
                    });
                })
                .detach();
            }
        } else if self
            .hovered_thumb
            .as_ref()
            .is_some_and(|thumb| thumb.id == id)
        {
            self.hovered_thumb = None;
            self.preview_intent_ready = false;
            self.schedule_preview_close(PREVIEW_LEAVE_THUMB_DELAY, cx);
        }
    }

    /// Pointer moved onto a non-image row: immediately dismiss any floating
    /// image preview so browsing text rows never lingers an unrelated picture.
    pub(crate) fn non_image_row_hovered(&mut self, cx: &mut Context<Self>) {
        self.hovered_thumb = None;
        self.preview_intent_ready = false;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        if !preview_window::is_hovered(cx) {
            preview_window::close(cx);
        }
    }

    fn cancel_image_preview(&mut self, cx: &mut Context<Self>) {
        self.hovered_thumb = None;
        self.preview_intent_ready = false;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        preview_window::close(cx);
    }

    fn schedule_preview_close(&mut self, delay: std::time::Duration, cx: &mut Context<Self>) {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        let generation = self.preview_generation;
        if !preview_window::is_open(cx) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                if this.preview_generation == generation
                    && this.hovered_thumb.is_none()
                    && !preview_window::is_hovered(cx)
                {
                    preview_window::close(cx);
                }
            });
        })
        .detach();
    }

    fn open_preview_if_ready(&mut self, cx: &mut Context<Self>) {
        let Some(hovered) = self.hovered_thumb.clone() else {
            return;
        };
        let Some((fit, fit_w, fit_h)) = self.preview_images.get(&hovered.id).cloned().flatten()
        else {
            // Still decoding on the background thread; `ensure_detail_image`
            // will call back once the full image is ready.
            return;
        };
        let detail_entry = self.detail_images.get(&hovered.id).cloned().flatten();
        let (native_w, native_h) = detail_entry
            .as_ref()
            .map(|(_, w, h)| (*w, *h))
            .unwrap_or((fit_w, fit_h));
        let layout = zoom::preview_window_layout(
            hovered.panel_bounds,
            PANEL_MARGIN,
            hovered.anchor,
            (native_w, native_h),
            hovered.visible_bounds,
        );

        let panel_handle = cx.entity().downgrade();
        let on_leave: Arc<dyn Fn(&mut App)> = Arc::new(move |cx: &mut App| {
            if let Some(panel) = panel_handle.upgrade() {
                panel.update(cx, |panel, cx| {
                    panel.schedule_preview_close(PREVIEW_LEAVE_WINDOW_DELAY, cx);
                });
            } else {
                preview_window::close(cx);
            }
        });

        preview_window::show(
            preview_window::PreviewRequest {
                id: hovered.id,
                fit,
                detail: detail_entry.map(|(render, _, _)| render),
                native_size: (
                    native_w.round().max(1.0) as u32,
                    native_h.round().max(1.0) as u32,
                ),
                layout,
                display_id: hovered.display_id,
                history: self.history.clone(),
                on_leave,
            },
            cx,
        );
    }

    /// Decodes the selected entry's picture once and keeps it for repaints.
    /// Adds or removes one entry from the ⌘-clicked set.
    fn toggle_checked(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(index) = self.checked.iter().position(|existing| existing == &id) {
            self.checked.remove(index);
        } else {
            self.checked.push(id);
        }
        self.sync_checked(cx);
        cx.notify();
    }

    /// Mirrors the panel's picked set into the list delegate, which draws the
    /// order badges.
    pub(crate) fn sync_checked(&mut self, cx: &mut Context<Self>) {
        let checked = self.checked.clone();
        self.list.update(cx, |state, cx| {
            state.delegate_mut().checked = checked;
            cx.notify();
        });
    }

    /// Warms the app-icon cache off the paint path: a paint that asks AppKit for
    /// an icon re-enters the list and aborts.
    pub(crate) fn load_app_icons(&mut self, cx: &mut Context<Self>) {
        let apps: Vec<String> = self
            .all_items
            .iter()
            .filter_map(|item| item.application.clone())
            .filter(|app| !app.is_empty())
            .collect();
        icons::preload(apps.iter().map(String::as_str));
        cx.notify();
    }

    /// Decodes row thumbnails for image entries, off the paint path.
    pub(crate) fn load_row_images(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .all_items
            .iter()
            .filter(|item| matches!(rows::row_kind(item), rows::RowKind::Image))
            .map(|item| item.id.clone())
            .take(60)
            .collect();
        let mut loaded_any = false;
        for id in ids {
            if icons::has_thumb(&id) {
                continue;
            }
            let thumb = self
                .history
                .contents(id.clone())
                .ok()
                .and_then(|contents| {
                    contents
                        .into_iter()
                        .find(|content| content.content_type == "public.png")
                })
                .and_then(|content| content.value)
                .and_then(|bytes| icons::png_to_render_image(&bytes, 340));
            icons::store_thumb(&id, thumb);
            loaded_any = true;
        }
        if loaded_any {
            cx.notify();
        }
    }

    pub(crate) fn load_preview_image(&mut self, _cx: &mut Context<Self>) {
        let Some(item) = self
            .selected_item()
            .or_else(|| self.all_items.first().cloned())
        else {
            return;
        };
        if !matches!(rows::row_kind(&item), rows::RowKind::Image) {
            return;
        }
        if self.preview_images.contains_key(&item.id) {
            return;
        }
        // Keep the cache from growing without bound while scrolling a long list.
        if self.preview_images.len() > 32 {
            self.preview_images.clear();
        }
        let decoded = self
            .history
            .contents(item.id.clone())
            .ok()
            .and_then(|contents| {
                contents
                    .into_iter()
                    .find(|content| content.content_type == "public.png")
            })
            .and_then(|content| content.value)
            .and_then(|bytes| icons::png_to_render_image(&bytes, zoom::PREVIEW_FIT_MAX_WIDTH));
        self.preview_images.insert(item.id.clone(), decoded);
    }

    fn render_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let width = self.settings.preview_width as f32;
        let selected = self.selected_item();
        let now = Utc::now().timestamp_millis();
        let lines = selected
            .as_ref()
            .map(|item| rows::preview_lines(item, now, 600))
            .unwrap_or_default();

        let image = self.preview_image(cx);
        v_flex()
            .w(px(width))
            .h_full()
            .gap_2()
            .px_3()
            .py_2()
            .border_l_1()
            .border_color(gpui::black().opacity(0.08))
            .children(image)
            .children(lines.is_empty().then(|| {
                div()
                    .text_sm()
                    .text_color(gpui::black().opacity(0.4))
                    .child("选中一条以预览")
                    .into_any_element()
            }))
            .children(
                lines
                    .into_iter()
                    .enumerate()
                    .map(|(index, line)| {
                        let mut row = div().child(line);
                        // The first line is the content, the second its source.
                        if index == 0 {
                            row = row.text_sm();
                        } else {
                            row = row.text_xs().text_color(gpui::black().opacity(0.5));
                        }
                        row.into_any_element()
                    })
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    }
}

impl HistoryPanel {
    /// One icon per application that appears in the history; clicking filters the
    /// list and clicking the same icon again clears the filter.
    fn render_app_filter(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let apps = self.source_apps();
        if apps.len() < 2 {
            return None;
        }
        let active = self.active_app.clone();
        let mut bar = h_flex().w_full().gap_1().px_3().pb_2().items_center();

        for app in apps.into_iter().take(8) {
            // The same cached bundle icon the rows draw, with the letter badge as
            // the fallback when AppKit cannot supply one.
            let icon = match icons::cached_icon(&app) {
                Some(render) => img(render)
                    .size(px(18.0))
                    .rounded(px(4.0))
                    .into_any_element(),
                None => {
                    let (initial, (red, green, blue)) = rows::app_badge(&app);
                    div()
                        .size(px(18.0))
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(10.0))
                        .text_color(gpui::white())
                        .bg(gpui::rgb(
                            (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue),
                        ))
                        .child(initial)
                        .into_any_element()
                }
            };

            let selected = active.as_deref() == Some(app.as_str());
            let dimmed = active.is_some() && !selected;
            let target = app.clone();
            let app_name = icons::app_name(&app);
            let mut button = div()
                .id(SharedString::from(format!("app-filter-{app}")))
                .p(px(2.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(app_name.clone()).build(window, cx)
                })
                .child(icon);
            button = if selected {
                button
                    .bg(gpui::rgb(0x0A84FF).opacity(0.20))
                    .border_1()
                    .border_color(gpui::rgb(0x0A84FF).opacity(0.80))
            } else if dimmed {
                // The SwiftUI bar fades the apps that are not filtering.
                button.opacity(0.45)
            } else {
                button.hover(|style| style.bg(gpui::black().opacity(0.08)))
            };
            bar = bar.child(button.on_click(cx.listener(move |this, _, _, cx| {
                this.active_app = if this.active_app.as_deref() == Some(target.as_str()) {
                    None
                } else {
                    Some(target.clone())
                };
                this.refresh(cx);
                cx.notify();
            })));
        }

        Some(bar.into_any_element())
    }
}

impl HistoryPanel {
    /// Panel size for the current content, following the macOS rule: the window
    /// grows with the list but never past the configured height.
    fn desired_size(&self) -> gpui::Size<gpui::Pixels> {
        let rows = self.visible_rows() as f32;
        let footer = if self.settings.show_footer {
            FOOTER_HEIGHT
        } else {
            0.0
        };
        let search = if self.settings.show_search {
            SEARCH_BAR_HEIGHT
        } else {
            0.0
        };
        // Chrome around the list: top brand bar, segmented tab bar, embedded
        // search bar, app filter, and single-row footer.
        let chrome = TOP_BAR_HEIGHT
            + TAB_BAR_HEIGHT
            + search
            + if self.source_apps().len() >= 2 {
                APP_FILTER_HEIGHT
            } else {
                0.0
            }
            + footer;
        let content = rows * ROW_PITCH + chrome;
        let min_height = (TOP_BAR_HEIGHT + TAB_BAR_HEIGHT + footer + 220.0).max(320.0);
        let max_height = self.settings.window_height.max(min_height as f64) as f32;
        let height = content.clamp(min_height, max_height);
        let width = if self.preview_open && self.active_tab == PanelTab::Clipboard {
            self.settings.window_width + self.settings.preview_width
        } else {
            self.settings.window_width
        };
        size(
            px(width as f32 + TIMELINE_RAIL_WIDTH + PANEL_MARGIN * 2.0),
            px(height + PANEL_MARGIN * 2.0),
        )
    }

    fn visible_rows(&self) -> usize {
        self.all_items
            .len()
            .min(self.settings.window_height.max(1.0) as usize)
    }

    /// Top bar matching the `magpie` popup: brand icon + title on the left,
    /// optional update pill + `↻` / `↗` / `⚙` icon buttons on the right.
    fn render_top_bar(
        &self,
        update_pill: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut left = h_flex().items_center().gap_2().flex_1().min_w(px(0.0));
        if let Some(icon) = tabs::brand_icon() {
            left = left.child(img(icon).size(px(18.0)).rounded(px(4.0)));
        }
        if self.settings.show_title {
            left = left.child(
                div()
                    .text_size(px(14.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(gpui::rgb(tabs::INK_PRIMARY))
                    .child(SharedString::from("Manis Pocket")),
            );
        }

        let current_tab = self.active_tab;
        let mut actions = h_flex().items_center().gap_1().flex_shrink_0();
        if let Some(pill) = update_pill {
            actions = actions.child(pill);
        }
        actions = actions.child(tabs::header_icon_button(
            "top-refresh",
            gpui_kit::assets::IconName::RefreshCw,
            "刷新列表与设备状态",
            cx.listener(|this, _, _, cx| {
                this.reload_history(cx);
            }),
        ));
        if self.mode == PanelMode::Popup {
            actions = actions.child(tabs::header_icon_button(
                "top-popout",
                gpui_kit::assets::IconName::SquareArrowOutUpRight,
                "在独立窗口打开",
                move |_, window, cx| {
                    open_hub_window(cx, current_tab);
                    window.remove_window();
                },
            ));
        }
        actions = actions.child(tabs::header_icon_button(
            "top-settings",
            gpui_kit::assets::IconName::Settings,
            "偏好设置",
            |_, _, cx| open_settings(cx),
        ));

        h_flex()
            .w_full()
            .h(px(TOP_BAR_HEIGHT))
            .px_3p5()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left)
            .child(actions)
            .into_any_element()
    }

    /// Clipboard tab content inside the inset white card: search bar, app filter
    /// chips, left typographic timeline rail, and virtualized history list.
    fn render_clipboard_card(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .size_full()
            .children(self.settings.show_search.then(|| {
                h_flex()
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(gpui::black().opacity(0.06))
                    .child(div().pl_1().text_color(gpui::rgb(tabs::INK_SUBTLE)).child(
                        gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Search).xsmall(),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(Input::new(&self.input).appearance(false)),
                    )
                    .into_any_element()
            }))
            .children(self.render_app_filter(cx))
            .child(
                h_flex()
                    .id("history-list-with-timeline")
                    .flex_1()
                    .min_h(px(0.0))
                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                        if !*hovered
                            && !this.timeline_interaction.is_scrubbing()
                            && this.timeline_interaction.clear_hover()
                        {
                            cx.notify();
                        }
                    }))
                    .child(timeline::timeline_rail(
                        self.timeline.clone(),
                        self.scroll_handle.clone(),
                        self.timeline_interaction.clone(),
                        self.list.entity_id(),
                        cx.entity_id(),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .pl_1()
                            .pr_2()
                            .child(List::new(&self.list)),
                    ),
            )
            .into_any_element()
    }
}

impl Render for HistoryPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The floating popup hugs its content up to `window_height` on macOS/Windows.
        // On Linux (especially tiling Wayland compositors like Hyprland/Sway), the
        // compositor owns window geometry; forcing `window.resize(desired)` inside
        // render shrinks the GPUI surface smaller than the tiled slot and exposes
        // transparent wallpaper along the right/bottom edge.
        if !cfg!(target_os = "linux") && self.mode == PanelMode::Popup {
            let desired = self.desired_size();
            let current = window.viewport_size();
            if std::env::var("MANIS_POCKET_SIZE_LOG").is_ok() {
                eprintln!(
                    "[size] current={:.0}x{:.0} desired={:.0}x{:.0} preview={} rows={}",
                    current.width.as_f32(),
                    current.height.as_f32(),
                    desired.width.as_f32(),
                    desired.height.as_f32(),
                    self.preview_open,
                    self.visible_rows()
                );
            }
            if (current.height.as_f32() - desired.height.as_f32()).abs() > 0.5
                || (current.width.as_f32() - desired.width.as_f32()).abs() > 0.5
            {
                window.resize(desired);
            }
        }

        // Reading the list here used to abort: a key press notifies the list,
        // the panel re-renders, and this render ran while the list was still
        // being updated. The counts are kept instead.
        let count = self.visible_count;
        let checked = self.checked.len();
        let update_pill = self
            .updater
            .as_ref()
            .and_then(|store| updater::header_update_pill(store, cx));
        let is_popup = self.mode == PanelMode::Popup;
        let use_floating_chrome = is_popup && !cfg!(target_os = "linux");
        let show_preview = self.preview_open && self.active_tab == PanelTab::Clipboard;

        let active_card_body = match self.active_tab {
            PanelTab::Clipboard => self.render_clipboard_card(cx),
            PanelTab::Chat => {
                let kvm_status = crate::collab::kvm_status();
                chat::render_chat_tab(
                    chat::ChatViewProps {
                        snapshot: &self.device_snapshot,
                        settings: &self.settings,
                        conversations: &self.conversations,
                        active_conversation_id: self.active_conversation_id.as_deref(),
                        messages: &self.chat_messages,
                        file_shares: &self.file_shares,
                        share_port: self.history.sync_share_port(),
                        kvm_status: &kvm_status,
                        chat_info_mode: self.chat_info_mode,
                        group_draft_members: &self.group_draft_members,
                        chat_panel: self.chat_panel,
                        share_draft_mode: self.share_draft_mode,
                        chat_input: &self.chat_input,
                        group_name_input: &self.group_name_input,
                        chat_list_scroll_handle: &self.chat_list_scroll_handle,
                        chat_info_scroll_handle: &self.chat_info_scroll_handle,
                        scroll_handle: &self.chat_scroll_handle,
                        status_hint: self.chat_status_hint.as_deref(),
                    },
                    cx,
                )
            }
            PanelTab::Devices => tabs::render_devices_tab(
                tabs::DevicesViewProps {
                    snapshot: &self.device_snapshot,
                    settings: &self.settings,
                    add_peer_input: &self.add_peer_input,
                    status_hint: self.device_status_hint.as_deref(),
                    scroll_handle: &self.devices_scroll_handle,
                },
                cx,
            ),
        };

        let mut shell = div()
            .v_flex()
            .size_full()
            .bg(gpui::white())
            .overflow_hidden()
            .text_color(gpui::rgb(tabs::INK_PRIMARY));
        if use_floating_chrome {
            shell = shell
                .corner_radii(gpui::Corners::all(px(10.0)))
                .border_1()
                .border_color(gpui::black().opacity(0.08))
                .shadow_lg();
        }

        let main_column = v_flex()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .child(
                v_flex()
                    .w_full()
                    .bg(gpui::rgb(tabs::HEADER_STRIP_BG))
                    .border_b_1()
                    .border_color(gpui::black().opacity(0.06))
                    .child(self.render_top_bar(update_pill, cx))
                    .child(tabs::render_tab_bar(
                        self.active_tab,
                        count,
                        self.total_chat_unread(),
                        self.device_snapshot.paired.len(),
                        self.device_snapshot.badge_count(),
                        self.device_snapshot.incoming_pending_count(),
                        cx,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .bg(gpui::white())
                    .overflow_hidden()
                    .child(active_card_body),
            )
            .children(self.settings.show_footer.then(|| {
                tabs::render_minimal_footer(
                    self.active_tab,
                    count,
                    checked,
                    &self.device_snapshot,
                    self.settings.sync_enabled,
                    cx,
                )
            }));

        let mut root = div()
            .relative()
            .flex()
            .size_full()
            // The search box keeps focus, and its single-line input binds the
            // arrow and page keys to cursor moves that do nothing on one line but
            // still swallow the key, so `on_key_down` below never saw them. The
            // capture phase runs from the root down, ahead of the input.
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MoveUp, window, cx| {
                    if this.active_tab == PanelTab::Clipboard {
                        this.move_selection(-1, window, cx);
                        cx.stop_propagation();
                    }
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MoveDown, window, cx| {
                    if this.active_tab == PanelTab::Clipboard {
                        this.move_selection(1, window, cx);
                        cx.stop_propagation();
                    }
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MovePageUp, window, cx| {
                    if this.active_tab == PanelTab::Clipboard {
                        this.move_selection(-8, window, cx);
                        cx.stop_propagation();
                    }
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MovePageDown, window, cx| {
                    if this.active_tab == PanelTab::Clipboard {
                        this.move_selection(8, window, cx);
                        cx.stop_propagation();
                    }
                },
            ))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                let modifiers = event.keystroke.modifiers;
                if std::env::var("MANIS_POCKET_KEY_LOG").is_ok() {
                    let focused = this.input.read(cx).focus_handle(cx).is_focused(window);
                    eprintln!(
                        "[key] key={key:?} char={:?} alt={} ctrl={} shift={} cmd={} input_focused={focused}",
                        event.keystroke.key_char,
                        modifiers.alt,
                        modifiers.control,
                        modifiers.shift,
                        modifiers.platform,
                    );
                }
                if modifiers.platform
                    && let Some(tab) = PanelTab::from_shortcut_key(key)
                {
                    this.set_active_tab(tab, window, cx);
                    return;
                }
                if key == "escape" {
                    if this.active_tab == PanelTab::Chat {
                        match this.chat_info_mode {
                            chat::ChatInfoMode::AddingMembers
                            | chat::ChatInfoMode::RenamingGroup => {
                                this.cancel_chat_info_submode(cx);
                                return;
                            }
                            chat::ChatInfoMode::Overview => {
                                this.close_chat_info(window, cx);
                                return;
                            }
                            chat::ChatInfoMode::Closed => {}
                        }
                        if this.chat_panel != chat::ChatComposerPanel::None {
                            this.chat_panel = chat::ChatComposerPanel::None;
                            cx.notify();
                            return;
                        }
                        if this.active_conversation_id.is_some() {
                            this.back_to_chat_list(cx);
                            return;
                        }
                    }
                    if this.mode == PanelMode::Popup {
                        window.remove_window();
                    }
                } else if modifiers.platform && key == "," {
                    open_settings(cx);
                } else if modifiers.platform && key == "q" {
                    cx.quit();
                } else if this.active_tab == PanelTab::Clipboard {
                    if key == "down" {
                        this.move_selection(1, window, cx);
                    } else if key == "up" {
                        this.move_selection(-1, window, cx);
                    } else if key == "pageup" {
                        this.move_selection(-8, window, cx);
                    } else if key == "pagedown" {
                        this.move_selection(8, window, cx);
                    } else if key == "home" {
                        this.move_selection(isize::MIN / 2, window, cx);
                    } else if key == "end" {
                        this.move_selection(isize::MAX / 2, window, cx);
                    } else if key == "enter" {
                        this.confirm_selection(window, cx);
                    } else if modifiers.alt && key == "p" {
                        // ⌥P toggles the pin (`KeyboardShortcuts_pin` = option + P).
                        this.toggle_pin_selected(cx);
                    } else if modifiers.control && key == "space" {
                        // ⌃Space toggles the preview (`KeyboardShortcuts_togglePreview`).
                        this.toggle_preview(cx);
                    } else if modifiers.alt && (key == "backspace" || key == "delete") {
                        // ⌥⌫ deletes (`KeyboardShortcuts_delete` = option + delete).
                        this.delete_selected(cx);
                    }
                }
            }));

        if use_floating_chrome {
            // Room for the card's shadow; the window itself is transparent so
            // the rounded corners actually show the desktop behind them.
            root = root.p_2();
        }

        root.child(
            shell.child(
                h_flex()
                    .size_full()
                    .child(main_column)
                    .children(show_preview.then(|| self.render_preview(cx))),
            ),
        )
    }
}

/// Reads paired peers from SQLite and combines them with live mDNS / pairing state.
fn load_device_snapshot(history: &HistoryManager) -> tabs::DeviceSnapshot {
    let paired = history
        .get_paired_peers()
        .iter()
        .filter_map(|line| peers::PairedPeer::from_json(line))
        .collect();
    tabs::DeviceSnapshot::from_parts(
        paired,
        sync_runtime::discovered_peers(),
        sync_runtime::pending_pairings(),
        sync_runtime::status(),
    )
}

/// Maps the `searchMode` setting onto the core's search mode.
fn search_mode(value: &str) -> SearchMode {
    match value {
        "fuzzy" => SearchMode::Fuzzy,
        "regexp" => SearchMode::Regexp,
        "mixed" => SearchMode::Mixed,
        _ => SearchMode::Exact,
    }
}

/// Writes an entry's payload back to the system clipboard.
///
/// Text first: it is what almost every entry carries. Image copy needs a PNG
/// decode and arrives with the preview work.
pub(crate) fn copy_entry_to_clipboard(history: &HistoryManager, id: &str) -> bool {
    let Ok(contents) = history.contents(id.to_string()) else {
        return false;
    };
    // File lists go back as file URLs; without this branch a copied file would
    // come back as the plain path text.
    if let Some(files) = contents
        .iter()
        .find(|content| content.content_type == "public.file-url")
    {
        return crate::clipboard::apply_remote(files);
    }

    // Images come back as PNG; text is the common case and is tried first.
    if let Some(png) = contents
        .iter()
        .find(|content| content.content_type == "public.png")
        .and_then(|content| content.value.as_ref())
    {
        return icons::write_png_to_pasteboard(png);
    }

    let Some(text) = contents
        .iter()
        .find(|content| {
            matches!(
                content.content_type.as_str(),
                "public.utf8-plain-text" | "text/plain" | "text/plain;charset=utf-8"
            )
        })
        .and_then(|content| content.value.as_ref())
        .and_then(|value| String::from_utf8(value.clone()).ok())
    else {
        return false;
    };
    // Not `arboard`: on Wayland only the focused client may own the selection and
    // the panel's process is often not focused, so the write silently failed and
    // clicking a row did nothing. `write_text` goes through `wl-copy`, the same
    // helper the sync engine uses.
    crate::clipboard::write_text(&text)
}
