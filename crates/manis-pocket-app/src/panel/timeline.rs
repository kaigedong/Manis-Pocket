//! Left-hand vertical timeline rail: pure modern typographic hierarchy unified
//! with the panel's light macOS surface (no tick marks or heavy chrome).
//!
//! Visual hierarchy:
//! * Years (shown once directly above the first month of a prior year) and
//!   months use larger, bold/semibold typography.
//! * Recent day buckets (`9/16`) step down slightly in size.
//! * The pointer-following date & clock readout uses petite tabular numerals
//!   paired with a razor-thin vertical accent bar along the hairline divider.
//! * Sticky push-off physics keep the current group locked at the top until the
//!   next group pushes it cleanly out of view; clicking, dragging, or spinning
//!   the wheel on the rail scrubs through the full history.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Datelike, FixedOffset, Local, TimeZone, Timelike};
use gpui_kit::base::VirtualListScrollHandle;
use gpui_kit::canvas;
use gpui_kit::component::ActiveTheme;
use manis_pocket_core::model::ClipboardItem;

use crate::gpui::{
    self, App, Bounds, ContentMask, CursorStyle, EntityId, FontWeight, HitboxBehavior, Hsla,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, ScrollEvent, SharedString, Styled, TextAlign, TextRun, Window, div,
    fill, point, px, size,
};

use super::metrics::{ROW_PITCH, SELECTION_ACCENT, TIMELINE_RAIL_WIDTH};
use super::preview_window;

/// Top sticky anchor inside the rail.
const STICKY_TOP: f32 = 4.0;
/// Height of a standard one-line sticky group label (room for 18px month numerals).
const GROUP_LABEL_HEIGHT: f32 = 24.0;
/// Vertical height reserved for the large one-time year caption above a month.
const YEAR_HEADER_HEIGHT: f32 = 18.0;
/// Minimum vertical gap kept between an exiting sticky label and the incoming
/// label pushing it upward.
const GROUP_LABEL_GAP: f32 = 4.0;
/// Padding at the top and bottom of the rail when mapping a pointer Y
/// coordinate to the full scroll range during drag-scrubbing.
const SCRUB_EDGE_PAD: f32 = 12.0;
/// Scroll-wheel speed multiplier when spinning the wheel directly over the rail.
const RAIL_WHEEL_MULTIPLIER: f32 = 3.5;

/// Minimal light macOS palette matching the panel's own typography and accents.
const INK_PRIMARY: u32 = 0x1D1D1F;
const INK_SECONDARY: u32 = 0x6E6E73;
const INK_MUTED: u32 = 0x98989D;
const PIN_ACCENT: u32 = 0xB45309;

/// Whether a sticky group represents pinned entries or a chronological bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupKind {
    Pinned,
    Time,
}

/// How finely a time bucket groups entries, which drives both typographic scale
/// (months/years larger than days) and whether the hover readout includes a date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BucketGranularity {
    Pinned,
    Day,
    Month,
}

/// One contiguous range of rows sharing the same timeline header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TimeGroup {
    pub label: String,
    /// Optional year caption shown once directly above the first month of a
    /// non-current year; subsequent months in that same year leave this `None`.
    pub year_caption: Option<String>,
    pub kind: GroupKind,
    pub granularity: BucketGranularity,
    pub start_row: usize,
    pub end_row: usize,
}

impl TimeGroup {
    fn label_height(&self) -> f32 {
        if self.year_caption.is_some() {
            GROUP_LABEL_HEIGHT + YEAR_HEADER_HEIGHT
        } else {
            GROUP_LABEL_HEIGHT
        }
    }
}

