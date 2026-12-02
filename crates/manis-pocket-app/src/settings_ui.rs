//! The settings window.
//!
//! The SwiftUI build has seven panes — General, Appearance, Pins, Ignore,
//! Storage, Advanced, Sync — that are all built from the same shape: a section
//! header plus rows of switches and pickers. This mirrors that shell and wires
//! the rows whose values the core already understands; panes whose features have
//! no implementation yet say so instead of showing dead controls.

use gpui::{
    AnyElement, App, Context, InteractiveElement, IntoElement, SharedString, Window, div, px,
};
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::Sizable;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::*;

use manis_pocket_core::history::HistoryManager;
use std::sync::Arc;

use crate::settings::Settings;
use crate::updater::{self, UpdateStore};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    General,
    Appearance,
    Pins,
    Ignore,
    Storage,
    Advanced,
    Sync,
    Updates,
}

impl Pane {
    /// Stable identifier used by the settings file and the pane test hook.
    fn key(self) -> &'static str {
        match self {
            Pane::General => "general",
            Pane::Appearance => "appearance",
            Pane::Pins => "pins",
            Pane::Ignore => "ignore",
            Pane::Storage => "storage",
            Pane::Advanced => "advanced",
            Pane::Sync => "sync",
            Pane::Updates => "updates",
        }
    }

    const ALL: [Pane; 8] = [
        Pane::General,
        Pane::Appearance,
        Pane::Pins,
        Pane::Ignore,
        Pane::Storage,
        Pane::Advanced,
        Pane::Sync,
        Pane::Updates,
    ];

    fn title(self) -> &'static str {
        match self {
            Pane::General => "通用",
            Pane::Appearance => "外观",
            Pane::Pins => "固定",
            Pane::Ignore => "忽略",
            Pane::Storage => "存储",
            Pane::Advanced => "高级",
            Pane::Sync => "同步",
            Pane::Updates => "关于与更新",
        }
    }
}

pub struct SettingsView {
    settings: Settings,
    /// Where the settings file lives; every change is written immediately, as
    /// the SwiftUI build does with UserDefaults.
    database_path: String,
    /// Used by the devices pane to list paired peers.
    history: Arc<HistoryManager>,
    pane: Pane,
    /// Shared app updater state for the About & Updates pane and sidebar badge.
    updater: Option<gpui::Entity<UpdateStore>>,
    /// Editable local device name shown to nearby and paired peers.
    device_name_input: gpui::Entity<InputState>,
    device_name_hint: Option<String>,
    /// Optional WebRTC STUN/TURN relay inputs for cross-NAT screen sharing.
    stun_url_input: gpui::Entity<InputState>,
    turn_url_input: gpui::Entity<InputState>,
    turn_user_input: gpui::Entity<InputState>,
    turn_pass_input: gpui::Entity<InputState>,
    ice_hint: Option<String>,
    /// Diagnostic-only field: lets the same input component be tried in a normal
    /// window, which tells apart "the panel window" from "the text element".
    probe: Option<gpui::Entity<InputState>>,
}

