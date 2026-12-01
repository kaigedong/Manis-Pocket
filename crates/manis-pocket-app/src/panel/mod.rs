//! The history panel: the list delegate that draws rows and the view that owns
//! the search field, the checked stack and the preview sidebar.
//!
//! Both live here rather than in `main` because the rendering rules — row
//! geometry, which entry is highlighted, and what a hover shows — belong together.

use crate::*;

mod list;
mod metrics;
pub(crate) mod preview_window;
mod timeline;
mod zoom;

pub(crate) use list::HistoryList;
use metrics::*;
pub(crate) use metrics::{PANEL_MARGIN, TIMELINE_RAIL_WIDTH};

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
    /// Shared app updater state for the Manis-style top-bar update pill.
    updater: Option<Entity<updater::UpdateStore>>,
}

impl HistoryPanel {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let database = storage_path();
        let history = history();
        let settings = settings::Settings::load(&database);
        // Metadata only: payloads are fetched on demand so startup does not
        // depend on how much content the history holds.
        let all_metadata = history.load_metadata().unwrap_or_default();
        let all_items = all_metadata.clone();

        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(SharedString::from("搜索")));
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

        // The macOS panel disappears as soon as it stops being the active
        // window. Guard on a first activation so startup cannot dismiss it.
        let mut seen_active = false;
        cx.observe_window_activation(window, move |_this, window, _cx| {
            if window.is_window_active() {
                seen_active = true;
            } else if seen_active {
                window.remove_window();
            }
        })
        .detach();

        // The search box is the panel's primary target: without focus no input
        // handler is registered, and macOS routes keystrokes straight into the
        // buffer instead of letting the IME compose.
        let focus_handle = input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);

        // Sync runs only when the user enabled it; the observer lives in the
        // core's threads and talks to us through a channel.
        if settings.sync_enabled {
            let (sync_tx, mut sync_rx) = futures::channel::mpsc::unbounded();
            sync_runtime::start(history.clone(), &settings, sync_tx);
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
        }

        cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.refresh(cx);
            }
        })
        .detach();

        let updater = updater::entity(cx);
        if let Some(store) = &updater {
            cx.observe(store, |_, _, cx| cx.notify()).detach();
        }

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
            updater,
        }
    }

    /// Reloads settings and history metadata from SQLite (called when an agent
    /// mutates clipboard state through the live Control API).
    pub(crate) fn reload_history(&mut self, cx: &mut Context<Self>) {
        self.settings = settings::Settings::load(&storage_path());
        self.all_items = self.history.load_metadata().unwrap_or_default();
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
            }
            sync_runtime::SyncNotice::Error(message) => {
                eprintln!("sync error: {message}");
            }
            // A pairing request needs the user to compare a code, and nothing on
            // the panel can show it, so the window that can is brought forward.
            sync_runtime::SyncNotice::PairingRequest { .. } => open_settings(cx),
            sync_runtime::SyncNotice::PeersChanged => {}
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

    /// The action footer: the rows the macOS build puts under the list, minus the
    /// two that emptied the history — deleting everything from a menu one misclick
    /// away was not worth the shortcut.
    fn render_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        // The rows carry the action and nothing else: the shortcuts still work,
        // but printing them here made a menu look like a cheat sheet.
        let row = |id: &'static str, label: &'static str| {
            h_flex()
                .id(id)
                .w_full()
                .min_h(px(ROW_MIN_HEIGHT))
                .px_2()
                .text_size(px(13.0))
                .rounded(px(ROW_CORNER))
                .hover(|style| style.bg(gpui::black().opacity(0.06)))
                .cursor_pointer()
                .child(div().child(label))
        };

        v_flex()
            .w_full()
            .child(
                div()
                    .mx_1p5()
                    .mb_1p5()
                    .h(px(1.0))
                    .bg(gpui::black().opacity(0.08)),
            )
            .child(row("footer-preferences", "偏好设置…").on_click(cx.listener(
                |_, _, window, cx| {
                    let _ = window;
                    open_settings(cx);
                },
            )))
            .child(
                row("footer-about", "关于").on_click(cx.listener(|_, _, _, cx| {
                    // The version, the project page and the upstream credit live
                    // in their own window: a menu item that silently did nothing
                    // off macOS was the old behaviour.
                    open_about(cx);
                })),
            )
            .child(row("footer-quit", "退出").on_click(cx.listener(|_, _, _, cx| cx.quit())))
            .into_any_element()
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
        // Everything that is not the list: search row, filter bar, footer and the
        // status line. Under-counting these clipped the last row.
        let chrome = HEADER_HEIGHT
            + if self.source_apps().len() >= 2 {
                APP_FILTER_HEIGHT
            } else {
                0.0
            }
            + footer
            + if self.settings.show_footer {
                STATUS_HEIGHT
            } else {
                0.0
            };
        let content = rows * ROW_PITCH + chrome;
        let min_height = HEADER_HEIGHT + 5.0;
        let max_height = self.settings.window_height.max(min_height as f64) as f32;
        let height = content.clamp(min_height, max_height);
        let width = if self.preview_open {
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
}