/// Pre-computed timeline metadata mirrored onto `HistoryPanel` on every refresh
/// so painting the rail never borrows `ListState`.
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelineIndex {
    /// Contiguous sticky groups in list order. Empty when entries are not in
    /// chronological order (e.g. search results or sort-by-copy-count).
    pub groups: Vec<TimeGroup>,
    /// Timestamp (Unix epoch milliseconds) for each row in display order.
    pub row_timestamps: Vec<i64>,
    /// Whether each row in display order is pinned.
    pub row_pinned: Vec<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BucketKey {
    Pinned,
    Today,
    Yesterday,
    Day(i32, u32, u32),
    Month(i32, u32),
}

impl TimelineIndex {
    /// Builds the timeline index from already-arranged rows.
    ///
    /// Sticky groups are emitted only when the list is chronologically ordered
    /// (not searching and not sorted by copy count); per-row timestamps are
    /// always kept so hovering any row still shows when it was copied.
    pub(crate) fn build(
        items: &[ClipboardItem],
        sort_by: &str,
        searching: bool,
        now: DateTime<FixedOffset>,
    ) -> Self {
        let use_first = sort_by == "firstCopiedAt";
        let chronological = !searching && sort_by != "numberOfCopies";
        let offset = *now.offset();
        let today = now.date_naive();
        let current_year = today.year();

        let mut row_timestamps = Vec::with_capacity(items.len());
        let mut row_pinned = Vec::with_capacity(items.len());
        let mut groups: Vec<TimeGroup> = Vec::new();
        let mut current_key: Option<BucketKey> = None;
        let mut last_shown_year: Option<i32> = None;

        for (row, item) in items.iter().enumerate() {
            let ts = if use_first {
                item.first_copied_at
            } else {
                item.last_copied_at
            };
            let pinned = item.pin.is_some();
            row_timestamps.push(ts);
            row_pinned.push(pinned);

            if !chronological {
                continue;
            }

            let (key, label, kind, granularity, item_year) = if pinned {
                (
                    BucketKey::Pinned,
                    "置顶".to_string(),
                    GroupKind::Pinned,
                    BucketGranularity::Pinned,
                    None,
                )
            } else {
                classify_timestamp(ts, today, offset)
            };

            if current_key == Some(key)
                && let Some(last) = groups.last_mut()
            {
                last.end_row = row + 1;
            } else {
                current_key = Some(key);
                // Show the year once directly above the first group of a
                // previous year; subsequent months of that year omit it.
                let year_caption = match item_year {
                    Some(y) if y != current_year && last_shown_year != Some(y) => {
                        last_shown_year = Some(y);
                        Some(y.to_string())
                    }
                    Some(y) => {
                        last_shown_year = Some(y);
                        None
                    }
                    None => None,
                };
                groups.push(TimeGroup {
                    label,
                    year_caption,
                    kind,
                    granularity,
                    start_row: row,
                    end_row: row + 1,
                });
            }
        }

        Self {
            groups,
            row_timestamps,
            row_pinned,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.row_timestamps.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.row_timestamps.is_empty()
    }

    /// Finds the sticky group containing `row`, if sticky groups are active.
    pub(crate) fn group_for_row(&self, row: usize) -> Option<&TimeGroup> {
        let idx = self
            .groups
            .binary_search_by(|group| {
                if row < group.start_row {
                    std::cmp::Ordering::Greater
                } else if row >= group.end_row {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok()?;
        self.groups.get(idx)
    }
}

fn classify_timestamp(
    timestamp_ms: i64,
    today: chrono::NaiveDate,
    offset: FixedOffset,
) -> (BucketKey, String, GroupKind, BucketGranularity, Option<i32>) {
    let Some(dt) = offset.timestamp_millis_opt(timestamp_ms).single() else {
        return (
            BucketKey::Today,
            "今天".to_string(),
            GroupKind::Time,
            BucketGranularity::Day,
            Some(today.year()),
        );
    };
    let date = dt.date_naive();
    let days_ago = (today - date).num_days();
    if days_ago <= 0 {
        (
            BucketKey::Today,
            "今天".to_string(),
            GroupKind::Time,
            BucketGranularity::Day,
            Some(date.year()),
        )
    } else if days_ago == 1 {
        (
            BucketKey::Yesterday,
            "昨天".to_string(),
            GroupKind::Time,
            BucketGranularity::Day,
            Some(date.year()),
        )
    } else if days_ago <= 6 {
        (
            BucketKey::Day(date.year(), date.month(), date.day()),
            format!("{}/{}", date.month(), date.day()),
            GroupKind::Time,
            BucketGranularity::Day,
            Some(date.year()),
        )
    } else {
        (
            BucketKey::Month(date.year(), date.month()),
            format!("{}月", date.month()),
            GroupKind::Time,
            BucketGranularity::Month,
            Some(date.year()),
        )
    }
}

/// Computed layout for one visible sticky group label in rail-local coordinates.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VisibleGroupLabel<'a> {
    pub group: &'a TimeGroup,
    /// Top Y coordinate relative to the rail viewport top.
    pub y: f32,
    /// Height of this label (includes the one-time year line when present).
    pub height: f32,
    /// True while the label is locked at the top of the rail.
    pub is_stuck: bool,
    /// True while the next group is pushing this label upward out of view.
    pub is_pushing_out: bool,
}

/// Computes the exact pixel pitch of a row from the live scroll geometry.
pub(crate) fn effective_row_height(
    item_count: usize,
    viewport_height: f32,
    max_scroll_y: f32,
    fallback_pitch: f32,
) -> f32 {
    if item_count == 0 {
        return fallback_pitch;
    }
    if max_scroll_y > 0.5 && viewport_height > 0.5 {
        ((viewport_height + max_scroll_y) / item_count as f32).clamp(16.0, 80.0)
    } else {
        fallback_pitch
    }
}

/// Computes visible sticky group labels and their push-off Y positions.
pub(crate) fn sticky_group_positions<'a>(
    groups: &'a [TimeGroup],
    scroll_y: f32,
    viewport_height: f32,
    row_height: f32,
    stuck_y: f32,
    label_gap: f32,
) -> Vec<VisibleGroupLabel<'a>> {
    if groups.is_empty() || viewport_height <= 0.0 || row_height <= 0.0 {
        return Vec::new();
    }

    let mut visible = Vec::new();

    for group in groups {
        let label_h = group.label_height();
        let row_offset = ((row_height - GROUP_LABEL_HEIGHT) * 0.5).clamp(1.0, 6.0);
        let group_top = group.start_row as f32 * row_height - scroll_y;
        let group_bottom = group.end_row as f32 * row_height - scroll_y;
        let group_span = group_bottom - group_top;

        if group_bottom + row_offset - label_gap <= 0.0 {
            continue;
        }
        if group_top + row_offset >= viewport_height {
            break;
        }

        let natural_y = group_top + row_offset;
        let max_y = group_bottom + row_offset - label_h - label_gap;

        let y = if group_span >= label_h + label_gap {
            natural_y.max(stuck_y).min(max_y)
        } else {
            natural_y
        };

        if y + label_h <= 0.0 || y >= viewport_height {
            continue;
        }

        let is_pushing_out = y < stuck_y - 0.1;
        let is_stuck = !is_pushing_out && natural_y <= stuck_y + 0.1;

        visible.push(VisibleGroupLabel {
            group,
            y,
            height: label_h,
            is_stuck,
            is_pushing_out,
        });
    }

    visible
}

/// Maps a rail-local Y coordinate during click/drag scrubbing to a `[0.0, 1.0]`
/// progress ratio across the full history.
pub(crate) fn scrub_ratio(rail_y: f32, viewport_height: f32) -> f32 {
    let usable = (viewport_height - SCRUB_EDGE_PAD * 2.0).max(1.0);
    ((rail_y - SCRUB_EDGE_PAD) / usable).clamp(0.0, 1.0)
}

/// Computes the target vertical scroll offset (positive downward pixels) when
/// scrubbing at `rail_y`.
pub(crate) fn scrub_target_scroll_y(rail_y: f32, viewport_height: f32, max_scroll_y: f32) -> f32 {
    if max_scroll_y <= 0.0 {
        return 0.0;
    }
    scrub_ratio(rail_y, viewport_height) * max_scroll_y
}

/// Maps a rail-local Y coordinate to the global target row index when scrubbing
/// or previewing a click-jump on the rail.
pub(crate) fn scrub_row_for_y(
    rail_y: f32,
    viewport_height: f32,
    item_count: usize,
) -> Option<usize> {
    if item_count == 0 {
        return None;
    }
    let ratio = scrub_ratio(rail_y, viewport_height);
    let idx = (ratio * (item_count - 1) as f32).round() as usize;
    Some(idx.min(item_count - 1))
}

/// Maps a viewport-local Y coordinate over the list to the row directly beside
/// the pointer.
pub(crate) fn hover_row_for_y(
    local_y: f32,
    scroll_y: f32,
    row_height: f32,
    item_count: usize,
) -> Option<usize> {
    if item_count == 0 || row_height <= 0.0 {
        return None;
    }
    let raw = ((scroll_y + local_y) / row_height).floor();
    let idx = raw.max(0.0) as usize;
    Some(idx.min(item_count - 1))
}

/// Compact one- or two-line readout shown in the pointer-following indicator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HoverTimeLabel {
    /// Optional petite date line (`"8/1"`, `"今天"`), shown when the active
    /// sticky header is coarser than a day or while scrubbing.
    pub date: Option<String>,
    /// Exact wall-clock time (`"12:05"`).
    pub time: String,
}

/// Formats the timestamp of a hovered/scrubbed row for the rail readout.
pub(crate) fn format_hover_time(
    timestamp_ms: i64,
    now: DateTime<FixedOffset>,
    include_date: bool,
) -> HoverTimeLabel {
    let offset = *now.offset();
    let Some(dt) = offset.timestamp_millis_opt(timestamp_ms).single() else {
        return HoverTimeLabel {
            date: None,
            time: "--:--".to_string(),
        };
    };

    let time = format!("{:02}:{:02}", dt.hour(), dt.minute());
    if !include_date {
        return HoverTimeLabel { date: None, time };
    }

    let today = now.date_naive();
    let date = dt.date_naive();
    let days_ago = (today - date).num_days();
    let date_label = if days_ago <= 0 {
        "今天".to_string()
    } else if days_ago == 1 {
        "昨天".to_string()
    } else {
        format!("{}/{}", date.month(), date.day())
    };

    HoverTimeLabel {
        date: Some(date_label),
        time,
    }
}

/// Pointer interaction state persisted across frames via interior mutability.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct InteractionState {
    hover_y: Option<f32>,
    over_rail: bool,
    scrubbing: bool,
    last_scroll_y: f32,
}