impl SettingsView {
    pub fn new(
        database_path: String,
        history: Arc<HistoryManager>,
        initial_pane: Option<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Settings::load(&database_path);
        let initial_name = settings.sync_device_name.clone();
        let initial_ice = crate::webrtc_screen::ScreenShareIceConfig::load(&settings);
        let device_name_input = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder(SharedString::from("输入本机设备名称"));
            input.set_value(SharedString::from(initial_name), window, cx);
            input
        });
        let stun_url_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(SharedString::from(
                "可选，例如 stun:stun.cloudflare.com:3478",
            ));
            if !initial_ice.stun_url.is_empty() {
                input.set_value(SharedString::from(initial_ice.stun_url.clone()), window, cx);
            }
            input
        });
        let turn_url_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder(SharedString::from("可选，例如 turn:relay.example.com:3478"));
            if !initial_ice.turn_url.is_empty() {
                input.set_value(SharedString::from(initial_ice.turn_url.clone()), window, cx);
            }
            input
        });
        let turn_user_input = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder(SharedString::from("TURN 用户名（可选）"));
            if !initial_ice.turn_username.is_empty() {
                input.set_value(
                    SharedString::from(initial_ice.turn_username.clone()),
                    window,
                    cx,
                );
            }
            input
        });
        let turn_pass_input = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder(SharedString::from("TURN 密码（可选）"));
            if !initial_ice.turn_credential.is_empty() {
                input.set_value(
                    SharedString::from(initial_ice.turn_credential.clone()),
                    window,
                    cx,
                );
            }
            input
        });
        cx.subscribe_in(
            &device_name_input,
            window,
            |this: &mut Self, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_device_name(cx);
                }
            },
        )
        .detach();
        let probe = std::env::var("MANIS_POCKET_IME_PROBE")
            .ok()
            .map(|_| cx.new(|cx| InputState::new(window, cx).placeholder("IME test")));
        let pane = initial_pane
            .or_else(|| {
                std::env::var("MANIS_POCKET_PANE")
                    .ok()
                    .and_then(|name| Pane::ALL.into_iter().find(|pane| pane.key() == name))
            })
            .unwrap_or(Pane::General);
        let updater = updater::entity(cx);
        if let Some(store) = &updater {
            cx.observe(store, |_, _, cx| cx.notify()).detach();
            if pane == Pane::Updates {
                store.update(cx, |updater, cx| updater.maybe_auto_check(cx));
            }
        }
        Self {
            settings,
            database_path,
            history,
            pane,
            updater,
            device_name_input,
            device_name_hint: None,
            stun_url_input,
            turn_url_input,
            turn_user_input,
            turn_pass_input,
            ice_hint: None,
            probe,
        }
    }

    fn save(&self) {
        self.settings.save(&self.database_path);
    }

    fn save_ice_config(&mut self, cx: &mut Context<Self>) {
        let cfg = crate::webrtc_screen::ScreenShareIceConfig {
            stun_url: self.stun_url_input.read(cx).value().trim().to_string(),
            turn_url: self.turn_url_input.read(cx).value().trim().to_string(),
            turn_username: self.turn_user_input.read(cx).value().trim().to_string(),
            turn_credential: self.turn_pass_input.read(cx).value().trim().to_string(),
        };
        cfg.save(&mut self.settings, &self.database_path);
        self.ice_hint = Some(format!("已保存：{}", cfg.summary_label()));
        cx.notify();
    }

    fn clear_ice_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stun_url_input.update(cx, |input, cx| {
            input.set_value(SharedString::from(""), window, cx)
        });
        self.turn_url_input.update(cx, |input, cx| {
            input.set_value(SharedString::from(""), window, cx)
        });
        self.turn_user_input.update(cx, |input, cx| {
            input.set_value(SharedString::from(""), window, cx)
        });
        self.turn_pass_input.update(cx, |input, cx| {
            input.set_value(SharedString::from(""), window, cx)
        });
        crate::webrtc_screen::ScreenShareIceConfig::default()
            .save(&mut self.settings, &self.database_path);
        self.ice_hint = Some("已恢复纯局域网直连（无中转）".to_string());
        cx.notify();
    }

    fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let raw = self.device_name_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            self.device_name_hint = Some("设备名称不能为空".to_string());
            cx.notify();
            return;
        }
        let trimmed: String = raw.chars().take(64).collect();
        if trimmed == self.settings.sync_device_name {
            self.device_name_hint = Some("名称未变化".to_string());
            cx.notify();
            return;
        }
        self.settings.sync_device_name = trimmed;
        self.save();
        crate::sync_runtime::restart(self.history.clone(), &self.settings);
        self.device_name_hint = Some("已保存，正在向附近设备广播新名称".to_string());
        cx.notify();
    }

    pub fn set_pane(&mut self, pane: Pane, cx: &mut Context<Self>) {
        self.pane = pane;
        if pane == Pane::Updates
            && let Some(store) = &self.updater
        {
            store.update(cx, |updater, cx| updater.maybe_auto_check(cx));
        }
        cx.notify();
    }
}