impl Render for HistoryPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The panel hugs its content: an empty history is a small card, a full
        // one grows up to the configured height.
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

        // Reading the list here used to abort: a key press notifies the list,
        // the panel re-renders, and this render ran while the list was still
        // being updated. The counts are kept instead.
        let count = self.visible_count;
        let checked = self.checked.len();
        let update_pill = self
            .updater
            .as_ref()
            .and_then(|store| updater::header_update_pill(store, cx));
        let show_header =
            self.settings.show_search || self.settings.show_title || update_pill.is_some();

        div()
            .relative()
            .flex()
            .size_full()
            // The search box keeps focus, and its single-line input binds the
            // arrow and page keys to cursor moves that do nothing on one line but
            // still swallow the key, so `on_key_down` below never saw them. The
            // capture phase runs from the root down, ahead of the input.
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MoveUp, window, cx| {
                    this.move_selection(-1, window, cx);
                    cx.stop_propagation();
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MoveDown, window, cx| {
                    this.move_selection(1, window, cx);
                    cx.stop_propagation();
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MovePageUp, window, cx| {
                    this.move_selection(-8, window, cx);
                    cx.stop_propagation();
                },
            ))
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::MovePageDown, window, cx| {
                    this.move_selection(8, window, cx);
                    cx.stop_propagation();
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
                if key == "escape" {
                    window.remove_window();
                } else if key == "down" {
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
                } else if modifiers.platform && key == "," {
                    open_settings(cx);
                } else if modifiers.platform && key == "q" {
                    cx.quit();
                } else if modifiers.alt && (key == "backspace" || key == "delete") {
                    // ⌥⌫ deletes (`KeyboardShortcuts_delete` = option + delete).
                    this.delete_selected(cx);
                }
            }))
            // Room for the card's shadow; the window itself is transparent so
            // the rounded corners actually show the desktop behind them.
            .p_2()
            .child(
                div()
                    .v_flex()
                    .size_full()
                    .corner_radii(gpui::Corners::all(px(9.0)))
                    .bg(gpui::white())
                    .shadow_lg()
                    .overflow_hidden()
                    .text_color(gpui::black())
                    // The preview is a *right-hand column*, so the card splits
                    // horizontally: the list column keeps the search box, the
                    // rows, the footer and the status line.
                    .child(
                        h_flex()
                            .size_full()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .h_full()
                                    .children(show_header.then(|| {
                                        let mut header = h_flex()
                                            .gap_2()
                                            .items_center()
                                            .px_3()
                                            .pt_2p5()
                                            .pb_2();
                                        if !self.settings.show_search {
                                            header = if self.settings.show_title {
                                                header.justify_between()
                                            } else {
                                                header.justify_end()
                                            };
                                        }
                                        header
                                            .children(self.settings.show_title.then(|| {
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .flex_shrink_0()
                                                    .child(SharedString::from("Manis Pocket"))
                                            }))
                                            .children(self.settings.show_search.then(|| {
                                                div()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .rounded(px(6.0))
                                                    .bg(gpui::rgb(0xF2F2F4))
                                                    .px_2()
                                                    .py_0p5()
                                                    .child(
                                                        Input::new(&self.input).appearance(false),
                                                    )
                                            }))
                                            .children(update_pill)
                                            .into_any_element()
                                    }))
                                    .children(self.render_app_filter(cx))
                                    .child(
                                        h_flex()
                                            .id("history-list-with-timeline")
                                            .flex_1()
                                            .min_h(px(0.0))
                                            .on_hover(cx.listener(
                                                |this, hovered: &bool, _window, cx| {
                                                    if !*hovered
                                                        && !this.timeline_interaction.is_scrubbing()
                                                        && this.timeline_interaction.clear_hover()
                                                    {
                                                        cx.notify();
                                                    }
                                                },
                                            ))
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
                                    .children(
                                        self.settings.show_footer.then(|| self.render_footer(cx)),
                                    )
                                    .children(self.settings.show_footer.then(|| {
                                        div()
                                            .px_3()
                                            .py_2()
                                            .border_t_1()
                                            .border_color(gpui::black().opacity(0.08))
                                            .text_xs()
                                            .text_color(gpui::black().opacity(0.45))
                                            .child(SharedString::from(if checked > 0 {
                                                format!("已选 {checked} 项 · 回车按顺序粘贴 · esc 关闭")
                                            } else {
                                                format!("{count} 条 · 上下选择 · 回车复制 · ⌘ 点击多选 · esc 关闭")
                                            }))
                                            .into_any_element()
                                    })),
                            )
                            .children(self.preview_open.then(|| self.render_preview(cx))),
                    ),
            )
    }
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