/// Shared cell owned by `HistoryPanel` and passed into the timeline rail canvas.
#[derive(Clone, Default)]
pub(crate) struct TimelineInteraction(Rc<Cell<InteractionState>>);

impl TimelineInteraction {
    fn get(&self) -> InteractionState {
        self.0.get()
    }

    fn set(&self, state: InteractionState) {
        self.0.set(state);
    }

    /// Clears active scrubbing state (for example when items reload).
    pub(crate) fn reset_scrub(&self) {
        let mut state = self.0.get();
        state.scrubbing = false;
        self.0.set(state);
    }

    pub(crate) fn is_scrubbing(&self) -> bool {
        self.0.get().scrubbing
    }

    /// Clears hover state when the pointer leaves the list+rail container.
    pub(crate) fn clear_hover(&self) -> bool {
        let mut state = self.0.get();
        if state.hover_y.is_none() && !state.over_rail {
            return false;
        }
        state.hover_y = None;
        state.over_rail = false;
        self.0.set(state);
        true
    }
}

/// Shared paint-time parameters for rendering the typographic timeline rail.
struct RailPaintCtx {
    bounds: Bounds<Pixels>,
    viewport_h: f32,
    state: InteractionState,
    accent: gpui::Rgba,
    mono_family: SharedString,
}

/// Event-registration context passed into the window mouse/scroll listeners.
struct RailEventCtx {
    rail_bounds: Bounds<Pixels>,
    list_bounds: Bounds<Pixels>,
    hitbox: gpui::Hitbox,
    scroll_handle: VirtualListScrollHandle,
    interaction: TimelineInteraction,
    max_scroll_y: f32,
    viewport_h: f32,
    list_entity_id: EntityId,
    panel_view_id: EntityId,
}