/// A labelled row whose control is a row of small segmented buttons.
///
/// `set` is a plain function pointer so the same value can be captured by several
/// click handlers without cloning.
fn pick_row(
    id: &'static str,
    label: &'static str,
    options: &'static [(&'static str, &'static str)],
    current: &str,
    set: fn(&mut Settings, &str),
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let mut picker = h_flex().gap_1().flex_shrink_0();
    for (value, text) in options {
        let chosen = current == *value;
        let mut button = div()
            .id(SharedString::from(format!("{id}-{value}")))
            .px_1p5()
            .py_0p5()
            .rounded(px(4.0))
            .text_xs()
            .whitespace_nowrap()
            .cursor_pointer();
        button = if chosen {
            button
                .bg(gpui::rgb(0x0A84FF))
                .text_color(gpui::rgb(0xFF_FFFF))
        } else {
            button
                .bg(gpui::black().opacity(0.05))
                .hover(|style| style.bg(gpui::black().opacity(0.1)))
        };
        let value = *value;
        picker = picker.child(
            button
                .child(*text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    set(&mut this.settings, value);
                    this.save();
                    apply_live(&this.settings);
                    cx.notify();
                })),
        );
    }
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_3()
        .py_1p5()
        .child(div().text_sm().child(label))
        .child(picker)
        .into_any_element()
}

/// Settings that take effect without a restart. The rest are read when the
/// window, the tray or the engine is built.
fn apply_live(settings: &Settings) {
    // A missing status item is not a failure: the tray may be turned off.
    let _ = crate::tray::set_icon(&settings.menu_icon);
}

/// A labelled row whose control is arbitrary.
fn label_row(label: &'static str, control: AnyElement) -> AnyElement {
    h_flex()
        .w_full()
        .justify_between()
        .py_1p5()
        .child(div().text_sm().child(label))
        .child(control)
        .into_any_element()
}

/// One labelled row with a switch on the right.
fn switch_row(
    id: &'static str,
    label: &'static str,
    checked: bool,
    on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    h_flex()
        .w_full()
        .justify_between()
        .py_1p5()
        .child(div().text_sm().child(label))
        .child(Switch::new(id).checked(checked).on_click(on_change))
        .into_any_element()
}

fn section(title: &'static str, rows: Vec<AnyElement>) -> AnyElement {
    v_flex()
        .w_full()
        .gap_1()
        .pb_4()
        .child(
            div()
                .text_xs()
                .text_color(gpui::black().opacity(0.45))
                .child(title),
        )
        .children(rows)
        .into_any_element()
}

/// A small caption that starts a group of related controls.
fn group_label(text: &'static str) -> AnyElement {
    v_flex()
        .w_full()
        .gap_0p5()
        .pt_1()
        .child(
            div()
                .text_xs()
                .text_color(gpui::black().opacity(0.45))
                .child(text),
        )
        .child(div().w_full().h(px(1.0)).bg(gpui::black().opacity(0.08)))
        .into_any_element()
}

fn note(text: impl Into<SharedString>) -> AnyElement {
    let text: SharedString = text.into();
    div()
        .w_full()
        .text_sm()
        .text_color(gpui::black().opacity(0.5))
        .child(text)
        .into_any_element()
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let update_badge = self
            .updater
            .as_ref()
            .and_then(|store| store.read(cx).badge_version().map(str::to_owned));

        let sidebar = div()
            .w(px(160.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .child(
                v_flex()
                    .w_full()
                    .items_start()
                    .gap_0p5()
                    .p_2()
                    .children(Pane::ALL.map(|pane| {
                        let mut row = h_flex()
                            .id(SharedString::from(pane.title()))
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer();
                        if self.pane == pane {
                            row = row.bg(gpui::black().opacity(0.08));
                        }
                        let badge = (pane == Pane::Updates)
                            .then(|| update_badge.clone())
                            .flatten();
                        row.hover(|row| row.bg(gpui::black().opacity(0.04)))
                            .on_click(cx.listener(move |this, _, _, cx| this.set_pane(pane, cx)))
                            .child(pane.title())
                            .children(badge.map(|version| {
                                div()
                                    .px_1p5()
                                    .py(px(1.0))
                                    .rounded_full()
                                    .bg(gpui::rgb(0x0A84FF).opacity(0.14))
                                    .text_color(gpui::rgb(0x0A84FF))
                                    .text_xs()
                                    .child(version)
                            }))
                    }))
                    .overflow_y_scrollbar()
                    .id("settings-sidebar"),
            );

        let content = self.render_pane(cx);

        h_flex()
            .size_full()
            .items_start()
            .bg(gpui::white())
            .text_color(gpui::black())
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .w_full()
                            .px_4()
                            .py_3()
                            .child(content)
                            .overflow_y_scrollbar()
                            .id(("settings-content", self.pane as usize)),
                    ),
            )
    }
}