/// Builds the slim typographic left-hand timeline rail for `HistoryPanel`.
pub(crate) fn timeline_rail(
    index: Arc<TimelineIndex>,
    scroll_handle: VirtualListScrollHandle,
    interaction: TimelineInteraction,
    list_entity_id: EntityId,
    panel_view_id: EntityId,
) -> impl IntoElement {
    let cursor = if interaction.get().scrubbing {
        CursorStyle::ClosedHand
    } else {
        CursorStyle::PointingHand
    };

    div()
        .id("history-timeline-rail")
        .w(px(TIMELINE_RAIL_WIDTH))
        .h_full()
        .flex_shrink_0()
        .cursor(cursor)
        .child(
            canvas(
                move |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                move |bounds, hitbox, window, cx| {
                    let event_ctx = RailEventCtx {
                        rail_bounds: bounds,
                        list_bounds: scroll_handle.bounds(),
                        hitbox,
                        scroll_handle,
                        interaction,
                        max_scroll_y: 0.0,
                        viewport_h: bounds.size.height.as_f32(),
                        list_entity_id,
                        panel_view_id,
                    };
                    paint_timeline_rail(&index, event_ctx, window, cx);
                },
            )
            .size_full(),
        )
}

fn paint_timeline_rail(
    index: &TimelineIndex,
    mut event_ctx: RailEventCtx,
    window: &mut Window,
    cx: &mut App,
) {
    let bounds = event_ctx.rail_bounds;
    let viewport_h = bounds.size.height.as_f32();
    let rail_w = bounds.size.width.as_f32();
    if viewport_h <= 10.0 || rail_w <= 10.0 {
        return;
    }

    let list_viewport_h = if event_ctx.list_bounds.size.height.as_f32() > 1.0 {
        event_ctx.list_bounds.size.height.as_f32()
    } else {
        viewport_h
    };
    let max_scroll_y = event_ctx.scroll_handle.max_offset().y.as_f32().max(0.0);
    event_ctx.max_scroll_y = max_scroll_y;
    let scroll_y = (-event_ctx.scroll_handle.offset().y.as_f32()).clamp(0.0, max_scroll_y);
    let item_count = index.len();
    let row_h = effective_row_height(item_count, list_viewport_h, max_scroll_y, ROW_PITCH);
    let state = event_ctx.interaction.get();
    let now = Local::now().fixed_offset();
    let accent = gpui::rgb(SELECTION_ACCENT);
    let mono_family = cx.theme().mono_font_family.clone();

    // Subtle whisper-thin vertical hairline dividing the time rail and list.
    let hairline = Bounds {
        origin: point(bounds.right() - px(1.0), bounds.origin.y + px(4.0)),
        size: size(px(1.0), (bounds.size.height - px(8.0)).max(px(0.0))),
    };
    window.paint_quad(fill(
        hairline,
        gpui::black().opacity(if state.over_rail || state.scrubbing {
            0.09
        } else {
            0.05
        }),
    ));

    if !index.is_empty() {
        let ctx = RailPaintCtx {
            bounds,
            viewport_h,
            state,
            accent,
            mono_family,
        };

        let visible_groups = sticky_group_positions(
            &index.groups,
            scroll_y,
            viewport_h,
            row_h,
            STICKY_TOP,
            GROUP_LABEL_GAP,
        );

        let hover_target = state.hover_y.and_then(|hover_y| {
            let is_global_preview = (state.scrubbing || state.over_rail) && max_scroll_y > 0.5;
            let row = if is_global_preview {
                scrub_row_for_y(hover_y, viewport_h, item_count)?
            } else {
                hover_row_for_y(hover_y, scroll_y, row_h, item_count)?
            };
            let focus_y = if is_global_preview {
                hover_y
            } else {
                ((row as f32 + 0.5) * row_h - scroll_y).clamp(6.0, viewport_h - 6.0)
            };
            Some((row, focus_y, is_global_preview))
        });

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // 1. Typographic sticky & approaching group labels (larger font for
            //    years and months, stepped down cleanly for day labels).
            for label in &visible_groups {
                paint_group_label(&ctx, label, window, cx);
            }

            // 2. Petite pointer-following timestamp readout + thin accent bar.
            if let Some((row, focus_y, is_global_preview)) = hover_target
                && let Some(&ts) = index.row_timestamps.get(row)
            {
                let include_date = is_global_preview
                    || index.groups.is_empty()
                    || index.row_pinned.get(row).copied().unwrap_or(false)
                    || matches!(
                        index.group_for_row(row).map(|g| g.granularity),
                        Some(BucketGranularity::Month | BucketGranularity::Pinned) | None
                    );
                let readout = format_hover_time(ts, now, include_date);
                paint_hover_readout(&ctx, focus_y, &readout, is_global_preview, window, cx);
            }
        });
    }

    register_rail_events(event_ctx, window);
}

/// Paints a right-aligned typographic group label with clear size hierarchy:
/// large year (`13.5px` bold, shown once) > month (`13px` semibold) > day (`11px`).
fn paint_group_label(
    ctx: &RailPaintCtx,
    label: &VisibleGroupLabel<'_>,
    window: &mut Window,
    cx: &mut App,
) {
    let bounds = ctx.bounds;
    let fade = if label.is_pushing_out {
        (1.0 + (label.y - STICKY_TOP) / label.height).clamp(0.0, 1.0)
    } else {
        1.0
    };
    if fade <= 0.02 {
        return;
    }

    let active = label.is_stuck || label.is_pushing_out;
    let top_y = bounds.origin.y + px(label.y);
    let text_right = bounds.right() - px(8.0);
    let mut main_y = top_y;

    // Year caption: bold architectural anchor shown once above the first month
    // of a prior year.
    if let Some(year_str) = &label.group.year_caption {
        let year_size = px(15.5);
        let year_text = SharedString::from(year_str.clone());
        let year_color: Hsla = if active {
            gpui::rgb(INK_PRIMARY).opacity(0.95 * fade).into()
        } else {
            gpui::rgb(INK_SECONDARY).opacity(0.75 * fade).into()
        };
        let shaped_year = shape_text(
            &year_text,
            year_size,
            FontWeight::BOLD,
            None,
            year_color,
            window,
        );
        let yx = (text_right - shaped_year.width()).max(bounds.origin.x + px(3.0));
        let _ = shaped_year.paint(
            point(yx, top_y),
            year_size,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        main_y += px(YEAR_HEADER_HEIGHT);
    }

    let color: Hsla = match (label.group.kind, active) {
        (GroupKind::Pinned, true) => gpui::rgb(PIN_ACCENT).opacity(0.95 * fade).into(),
        (GroupKind::Pinned, false) => gpui::rgb(PIN_ACCENT).opacity(0.60 * fade).into(),
        (GroupKind::Time, true) => gpui::rgb(INK_PRIMARY).opacity(0.94 * fade).into(),
        (GroupKind::Time, false) => gpui::rgb(INK_MUTED).opacity(0.85 * fade).into(),
    };

    // Months get an iconic large numeral (`18.5px` bold) paired with a compact
    // baseline-aligned `月` suffix (`10px` medium) for unmistakable hierarchy.
    if label.group.granularity == BucketGranularity::Month
        && let Some(num_part) = label.group.label.strip_suffix('月')
    {
        let num_size = if active { px(18.5) } else { px(16.0) };
        let unit_size = if active { px(10.0) } else { px(9.5) };
        let num_weight = if active {
            FontWeight::BOLD
        } else {
            FontWeight::SEMIBOLD
        };
        let unit_color: Hsla = if active {
            gpui::rgb(INK_SECONDARY).opacity(0.85 * fade).into()
        } else {
            gpui::rgb(INK_MUTED).opacity(0.78 * fade).into()
        };

        let num_text = SharedString::from(num_part.to_string());
        let unit_text = SharedString::from("月");
        let shaped_num = shape_text(&num_text, num_size, num_weight, None, color, window);
        let shaped_unit = shape_text(
            &unit_text,
            unit_size,
            FontWeight::MEDIUM,
            None,
            unit_color,
            window,
        );

        let total_w = shaped_num.width() + px(1.0) + shaped_unit.width();
        let start_x = (text_right - total_w).max(bounds.origin.x + px(3.0));
        let num_y = main_y + (px(GROUP_LABEL_HEIGHT) - num_size) * 0.5 - px(1.0);
        let unit_y = num_y + (num_size - unit_size) - px(2.0);

        let _ = shaped_num.paint(
            point(start_x, num_y),
            num_size,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        let _ = shaped_unit.paint(
            point(start_x + shaped_num.width() + px(1.0), unit_y),
            unit_size,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        return;
    }

    // Primary anchors (`今天`, `昨天`, `置顶`) stay bold and prominent (`15px`),
    // while numeric day buckets (`9/16`) step down cleanly (`11px`).
    let (font_size, weight) = match (label.group.granularity, active) {
        (BucketGranularity::Day, true) if is_pure_numeric_label(&label.group.label) => {
            (px(11.5), FontWeight::SEMIBOLD)
        }
        (BucketGranularity::Day, false) if is_pure_numeric_label(&label.group.label) => {
            (px(10.5), FontWeight::MEDIUM)
        }
        (BucketGranularity::Pinned, true) => (px(14.5), FontWeight::BOLD),
        (BucketGranularity::Pinned, false) => (px(13.0), FontWeight::SEMIBOLD),
        (_, true) => (px(15.0), FontWeight::BOLD),
        (_, false) => (px(13.5), FontWeight::SEMIBOLD),
    };

    let text = SharedString::from(label.group.label.clone());
    let shaped = shape_text(&text, font_size, weight, None, color, window);
    let tx = (text_right - shaped.width()).max(bounds.origin.x + px(3.0));
    let ty = main_y + (px(GROUP_LABEL_HEIGHT) - font_size) * 0.5 - px(1.0);
    let _ = shaped.paint(point(tx, ty), font_size, TextAlign::Left, None, window, cx);
}

/// Paints the petite pointer-following date/time readout right-aligned against
/// a razor-thin vertical accent bar along the rail divider.
fn paint_hover_readout(
    ctx: &RailPaintCtx,
    focus_y: f32,
    readout: &HoverTimeLabel,
    is_global_preview: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let bounds = ctx.bounds;
    let scrubbing = ctx.state.scrubbing;
    let two_line = readout.date.is_some();
    let block_h = if two_line { 23.0_f32 } else { 15.0_f32 };
    let block_top = (focus_y - block_h * 0.5).clamp(3.0, (ctx.viewport_h - block_h - 3.0).max(3.0));

    // Clean white mask so the petite hover readout never collides visually if
    // the pointer passes directly alongside a sticky or approaching header.
    let mask_bounds = Bounds {
        origin: point(
            bounds.origin.x + px(2.0),
            bounds.origin.y + px(block_top - 2.0),
        ),
        size: size(
            (bounds.size.width - px(5.0)).max(px(20.0)),
            px(block_h + 4.0),
        ),
    };
    if scrubbing {
        window.paint_quad(fill(mask_bounds, ctx.accent).corner_radii(gpui::Corners::all(px(5.0))));
    } else {
        window.paint_quad(
            fill(mask_bounds, gpui::white().opacity(0.96))
                .corner_radii(gpui::Corners::all(px(4.0))),
        );
        // Razor-thin vertical accent indicator riding along the hairline divider.
        let bar_h = if two_line { 18.0 } else { 13.0 };
        let bar = Bounds {
            origin: point(
                bounds.right() - px(2.0),
                bounds.origin.y
                    + px(focus_y - bar_h * 0.5).clamp(px(3.0), px(ctx.viewport_h - bar_h - 3.0)),
            ),
            size: size(px(2.0), px(bar_h)),
        };
        window.paint_quad(
            fill(
                bar,
                ctx.accent
                    .opacity(if is_global_preview { 0.9 } else { 0.75 }),
            )
            .corner_radii(gpui::Corners::all(px(1.0))),
        );
    }

    let text_right = if scrubbing {
        mask_bounds.right() - px(5.0)
    } else {
        bounds.right() - px(8.0)
    };
    let primary: Hsla = if scrubbing {
        gpui::white()
    } else if is_global_preview {
        ctx.accent.into()
    } else {
        gpui::rgb(INK_SECONDARY).into()
    };
    let secondary: Hsla = if scrubbing {
        gpui::white().opacity(0.85)
    } else if is_global_preview {
        ctx.accent.opacity(0.75).into()
    } else {
        gpui::rgb(INK_MUTED).into()
    };

    if let Some(date_str) = &readout.date {
        let date_size = px(8.5);
        let time_size = px(9.5);
        let date_text = SharedString::from(date_str.clone());
        let time_text = SharedString::from(readout.time.clone());
        let date_family = is_pure_numeric_label(date_str).then_some(&ctx.mono_family);
        let shaped_date = shape_text(
            &date_text,
            date_size,
            FontWeight::MEDIUM,
            date_family,
            secondary,
            window,
        );
        let shaped_time = shape_text(
            &time_text,
            time_size,
            FontWeight::MEDIUM,
            Some(&ctx.mono_family),
            primary,
            window,
        );

        let dx = (text_right - shaped_date.width()).max(bounds.origin.x + px(3.0));
        let tx = (text_right - shaped_time.width()).max(bounds.origin.x + px(3.0));
        let _ = shaped_date.paint(
            point(dx, bounds.origin.y + px(block_top + 1.0)),
            date_size,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        let _ = shaped_time.paint(
            point(tx, bounds.origin.y + px(block_top + 11.0)),
            time_size,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    } else {
        let time_size = px(9.5);
        let time_text = SharedString::from(readout.time.clone());
        let shaped_time = shape_text(
            &time_text,
            time_size,
            FontWeight::MEDIUM,
            Some(&ctx.mono_family),
            primary,
            window,
        );
        let tx = (text_right - shaped_time.width()).max(bounds.origin.x + px(3.0));
        let ty = bounds.origin.y + px(block_top) + (px(block_h) - time_size) * 0.5 - px(0.5);
        let _ = shaped_time.paint(point(tx, ty), time_size, TextAlign::Left, None, window, cx);
    }
}

fn is_pure_numeric_label(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'/' || b == b':')
}

fn shape_text(
    text: &SharedString,
    font_size: Pixels,
    weight: FontWeight,
    family: Option<&SharedString>,
    color: Hsla,
    window: &mut Window,
) -> gpui::ShapedLine {
    let mut font = window.text_style().font();
    font.weight = weight;
    if let Some(family) = family {
        font.family = family.clone();
    }
    let run = TextRun {
        len: text.len(),
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text.clone(), font_size, &[run], None)
}

fn register_rail_events(ctx: RailEventCtx, window: &mut Window) {
    let RailEventCtx {
        rail_bounds,
        list_bounds,
        hitbox,
        scroll_handle,
        interaction,
        max_scroll_y,
        viewport_h,
        list_entity_id,
        panel_view_id,
    } = ctx;

    // 1. Keep sticky labels locked to list scrolling every frame, and accelerate
    //    wheel scrolling when spinning directly over the timeline rail.
    window.on_mouse_event({
        let interaction = interaction.clone();
        let scroll_handle = scroll_handle.clone();
        let hitbox = hitbox.clone();
        move |event: &ScrollEvent, phase, window, cx| {
            if !phase.bubble() {
                return;
            }
            if hitbox.is_hovered(window) && max_scroll_y > 0.5 {
                let delta_y = event.delta.pixel_delta(px(16.0)).y.as_f32() * RAIL_WHEEL_MULTIPLIER;
                let current_y = -scroll_handle.offset().y.as_f32();
                let next_y = (current_y - delta_y).clamp(0.0, max_scroll_y);
                scroll_handle.set_offset(point(px(0.0), px(-next_y)));
                if preview_window::is_open(cx) {
                    preview_window::close(cx);
                }
                let mut st = interaction.get();
                st.last_scroll_y = next_y;
                interaction.set(st);
                cx.stop_propagation();
                cx.notify(list_entity_id);
                cx.notify(panel_view_id);
                return;
            }

            if list_bounds.contains(&event.position) {
                let current_y = -scroll_handle.offset().y.as_f32();
                let mut st = interaction.get();
                if (st.last_scroll_y - current_y).abs() > 0.25 {
                    st.last_scroll_y = current_y;
                    interaction.set(st);
                    cx.notify(panel_view_id);
                }
            }
        }
    });

    // 2. Left click on the rail jumps immediately and begins drag-scrubbing.
    window.on_mouse_event({
        let interaction = interaction.clone();
        let scroll_handle = scroll_handle.clone();
        let hitbox = hitbox.clone();
        move |event: &MouseDownEvent, phase, window, cx| {
            if !phase.bubble() || event.button != MouseButton::Left || !hitbox.is_hovered(window) {
                return;
            }
            cx.stop_propagation();
            let local_y = (event.position.y - rail_bounds.origin.y)
                .as_f32()
                .clamp(0.0, viewport_h);
            let mut st = interaction.get();
            st.hover_y = Some(local_y);
            st.over_rail = true;
            if max_scroll_y > 0.5 {
                st.scrubbing = true;
                let target_y = scrub_target_scroll_y(local_y, viewport_h, max_scroll_y);
                scroll_handle.set_offset(point(px(0.0), px(-target_y)));
                st.last_scroll_y = target_y;
                if preview_window::is_open(cx) {
                    preview_window::close(cx);
                }
                cx.notify(list_entity_id);
            }
            interaction.set(st);
            cx.notify(panel_view_id);
        }
    });

    // 3. Mouse movement updates the hover readout across the list+rail region,
    //    and drives continuous scrubbing while the rail is dragged.
    window.on_mouse_event({
        let interaction = interaction.clone();
        let scroll_handle = scroll_handle.clone();
        move |event: &MouseMoveEvent, _, _window, cx| {
            let mut st = interaction.get();
            let prev = st;

            if st.scrubbing {
                if !event.dragging() {
                    st.scrubbing = false;
                } else {
                    let local_y = (event.position.y - rail_bounds.origin.y)
                        .as_f32()
                        .clamp(0.0, viewport_h);
                    st.hover_y = Some(local_y);
                    st.over_rail = true;
                    if max_scroll_y > 0.5 {
                        let target_y = scrub_target_scroll_y(local_y, viewport_h, max_scroll_y);
                        scroll_handle.set_offset(point(px(0.0), px(-target_y)));
                        st.last_scroll_y = target_y;
                        cx.notify(list_entity_id);
                    }
                    interaction.set(st);
                    cx.stop_propagation();
                    cx.notify(panel_view_id);
                    return;
                }
            }

            let over_rail = rail_bounds.contains(&event.position);
            let over_list = list_bounds.contains(&event.position);
            if over_rail || over_list {
                let local_y = (event.position.y - rail_bounds.origin.y)
                    .as_f32()
                    .clamp(0.0, viewport_h);
                st.hover_y = Some(local_y);
                st.over_rail = over_rail;
            } else {
                st.hover_y = None;
                st.over_rail = false;
            }

            let moved_enough = match (prev.hover_y, st.hover_y) {
                (Some(a), Some(b)) => (a - b).abs() > 0.75,
                (a, b) => a != b,
            };
            if moved_enough || prev.over_rail != st.over_rail || prev.scrubbing != st.scrubbing {
                interaction.set(st);
                cx.notify(panel_view_id);
            }
        }
    });

    // 4. Releasing the mouse ends drag-scrubbing cleanly anywhere in the window.
    window.on_mouse_event({
        let interaction = interaction.clone();
        move |event: &MouseUpEvent, phase, _, cx| {
            if !phase.bubble() || event.button != MouseButton::Left {
                return;
            }
            let mut st = interaction.get();
            if st.scrubbing {
                st.scrubbing = false;
                interaction.set(st);
                cx.notify(panel_view_id);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_now() -> DateTime<FixedOffset> {
        let tz = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
        tz.with_ymd_and_hms(2026, 9, 20, 15, 30, 0)
            .single()
            .expect("valid local datetime")
    }

    fn ts(year: i32, month: u32, day: u32, hour: u32, min: u32) -> i64 {
        let tz = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
        tz.with_ymd_and_hms(year, month, day, hour, min, 0)
            .single()
            .expect("valid timestamp")
            .timestamp_millis()
    }

    fn item(id: &str, last_copied_at: i64, pin: Option<&str>) -> ClipboardItem {
        ClipboardItem {
            id: id.into(),
            application: None,
            first_copied_at: last_copied_at - 1_000,
            last_copied_at,
            number_of_copies: 1,
            pin: pin.map(str::to_string),
            title: id.into(),
            contents: Vec::new(),
            sync_timestamp: last_copied_at,
            sync_source: None,
            sync_deleted: false,
        }
    }

    #[test]
    fn builds_adaptive_groups_and_shows_prior_year_once_above_first_month() {
        let now = fixed_now(); // 2026-09-20 15:30 +08:00
        let items = vec![
            item("p1", ts(2026, 8, 1, 12, 0), Some("a")),
            item("t1", ts(2026, 9, 20, 14, 0), None),
            item("t2", ts(2026, 9, 20, 9, 15), None),
            item("y1", ts(2026, 9, 19, 18, 0), None),
            item("d1", ts(2026, 9, 16, 11, 0), None),
            item("m9", ts(2026, 9, 5, 10, 0), None),
            item("m8", ts(2026, 8, 1, 12, 0), None),
            item("old12", ts(2025, 12, 10, 8, 30), None),
            item("old11", ts(2025, 11, 20, 9, 0), None),
            item("old10", ts(2025, 10, 5, 10, 0), None),
        ];

        let index = TimelineIndex::build(&items, "lastCopiedAt", false, now);
        let summary: Vec<(&str, Option<&str>, usize, usize)> = index
            .groups
            .iter()
            .map(|g| {
                (
                    g.label.as_str(),
                    g.year_caption.as_deref(),
                    g.start_row,
                    g.end_row,
                )
            })
            .collect();

        assert_eq!(
            summary,
            vec![
                ("置顶", None, 0, 1),
                ("今天", None, 1, 3),
                ("昨天", None, 3, 4),
                ("9/16", None, 4, 5),
                ("9月", None, 5, 6),
                ("8月", None, 6, 7),
                ("12月", Some("2025"), 7, 8),
                ("11月", None, 8, 9),
                ("10月", None, 9, 10),
            ]
        );
    }

    #[test]
    fn non_chronological_modes_skip_sticky_groups_but_keep_row_timestamps() {
        let now = fixed_now();
        let items = vec![
            item("a", ts(2026, 8, 1, 12, 0), None),
            item("b", ts(2026, 9, 20, 14, 0), None),
        ];

        let searching = TimelineIndex::build(&items, "lastCopiedAt", true, now);
        assert!(searching.groups.is_empty());
        assert_eq!(searching.row_timestamps.len(), 2);

        let by_copies = TimelineIndex::build(&items, "numberOfCopies", false, now);
        assert!(by_copies.groups.is_empty());
        assert_eq!(by_copies.row_timestamps.len(), 2);
    }

    #[test]
    fn sticky_label_sticks_then_gets_pushed_off_by_next_group() {
        let groups = vec![
            TimeGroup {
                label: "9月".into(),
                year_caption: None,
                kind: GroupKind::Time,
                granularity: BucketGranularity::Month,
                start_row: 0,
                end_row: 10,
            },
            TimeGroup {
                label: "8月".into(),
                year_caption: None,
                kind: GroupKind::Time,
                granularity: BucketGranularity::Month,
                start_row: 10,
                end_row: 20,
            },
        ];
        let row_h: f32 = 30.0;
        let stuck_y: f32 = STICKY_TOP;
        let gap: f32 = GROUP_LABEL_GAP;
        let viewport_h: f32 = 300.0;

        let mid = sticky_group_positions(&groups, 120.0, viewport_h, row_h, stuck_y, gap);
        assert_eq!(mid.len(), 2);
        assert_eq!(mid[0].group.label, "9月");
        assert!((mid[0].y - stuck_y).abs() < 0.01);
        assert!(mid[0].is_stuck);
        assert_eq!(mid[1].group.label, "8月");
        assert!(!mid[1].is_stuck);

        let handoff = sticky_group_positions(&groups, 286.0, viewport_h, row_h, stuck_y, gap);
        assert_eq!(handoff.len(), 2);
        assert!(handoff[0].is_pushing_out);
        assert!(handoff[0].y < stuck_y);
        assert!(
            ((handoff[1].y - (handoff[0].y + handoff[0].height)) - gap).abs() < 0.01,
            "incoming label should touch outgoing label with exact gap: {handoff:?}"
        );

        let aug = sticky_group_positions(&groups, 330.0, viewport_h, row_h, stuck_y, gap);
        assert_eq!(aug.len(), 1);
        assert_eq!(aug[0].group.label, "8月");
        assert!((aug[0].y - stuck_y).abs() < 0.01);
        assert!(aug[0].is_stuck);
    }

    #[test]
    fn scrub_and_hover_row_mappings_clamp_safely() {
        assert_eq!(scrub_target_scroll_y(0.0, 400.0, 1000.0), 0.0);
        assert_eq!(scrub_target_scroll_y(400.0, 400.0, 1000.0), 1000.0);
        assert_eq!(scrub_target_scroll_y(200.0, 400.0, 1000.0), 500.0);
        assert_eq!(scrub_row_for_y(0.0, 400.0, 100), Some(0));
        assert_eq!(scrub_row_for_y(400.0, 400.0, 100), Some(99));
        assert_eq!(scrub_row_for_y(200.0, 400.0, 0), None);

        assert_eq!(hover_row_for_y(15.0, 0.0, 30.0, 10), Some(0));
        assert_eq!(hover_row_for_y(45.0, 60.0, 30.0, 10), Some(3));
        assert_eq!(hover_row_for_y(999.0, 60.0, 30.0, 10), Some(9));
    }

    #[test]
    fn hover_time_formats_compact_date_and_clock() {
        let now = fixed_now();
        assert_eq!(
            format_hover_time(ts(2026, 8, 1, 12, 5), now, true),
            HoverTimeLabel {
                date: Some("8/1".into()),
                time: "12:05".into(),
            }
        );
        assert_eq!(
            format_hover_time(ts(2026, 9, 20, 9, 4), now, false),
            HoverTimeLabel {
                date: None,
                time: "09:04".into(),
            }
        );
        assert_eq!(
            format_hover_time(ts(2025, 12, 31, 23, 59), now, true),
            HoverTimeLabel {
                date: Some("12/31".into()),
                time: "23:59".into(),
            }
        );
    }
}