impl SettingsView {
    fn render_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows: Vec<AnyElement> = Vec::new();
        match self.pane {
            Pane::General => {
                if let Some(probe) = &self.probe {
                    rows.push(Input::new(probe).appearance(false).into_any_element());
                }
                rows.push(group_label("搜索"));
                rows.push(pick_row(
                    "search-mode",
                    "搜索方式",
                    &[
                        ("exact", "精确"),
                        ("fuzzy", "模糊"),
                        ("regexp", "正则"),
                        ("mixed", "混合"),
                    ],
                    &self.settings.search_mode,
                    |settings, value| settings.search_mode = value.to_string(),
                    cx,
                ));
                rows.push(group_label("行为"));
                rows.push(switch_row(
                    "paste-by-default",
                    "选中即粘贴",
                    self.settings.paste_by_default,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.paste_by_default = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                // Auto-paste silently does nothing without the permission, so say
                // so and offer the shortcut to grant it.
                if self.settings.paste_by_default && !crate::clipboard::paste_permission() {
                    rows.push(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .py_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(gpui::rgb(0xB4_5F06))
                                    .child("自动粘贴需要辅助功能权限"),
                            )
                            .child(
                                div()
                                    .id("grant-paste-permission")
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(4.0))
                                    .bg(gpui::rgb(0x0A84FF))
                                    .text_color(gpui::white())
                                    .text_xs()
                                    .cursor_pointer()
                                    .child("去授权")
                                    .on_click(cx.listener(|_, _, _, _cx| {
                                        crate::clipboard::open_paste_permission_settings();
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                rows.push(group_label("界面"));
                rows.push(switch_row(
                    "show-footer",
                    "显示底部信息栏",
                    self.settings.show_footer,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.show_footer = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
            }
            Pane::Appearance => {
                rows.push(group_label("窗口"));
                rows.push(pick_row(
                    "popup-position",
                    "面板位置",
                    &[("statusItem", "菜单栏图标下方"), ("center", "屏幕中央")],
                    effective_popup_position(&self.settings.popup_position),
                    |settings, value| settings.popup_position = value.to_string(),
                    cx,
                ));
                rows.push(pick_row(
                    "pins-position",
                    "固定项位置",
                    &[("top", "顶部"), ("bottom", "底部")],
                    &self.settings.pins_position,
                    |settings, value| settings.pins_position = value.to_string(),
                    cx,
                ));
                rows.push(pick_row(
                    "highlight-match",
                    "匹配高亮",
                    &[("bold", "加粗"), ("background", "底色")],
                    &self.settings.highlight_match,
                    |settings, value| settings.highlight_match = value.to_string(),
                    cx,
                ));
                rows.push(group_label("面板内容"));
                rows.push(switch_row(
                    "show-search",
                    "显示搜索框",
                    self.settings.show_search,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.show_search = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                rows.push(switch_row(
                    "show-title",
                    "在搜索框前显示应用名",
                    self.settings.show_title,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.show_title = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                rows.push(switch_row(
                    "show-application-icons",
                    "显示应用程序图标",
                    self.settings.show_application_icons,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.show_application_icons = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                rows.push(switch_row(
                    "show-special-symbols",
                    "显示特殊符号（空格/换行）",
                    self.settings.show_special_symbols,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.show_special_symbols = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                rows.push(group_label("菜单栏"));
                rows.push(pick_row(
                    "menu-icon",
                    "图标",
                    &[
                        ("manispocket", "剪贴板"),
                        ("clipboard", "剪贴夹"),
                        ("scissors", "剪刀"),
                        ("paperclip", "回形针"),
                    ],
                    &self.settings.menu_icon,
                    |settings, value| settings.menu_icon = value.to_string(),
                    cx,
                ));
                rows.push(switch_row(
                    "show-in-status-bar",
                    "显示菜单栏图标",
                    self.settings.show_in_status_bar,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.show_in_status_bar = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                rows.push(note(format!(
                    "面板尺寸 {}×{}（窗口宽高，单位 pt）",
                    self.settings.window_width, self.settings.window_height
                )));
                #[cfg(target_os = "linux")]
                rows.push(note("Wayland 下面板位置由合成器决定，需要用 windowrule"));
            }
            Pane::Pins => {
                rows.push(note("⌥P 固定 / 取消固定当前条目".to_string()));
                rows.push(note("固定后的条目显示在列表最前，并带字母标记".to_string()));
                rows.push(pick_row(
                    "pins-position-pins",
                    "固定项位置",
                    &[("top", "顶部"), ("bottom", "底部")],
                    &self.settings.pins_position,
                    |settings, value| settings.pins_position = value.to_string(),
                    cx,
                ));
            }
            Pane::Ignore => {
                rows.push(switch_row(
                    "ignore-allowlist",
                    "仅记录下列应用",
                    self.settings.ignore_all_apps_except_listed,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.ignore_all_apps_except_listed = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                rows.push(note(if self.settings.ignored_apps.is_empty() {
                    "未被忽略的应用".to_string()
                } else {
                    format!("应用清单 {} 项", self.settings.ignored_apps.len())
                }));
                for app in &self.settings.ignored_apps {
                    rows.push(
                        div()
                            .text_xs()
                            .text_color(gpui::black().opacity(0.55))
                            .child(app.clone())
                            .into_any_element(),
                    );
                }
                rows.push(note(if self.settings.ignore_regexp.is_empty() {
                    "未设置忽略正则".to_string()
                } else {
                    format!("忽略正则 {} 条", self.settings.ignore_regexp.len())
                }));
                for pattern in &self.settings.ignore_regexp {
                    rows.push(
                        div()
                            .text_xs()
                            .text_color(gpui::black().opacity(0.55))
                            .child(pattern.clone())
                            .into_any_element(),
                    );
                }
                rows.push(note(
                    "在设置文件中编辑 ignoredApps / ignoreRegexp，每行一条",
                ));
            }
            Pane::Storage => {
                rows.push(group_label("列表"));
                rows.push(pick_row(
                    "sort-by",
                    "排序方式",
                    &[
                        ("lastCopiedAt", "上次复制"),
                        ("firstCopiedAt", "首次复制"),
                        ("numberOfCopies", "复制次数"),
                    ],
                    &self.settings.sort_by,
                    |settings, value| settings.sort_by = value.to_string(),
                    cx,
                ));
                rows.push(group_label("容量"));
                rows.push(switch_row(
                    "unlimited-history",
                    "无限历史记录",
                    self.settings.unlimited_history,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.unlimited_history = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                let step = |delta: i64| {
                    move |this: &mut SettingsView,
                          _: &gpui::ClickEvent,
                          _: &mut Window,
                          cx: &mut Context<SettingsView>| {
                        let next = (this.settings.history_size + delta).clamp(1, 9999);
                        this.settings.history_size = next;
                        this.save();
                        cx.notify();
                    }
                };
                rows.push(label_row(
                    "保留条数",
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .id("size-minus")
                                .px_2()
                                .rounded(px(4.0))
                                .bg(gpui::black().opacity(0.05))
                                .cursor_pointer()
                                .child("-100")
                                .on_click(cx.listener(step(-100))),
                        )
                        .child(
                            div()
                                .text_sm()
                                .child(format!("{}", self.settings.history_size)),
                        )
                        .child(
                            div()
                                .id("size-plus")
                                .px_2()
                                .rounded(px(4.0))
                                .bg(gpui::black().opacity(0.05))
                                .cursor_pointer()
                                .child("+100")
                                .on_click(cx.listener(step(100))),
                        )
                        .into_any_element(),
                ));
                rows.push(group_label("保存内容"));
                rows.push(switch_row(
                    "save-images",
                    "保存图像",
                    self.settings.save_images,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.save_images = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                rows.push(switch_row(
                    "save-text",
                    "保存文本",
                    self.settings.save_text,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.save_text = *checked;
                        this.save();
                        cx.notify();
                    }),
                ));
                let size = std::fs::metadata(&self.database_path)
                    .map(|meta| format!("{:.1} MB", meta.len() as f64 / (1024.0 * 1024.0)))
                    .unwrap_or_else(|_| "未知".to_string());
                rows.push(note(format!("数据库占用：{size}")));
            }
            Pane::Advanced => {
                rows.push(note(format!("数据库：{}", self.database_path)));
                rows.push(note(format!("设备名：{}", self.settings.sync_device_name)));
                rows.push(note("降低上限后，会在下次复制时裁掉最旧的未固定条目"));
                rows.push(note(format!(
                    "历史上限：{}（当前库共 {} 条）",
                    self.settings.history_size,
                    self.history
                        .load_metadata()
                        .map(|items| items.len())
                        .unwrap_or(0)
                )));
                rows.push(note("文件按路径保存，不保存文件本身的内容"));
            }
            Pane::Sync => {
                rows.push(switch_row(
                    "sync-enabled",
                    "启用同步",
                    self.settings.sync_enabled,
                    cx.listener(|this, checked, _, cx| {
                        this.settings.sync_enabled = *checked;
                        this.save();
                        crate::sync_runtime::sync_with_settings(
                            this.history.clone(),
                            &this.settings,
                        );
                        cx.notify();
                    }),
                ));
                // There is no switch for local-network visibility: the engine's
                // mDNS behaviour is built with the swarm, and its Start/Stop
                // commands are no-ops, so a toggle here would be a control that
                // changes nothing. Say so instead of pretending.
                rows.push(note("设备在局域网内始终可见（mDNS）"));
                rows.push(
                    v_flex()
                        .w_full()
                        .gap_1p5()
                        .child(
                            div()
                                .text_xs()
                                .text_color(gpui::black().opacity(0.6))
                                .child("本机设备名（显示在附近发现和配对列表中）"),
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
                                        .child(Input::new(&self.device_name_input).xsmall()),
                                )
                                .child(
                                    div()
                                        .id("sync-device-name-save")
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(5.0))
                                        .bg(gpui::rgb(0x0A84FF))
                                        .text_xs()
                                        .text_color(gpui::white())
                                        .cursor_pointer()
                                        .child("保存")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_device_name(cx);
                                        })),
                                ),
                        )
                        .children(self.device_name_hint.clone().map(|hint| {
                            div()
                                .text_xs()
                                .text_color(gpui::rgb(0x0A84FF))
                                .child(SharedString::from(hint))
                        }))
                        .into_any_element(),
                );
                let current_ice = crate::webrtc_screen::ScreenShareIceConfig::load(&self.settings);
                rows.push(
                    v_flex()
                        .w_full()
                        .gap_1p5()
                        .pt_2()
                        .border_t_1()
                        .border_color(gpui::black().opacity(0.08))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(gpui::black().opacity(0.8))
                                .child("屏幕共享 WebRTC 中转（可选 STUN / TURN）"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(gpui::black().opacity(0.55))
                                .child(SharedString::from(format!(
                                    "当前：{}（局域网默认直连 60 FPS，跨公网穿透可填自建 coturn）",
                                    current_ice.summary_label()
                                ))),
                        )
                        .child(Input::new(&self.stun_url_input).xsmall())
                        .child(Input::new(&self.turn_url_input).xsmall())
                        .child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .child(Input::new(&self.turn_user_input).xsmall()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .child(Input::new(&self.turn_pass_input).xsmall()),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .id("sync-ice-save")
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(5.0))
                                        .bg(gpui::rgb(0x0A84FF))
                                        .text_xs()
                                        .text_color(gpui::white())
                                        .cursor_pointer()
                                        .child("保存中转配置")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_ice_config(cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("sync-ice-clear")
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(5.0))
                                        .bg(gpui::black().opacity(0.06))
                                        .hover(|s| s.bg(gpui::black().opacity(0.12)))
                                        .text_xs()
                                        .text_color(gpui::black().opacity(0.75))
                                        .cursor_pointer()
                                        .child("恢复纯局域网")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.clear_ice_config(window, cx);
                                        })),
                                ),
                        )
                        .children(self.ice_hint.clone().map(|hint| {
                            div()
                                .text_xs()
                                .text_color(gpui::rgb(0x0A84FF))
                                .child(SharedString::from(hint))
                        }))
                        .into_any_element(),
                );
                // Whether the engine is actually running, and the last thing that
                // went wrong — otherwise a failed sync is only visible in a log.
                let status = crate::sync_runtime::status();
                if let Some(address) = status.listening.clone() {
                    rows.push(note(format!("监听：{}", short_address(&address))));
                }
                if let Some(error) = status.last_error.clone() {
                    rows.push(
                        div()
                            .text_xs()
                            .text_color(gpui::rgb(0xB3_2600))
                            .child(format!("最近错误：{error}"))
                            .into_any_element(),
                    );
                }

                // A pairing request is the one place a user has to act on a code,
                // so it comes first and states the number plainly.
                for pending in crate::sync_runtime::pending_pairings() {
                    let accept_id = SharedString::from(format!("accept-{}", pending.peer_id));
                    let reject_id = SharedString::from(format!("reject-{}", pending.peer_id));
                    let accept_peer = pending.peer_id.clone();
                    let accept_pin = pending.pin.clone();
                    let reject_peer = pending.peer_id.clone();
                    let accept_history = self.history.clone();
                    let reject_history = self.history.clone();
                    let peer_label = if pending.display_name.is_empty() {
                        pending.peer_id.clone()
                    } else {
                        pending.display_name.clone()
                    };
                    let mut buttons = h_flex().gap_2();
                    if !pending.outgoing {
                        buttons = buttons.child(
                            div()
                                .id(accept_id)
                                .px_2()
                                .py_0p5()
                                .rounded(px(4.0))
                                .bg(gpui::rgb(0x0A84FF))
                                .text_color(gpui::white())
                                .text_xs()
                                .cursor_pointer()
                                .child("接受")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    accept_history.sync_accept_pairing(
                                        accept_peer.clone(),
                                        accept_pin.clone(),
                                    );
                                    crate::sync_runtime::forget_pairing(&accept_peer);
                                    cx.notify();
                                })),
                        );
                    }
                    buttons = buttons.child(
                        div()
                            .id(reject_id)
                            .px_2()
                            .py_0p5()
                            .rounded(px(4.0))
                            .bg(gpui::black().opacity(0.06))
                            .text_xs()
                            .cursor_pointer()
                            .child(if pending.outgoing { "取消" } else { "拒绝" })
                            .on_click(cx.listener(move |_, _, _, cx| {
                                reject_history.sync_reject_pairing(reject_peer.clone());
                                crate::sync_runtime::forget_pairing(&reject_peer);
                                cx.notify();
                            })),
                    );
                    rows.push(
                        div()
                            .w_full()
                            .p_2()
                            .rounded(px(6.0))
                            .bg(gpui::rgb(0x0A84FF).opacity(0.08))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child(if pending.outgoing {
                                        format!("正在等待 {peer_label} 确认配对")
                                    } else {
                                        format!("{peer_label} 请求配对")
                                    }))
                                    .child(
                                        div()
                                            .text_xl()
                                            .text_color(gpui::rgb(0x0A84FF))
                                            .child(pending.pin.clone()),
                                    )
                                    .child(buttons),
                            )
                            .into_any_element(),
                    );
                }

                let peers: Vec<crate::peers::PairedPeer> = self
                    .history
                    .get_paired_peers()
                    .iter()
                    .filter_map(|line| crate::peers::PairedPeer::from_json(line))
                    .collect();
                rows.push(note(format!("已配对设备 {} 台", peers.len())));
                for peer in peers {
                    let peer_id = peer.peer_id.clone();
                    let button_id = SharedString::from(format!("unpair-{}", peer.peer_id));
                    let history = self.history.clone();
                    rows.push(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .py_1()
                            .child(
                                v_flex().child(div().text_sm().child(peer.label())).child(
                                    div()
                                        .text_xs()
                                        .text_color(gpui::black().opacity(0.45))
                                        .child(peer.detail()),
                                ),
                            )
                            .child(
                                div()
                                    .id(button_id)
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(4.0))
                                    .bg(gpui::black().opacity(0.06))
                                    .text_xs()
                                    .cursor_pointer()
                                    .child("解除配对")
                                    .on_click(cx.listener(move |_this, _, _, cx| {
                                        history.unpair(peer_id.clone());
                                        cx.notify();
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                // Devices found on the network that are not paired yet.
                let paired: Vec<String> = self
                    .history
                    .get_paired_peers()
                    .iter()
                    .filter_map(|line| crate::peers::PairedPeer::from_json(line))
                    .map(|peer| peer.peer_id)
                    .collect();
                let candidates: Vec<crate::sync_runtime::DiscoveredPeer> =
                    crate::sync_runtime::discovered_peers()
                        .into_iter()
                        .filter(|peer| !paired.contains(&peer.peer_id))
                        .collect();
                rows.push(note(format!("发现的设备 {} 台", candidates.len())));
                for candidate in candidates {
                    let pair_id = SharedString::from(format!("pair-{}", candidate.peer_id));
                    let pair_peer = candidate.peer_id.clone();
                    let pair_history = self.history.clone();
                    let name = if candidate.display_name.is_empty() {
                        crate::peers::short_peer_id(&candidate.peer_id)
                    } else {
                        candidate.display_name.clone()
                    };
                    rows.push(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .py_1()
                            .child(
                                v_flex().child(div().text_sm().child(name)).child(
                                    div()
                                        .text_xs()
                                        .text_color(gpui::black().opacity(0.45))
                                        .child(crate::peers::short_peer_id(&candidate.peer_id)),
                                ),
                            )
                            .child(
                                div()
                                    .id(pair_id)
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(4.0))
                                    .bg(gpui::rgb(0x0A84FF))
                                    .text_color(gpui::white())
                                    .text_xs()
                                    .cursor_pointer()
                                    .child("配对")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        crate::sync_runtime::remember_pairing(&pair_peer);
                                        pair_history.sync_request_pairing(pair_peer.clone());
                                        cx.notify();
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                rows.push(note("开关修改后重启应用生效"));
            }
            Pane::Updates => {
                if let Some(store) = &self.updater {
                    rows.push(updater::render_updates_panel(store, cx));
                }
            }
        }

        v_flex()
            .w_full()
            .child(section(self.pane.title(), rows))
            .into_any_element()
    }
}

/// Mirrors `main::panel_bounds`: every non-`"center"` value (including legacy
/// SwiftUI values like `"cursor"`) opens under the menu-bar icon.
fn effective_popup_position(value: &str) -> &str {
    if value == "center" {
        "center"
    } else {
        "statusItem"
    }
}

/// `/ip4/0.0.0.0/tcp/31774` is noise in a settings row; the port is what matters.
fn short_address(address: &str) -> String {
    let port = address.rsplit('/').next().unwrap_or(address);
    if port.chars().all(|character| character.is_ascii_digit()) {
        format!("端口 {port}")
    } else {
        address.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_popup_position, short_address};

    #[test]
    fn a_listen_address_reads_as_a_port() {
        assert_eq!(short_address("/ip4/0.0.0.0/tcp/31774"), "端口 31774");
        assert_eq!(short_address("/ip6/::/tcp/31774"), "端口 31774");
        assert_eq!(short_address("nonsense"), "nonsense");
    }

    #[test]
    fn legacy_popup_positions_highlight_status_item() {
        assert_eq!(effective_popup_position("center"), "center");
        assert_eq!(effective_popup_position("statusItem"), "statusItem");
        assert_eq!(effective_popup_position("cursor"), "statusItem");
        assert_eq!(effective_popup_position("window"), "statusItem");
    }
}
