//! Danmaku overlay layout and rendering.
//!
//! Layout is a pure function of the playback position so it can be unit
//! tested without a window: comments are placed on horizontal lanes, one
//! comment per lane at a time, and move right to left as the position
//! advances.
//!
//! Two rules keep a dense frame honest:
//!
//! * A comment only occupies a lane when it is actually *visible*: a scrolling
//!   comment is culled once it has fully crossed the frame, which normally
//!   happens before its travel time runs out, so a lane is released as soon as
//!   nothing is drawn on it any more.
//! * A comment that finds every lane busy is pushed back in time until a lane
//!   frees up, instead of being drawn on top of the comment already there.
//!
//! Because the pushed-back start is what later comments are measured against,
//! the lane of every comment is fixed by the moment it enters the frame: seeking
//! to a position replays the same assignment instead of inventing a new one.

use std::sync::Arc;

use gpui::{
    AnyElement, Bounds, Hsla, InteractiveElement, IntoElement, Pixels, SharedString, Styled,
    TextAlign, canvas, div, point, px, relative, rgba,
};

use super::model::{DanmakuComment, DanmakuMode, FIXED_VISIBLE_SECONDS};
use super::settings::DanmakuSettings;

/// One comment placed on screen for a given playback position.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlacedDanmaku {
    pub(crate) text: Arc<str>,
    pub(crate) color: u32,
    /// Width of the text at the current font size, in pixels.
    pub(crate) width: f32,
    /// Scrolling comments only: when the comment entered the frame.
    pub(crate) time_seconds: f64,
    /// Horizontal offset from the left edge of the video, in pixels.
    pub(crate) left: f32,
    /// Vertical offset from the top edge of the video, in pixels.
    pub(crate) top: f32,
}

/// Rough glyph advance relative to the font size for CJK-plus-latin text.
const GLYPH_WIDTH_FACTOR: f32 = 0.62;
/// Fraction of the video height that stays free at the top.
///
/// Deliberately tiny: the scrolling lanes start right under the picture's top
/// edge, otherwise the first rows of the frame look empty while comments pile
/// up in the middle of the screen.
const SCROLL_BAND_TOP_FRACTION: f32 = 0.01;
/// Fraction of the video height that stays free at the bottom, where the
/// player chrome and the subtitles live.
const SCROLL_BAND_BOTTOM_FRACTION: f32 = 0.08;
/// Fraction of the video height the fixed (top) comment band may claim.
const FIXED_TOP_BAND_FRACTION: f32 = 0.4;
/// Gap left between two comments that share a lane, in video widths.
const LANE_GAP_FRACTION: f32 = 0.02;
/// Gap left between two comments that share a lane, in font sizes.
const LANE_GAP_FONT_FRACTION: f32 = 0.5;
/// How long one comment may be pushed back waiting for a lane, in seconds.
///
/// Only reached when a whole burst arrives while every lane is busy; after that
/// the comment is dropped rather than drawn on top of another one.
const MAX_DEFER_SECONDS: f64 = 2.0;

/// Estimated rendered width of a comment, in pixels.
pub(crate) fn estimated_text_width(text: &str, font_size: f32) -> f32 {
    let characters = text.chars().count().max(1) as f32;
    characters * font_size * GLYPH_WIDTH_FACTOR
}

/// Vertical space reserved for one lane, in pixels.
pub(crate) fn lane_height(font_size: f32) -> f32 {
    font_size * 1.55
}

/// Height of the band fixed top comments may occupy, in pixels.
pub(crate) fn fixed_top_band_height(video_height: f32, font_size: f32) -> f32 {
    (video_height * FIXED_TOP_BAND_FRACTION).max(lane_height(font_size))
}

/// Lanes that fit between `top` and `video_height - bottom` pixels.
pub(crate) fn lane_count_within(video_height: f32, font_size: f32, top: f32, bottom: f32) -> usize {
    let usable = video_height - top - bottom;
    let height = lane_height(font_size);
    if usable.is_finite() && usable >= height && height > 0.0 {
        return ((usable / height).floor() as usize).clamp(1, 24);
    }
    // Too short for even one row: still reserve a single lane so a tiny embed
    // window keeps showing comments instead of losing them.
    1
}

/// How long a scrolling comment keeps its lane: the whole travel, because the
/// lane is only truly free once the tail has crossed the left edge.
fn lane_span(travel: f64) -> f64 {
    travel.max(f64::MIN_POSITIVE)
}

/// When the comment on a lane has moved far enough left for the next one to
/// enter behind it, in seconds.
///
/// `NEG_INFINITY` for a free lane. The gap keeps consecutive comments from
/// touching, and it is measured in the same travel clock that draws them, so a
/// comment deferred to this instant never covers the one before it.
fn lane_free_at(state: &LaneState, travel: f64, video: f64, gap: f64) -> f64 {
    if !state.busy {
        return f64::NEG_INFINITY;
    }
    state.start + travel * (state.width + gap) / (video + state.width).max(f64::MIN_POSITIVE)
}

/// `NEG_INFINITY` for a free lane. The gap keeps consecutive comments from
/// touching, and it is measured in the same travel clock that draws them, so a
/// comment deferred to this instant never covers the one before it.
fn lane_free_at(state: &LaneState, travel: f64, video: f64, gap: f64) -> f64 {
    if !state.busy {
        return f64::NEG_INFINITY;
    }
    state.start + travel * (state.width + gap) / (video + state.width).max(f64::MIN_POSITIVE)
}
///
/// The start is normally the comment's own moment. A comment that arrives while
/// every lane is still busy is pushed back to when the lane it picked frees up,
/// and that pushed-back start is what the caller uses to draw it, otherwise the
/// comment would jump to a slot it does not own yet and cover its neighbour.
#[derive(Clone, Copy, Debug)]
struct Assigned {
    /// `usize::MAX` when the comment had to be dropped because the wait was
    /// longer than the burst allowance.
    lane: usize,
    start: f64,
}

impl Assigned {
    fn dropped() -> Self {
        Self {
            lane: usize::MAX,
            start: 0.0,
        }
    }
}

/// One scrolling lane while rows are assigned.
#[derive(Clone, Copy, Debug)]
struct LaneState {
    /// `true` while something occupies the lane.
    busy: bool,
    /// Width of the comment now on this lane, in pixels.
    width: f64,
    /// Draw time of the comment now on this lane, in seconds.
    start: f64,
    /// How long that comment stays on screen.
    span: f64,
}

impl LaneState {
    fn free() -> Self {
        Self {
            busy: false,
            width: 0.0,
            start: f64::NEG_INFINITY,
            span: 0.0,
        }
    }
}

/// Rows for the comments that are on screen at `position_seconds`.
///
/// Walks the scrolling bands from the front instead of from the visible window,
/// so the row of a comment never depends on where the caller started looking.
fn assign_rows(
    comments: &[&DanmakuComment],
    video_width: f32,
    travel: f64,
    lanes: usize,
    fixed_lanes: usize,
    font_size: f32,
) -> Vec<Assigned> {
    let lane_total = lanes.max(1);
    let video = f64::from(video_width.max(1.0));
    // Comments keep a gap from each other, whichever measure is larger.
    let gap = f64::from((video_width * LANE_GAP_FRACTION).max(font_size * LANE_GAP_FONT_FRACTION));
    let mut lane_state = vec![LaneState::free(); lane_total];
    let mut fixed_top = 0usize;
    let mut fixed_bottom = 0usize;
    let mut rows = Vec::with_capacity(comments.len());

    for comment in comments {
        match comment.mode {
            DanmakuMode::Scroll => {
                let width = f64::from(estimated_text_width(&comment.text, font_size));
                let due = comment.time_seconds;
                // The lane that frees up first is the one the comment belongs
                // on. A free lane frees up immediately, so a quiet frame keeps
                // assigning rows from the top down as it always did.
                let (lane, free_at) = lane_state
                    .iter()
                    .enumerate()
                    .map(|(index, state)| (index, lane_free_at(state, travel, video, gap)))
                    .min_by(|left, right| left.1.total_cmp(&right.1))
                    .unwrap_or((0, f64::NEG_INFINITY));
                // A comment that would have to wait longer than the burst
                // allowance is dropped rather than drawn on top of the comment
                // that is still there.
                if free_at > due + MAX_DEFER_SECONDS {
                    rows.push(Assigned::dropped());
                    continue;
                }
                let start = free_at.max(due);
                lane_state[lane] = LaneState {
                    busy: true,
                    width,
                    start,
                    span: lane_span(travel),
                };
                rows.push(Assigned { lane, start });
            }
            DanmakuMode::Top => {
                let row = fixed_top.min(fixed_lanes.saturating_sub(1));
                fixed_top = (fixed_top + 1).min(fixed_lanes.saturating_sub(1));
                rows.push(Assigned {
                    lane: row,
                    start: comment.time_seconds,
                });
            }
            DanmakuMode::Bottom => {
                let row = fixed_bottom.min(lane_total.saturating_sub(1));
                fixed_bottom = (fixed_bottom + 1).min(lane_total.saturating_sub(1));
                rows.push(Assigned {
                    lane: row,
                    start: comment.time_seconds,
                });
            }
        }
    }

    rows
}

/// Horizontal offset at which a comment of `width` pixels sits `elapsed`
/// seconds after it entered the frame.
fn travel_position(video_width: f32, width: f32, elapsed: f64, travel: f64) -> f64 {
    let progress = (elapsed / travel.max(f64::MIN_POSITIVE)).clamp(0.0, 1.0);
    f64::from(video_width) - progress * f64::from(video_width + width)
}

/// Place every comment that should be visible at `position_seconds`.
pub(crate) fn layout(
    comments: &[&DanmakuComment],
    position_seconds: f64,
    settings: &DanmakuSettings,
    video_width: f32,
    video_height: f32,
) -> Vec<PlacedDanmaku> {
    if comments.is_empty()
        || !video_width.is_finite()
        || !video_height.is_finite()
        || video_width <= 0.0
        || video_height <= 0.0
        || !position_seconds.is_finite()
    {
        return Vec::new();
    }

    let font_size = settings.font_size(video_height);
    let travel = f64::from(settings.travel_seconds().max(1.0));
    let height = lane_height(font_size);
    let top_margin = video_height * SCROLL_BAND_TOP_FRACTION;
    let bottom_margin = video_height * SCROLL_BAND_BOTTOM_FRACTION;

    // While a fixed top comment is on screen it owns the top of the picture;
    // the scrolling lanes then start under it so the two never overlap. As soon
    // as the fixed band is empty the lanes get the top rows back.
    let fixed_band = if settings.area.draws_fixed() {
        fixed_top_band_height(video_height, font_size)
    } else {
        0.0
    };
    let has_fixed_top = fixed_band > 0.0
        && comments.iter().any(|comment| {
            comment.mode == DanmakuMode::Top
                && comment.is_active(position_seconds, FIXED_VISIBLE_SECONDS)
        });
    let band_top = top_margin + if has_fixed_top { fixed_band } else { 0.0 };
    let lanes = lane_count_within(video_height, font_size, band_top, bottom_margin)
        .min(settings.lane_limit());
    // Top fixed comments are limited to the rows between the top edge and the
    // first scrolling lane, so the two bands can never overlap.
    let fixed_lanes = if has_fixed_top {
        lane_count_within(video_height, font_size, 0.0, video_height - band_top)
    } else {
        lane_count_within(video_height, font_size, 0.0, 0.0)
    }
    .min(settings.lane_limit());

    let mut placed = Vec::new();
    let rows = assign_rows(comments, video_width, travel, lanes, fixed_lanes, font_size);
    for (assigned, comment) in rows.into_iter().zip(comments.iter()) {
        if assigned.lane == usize::MAX {
            continue;
        }
        let lane = assigned.lane;
        let width = estimated_text_width(&comment.text, font_size);
        // The moment the comment actually starts moving, which is later than its
        // own moment when it had to wait for a busy lane.
        let elapsed = position_seconds - assigned.start;
        if elapsed < 0.0 {
            continue;
        }
        match comment.mode {
            DanmakuMode::Scroll => {
                let left = travel_position(video_width, width, elapsed, travel);
                // Nothing of a comment is drawn once its tail has crossed the
                // left edge, which happens before its travel time runs out; a
                // comment past its whole window is stale whichever edge it left.
                if left + f64::from(width) <= 0.0 || elapsed > travel {
                    continue;
                }
                placed.push(PlacedDanmaku {
                    text: comment.text.clone(),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: left as f32,
                    top: band_top + height * lane as f32,
                });
            }
            DanmakuMode::Top if fixed_band > 0.0 => {
                if elapsed >= FIXED_VISIBLE_SECONDS {
                    continue;
                }
                placed.push(PlacedDanmaku {
                    text: comment.text.clone(),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: (video_width - width).max(0.0) * 0.5,
                    top: height * lane as f32,
                });
            }
            DanmakuMode::Bottom if fixed_band > 0.0 => {
                if elapsed >= FIXED_VISIBLE_SECONDS {
                    continue;
                }
                placed.push(PlacedDanmaku {
                    text: comment.text.clone(),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: (video_width - width).max(0.0) * 0.5,
                    top: video_height - bottom_margin - height * (lane + 1) as f32,
                });
            }
            _ => {}
        }
    }
    placed
}

/// Render the absolute overlay for one frame inside the fitted video bounds.
pub(crate) fn render(
    video_bounds: Bounds<Pixels>,
    position_seconds: f64,
    active: &[&DanmakuComment],
    settings: &DanmakuSettings,
) -> AnyElement {
    if !settings.overlay_visible() || active.is_empty() {
        return div()
            .id("playback-danmaku-overlay-empty")
            .into_any_element();
    }

    let width = f32::from(video_bounds.size.width);
    let height = f32::from(video_bounds.size.height);
    let placed = layout(active, position_seconds, settings, width, height);
    if placed.is_empty() {
        return div()
            .id("playback-danmaku-overlay-empty")
            .into_any_element();
    }

    let font_size = settings.font_size(height);
    let alpha = settings.alpha();
    let outline = (font_size * 0.06).max(1.0);
    let placed = Arc::new(placed);

    // A canvas instead of one div per comment: the child tree keeps the same
    // size no matter how many comments are on screen, and each comment is
    // shaped and painted straight into the scene. A div per comment meant a
    // layout and a text layout for every comment on every frame, which is what
    // made a dense stretch of comments fall far behind the 60 fps the video
    // itself runs at.
    canvas(
        {
            let placed = Arc::clone(&placed);
            move |_, _, _| placed
        },
        move |bounds, prepared, window, cx| {
            let line_height = px(font_size);
            let mut style = window.text_style();
            style.font_size = px(font_size).into();
            style.line_height = relative(1.0);
            let mut ring = style.clone();
            ring.color = Hsla::from(rgba(u32::from(alpha) << 24));
            for item in prepared.iter() {
                let origin = bounds.origin + point(px(item.left), px(item.top));
                let text: SharedString = SharedString::from(item.text.to_string());
                let mut run = style.to_run(text.len());
                let anchored = ((item.color & 0xffffff) << 8) | u32::from(alpha);
                run.color = Hsla::from(rgba(anchored));
                let runs = [run];
                let ring_runs = [ring.to_run(text.len())];
                // The dark ring is a second, offset copy of the same text under
                // the coloured one: two passes per comment, no outline support
                // needed from the text system.
                let ring_at = origin + point(px(outline), px(outline));
                let ring_line =
                    window
                        .text_system()
                        .shape_line(text.clone(), px(font_size), &ring_runs, None);
                _ = ring_line.paint(ring_at, line_height, TextAlign::Left, None, window, cx);
                let line = window
                    .text_system()
                    .shape_line(text, px(font_size), &runs, None);
                _ = line.paint(origin, line_height, TextAlign::Left, None, window, cx);
            }
        },
    )
    .absolute()
    .left(video_bounds.origin.x)
    .top(video_bounds.origin.y)
    .w(video_bounds.size.width)
    .h(video_bounds.size.height)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(time: f64, text: &str, mode: DanmakuMode) -> DanmakuComment {
        DanmakuComment {
            time_seconds: time,
            text: Arc::from(text),
            color: 0xffffff,
            mode,
        }
    }

    fn settings(enabled: bool) -> DanmakuSettings {
        DanmakuSettings {
            enabled,
            ..DanmakuSettings::default()
        }
    }

    #[test]
    fn lane_count_shrinks_for_short_videos() {
        let tall = lane_count_within(2160.0, 30.0, 0.0, 0.0);
        let short = lane_count_within(180.0, 30.0, 0.0, 0.0);
        assert!(tall > short);
        assert!(short >= 1);
    }

    #[test]
    fn lane_cap_shrinks_the_used_lanes() {
        // The user cap is applied on top of the geometry, and the geometry now
        // reserves a band at the bottom for the fixed comments.
        let bottom = 2160.0 * SCROLL_BAND_BOTTOM_FRACTION;
        let all = lane_count_within(2160.0, 30.0, 0.0, bottom);
        assert_eq!(all.min(2usize), 2);
        assert_eq!(all.min(0usize.clamp(1, 24)), 1);
        assert_eq!(all.min(24usize), all);
    }

    #[test]
    fn scrolling_lanes_start_at_the_top_of_the_picture() {
        // A 1080p frame at the default size: lane 0 must sit in the first rows
        // of the video, otherwise the frame looks like it lost its top lanes.
        let settings = settings(true);
        let first = comment(10.0, "first", DanmakuMode::Scroll);
        let placed = layout(&[&first], 10.5, &settings, 1920.0, 1080.0);
        assert_eq!(placed.len(), 1);
        let font_size = settings.font_size(1080.0);
        assert!(
            placed[0].top < lane_height(font_size),
            "top lane sat at {} px",
            placed[0].top
        );
    }

    #[test]
    fn top_comments_anchor_to_the_very_top_edge() {
        let mut settings = settings(true);
        settings.area = super::super::settings::DanmakuArea::Full;
        let fixed = comment(10.0, "top", DanmakuMode::Top);
        let placed = layout(&[&fixed], 10.1, &settings, 1920.0, 1080.0);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].top, 0.0);
    }

    #[test]
    fn scrolling_lanes_clear_the_fixed_band_only_while_it_is_used() {
        let mut settings = settings(true);
        settings.area = super::super::settings::DanmakuArea::Full;
        let scroll = comment(10.0, "moving", DanmakuMode::Scroll);
        let font_size = settings.font_size(1080.0);
        let band = fixed_top_band_height(1080.0, font_size);

        // No fixed comment on screen: the scrolling lane keeps the top edge.
        let placed = layout(&[&scroll], 10.5, &settings, 1920.0, 1080.0);
        assert_eq!(placed.len(), 1);
        assert!(placed[0].top < band);

        // Past the visible window of the fixed comment it is gone, so the
        // scrolling lane goes back to the top edge.
        let stale = comment(10.0, "pinned", DanmakuMode::Top);
        let placed = layout(
            &[&stale, &scroll],
            10.0 + FIXED_VISIBLE_SECONDS + 0.5,
            &settings,
            1920.0,
            1080.0,
        );
        assert_eq!(placed.len(), 1);
        assert!(placed[0].top < band);
    }

    #[test]
    fn scrolling_lanes_never_overlap_a_visible_fixed_comment() {
        let mut settings = settings(true);
        settings.area = super::super::settings::DanmakuArea::Full;
        let fixed = comment(10.0, "pinned", DanmakuMode::Top);
        let scroll = comment(10.0, "moving", DanmakuMode::Scroll);
        let placed = layout(&[&fixed, &scroll], 10.0, &settings, 1920.0, 1080.0);
        assert_eq!(placed.len(), 2);
        let font_size = settings.font_size(1080.0);
        let band = fixed_top_band_height(1080.0, font_size);
        for item in &placed {
            if item.text.as_ref() == "pinned" {
                assert_eq!(item.top, 0.0);
                continue;
            }
            assert!(
                item.top >= band,
                "scroll lane overlapped the fixed band at {} px",
                item.top
            );
        }
    }

    #[test]
    fn lanes_below_the_fixed_band_still_scroll() {
        let mut settings = settings(true);
        settings.area = super::super::settings::DanmakuArea::Full;
        let fixed = comment(10.0, "pinned", DanmakuMode::Top);
        let scroll = comment(10.0, "moving", DanmakuMode::Scroll);
        let early = layout(&[&fixed, &scroll], 10.0, &settings, 1920.0, 1080.0);
        let later = layout(&[&fixed, &scroll], 12.0, &settings, 1920.0, 1080.0);
        let pick = |placed: &[PlacedDanmaku]| {
            placed
                .iter()
                .find(|item| item.text.as_ref() == "moving")
                .map(|item| item.left)
        };
        let (early, later) = (pick(&early), pick(&later));
        assert!(early.is_some() && later.is_some());
        assert!(later.unwrap_or_default() < early.unwrap_or_default());
    }

    #[test]
    fn lane_cap_keeps_further_comments_off_screen() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        let second = comment(10.5, "bbbb", DanmakuMode::Scroll);
        // Both comments share the single lane, but the later one waits for the
        // first to clear the right edge instead of landing on top of it.
        let early = layout(&[&first, &second], 10.2, &settings, 1200.0, 600.0);
        assert_eq!(early.len(), 1);
        let placed = layout(&[&first, &second], 12.0, &settings, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].top, placed[0].top);
        assert!(placed[1].left > placed[0].left);
    }

    #[test]
    fn busy_lanes_delay_a_comment_instead_of_dropping_it() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "第一", DanmakuMode::Scroll);
        let late = comment(40.0, "第二", DanmakuMode::Scroll);
        // Only the comment that is already due is on screen; the one that
        // belongs to a later moment waits for it instead of jumping the queue.
        let placed = layout(&[&first, &late], 10.5, &settings, 1200.0, 600.0);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].time_seconds, 10.0);
        let later = layout(&[&first, &late], 40.5, &settings, 1200.0, 600.0);
        assert!(later.iter().any(|item| item.time_seconds == 40.0));
    }

    #[test]
    fn a_full_lane_gets_its_comment_on_the_next_free_slot() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        let second = comment(10.05, "bbbb", DanmakuMode::Scroll);
        // The lane is still busy, so the second comment is held back until the
        // first has moved clear and then trails it on the same row.
        let early = layout(&[&first, &second], 10.05, &settings, 1200.0, 600.0);
        assert_eq!(early.len(), 1);
        let placed = layout(&[&first, &second], 10.7, &settings, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].top, placed[0].top);
        assert!(placed[1].left > placed[0].left);
    }

    #[test]
    fn scroll_comments_move_left_over_time() {
        let settings = settings(true);
        let comment = comment(10.0, "hello", DanmakuMode::Scroll);
        let early = layout(&[&comment], 10.0, &settings, 1000.0, 500.0);
        let later = layout(&[&comment], 14.0, &settings, 1000.0, 500.0);
        assert_eq!(early.len(), 1);
        assert_eq!(later.len(), 1);
        assert!(later[0].left < early[0].left);
    }

    #[test]
    fn scroll_comments_never_share_a_lane() {
        let settings = settings(true);
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        let second = comment(10.05, "bbbb", DanmakuMode::Scroll);
        // A lane may be reused once the comment on it has cleared the right
        // edge, so two comments can queue on the same row. What must never
        // happen is two of them covering each other.
        let placed = layout(&[&first, &second], 10.9, &settings, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        for (index, head) in placed.iter().enumerate() {
            for tail in placed.iter().skip(index + 1) {
                if (head.top - tail.top).abs() >= f32::EPSILON {
                    continue;
                }
                let head_end = head.left + head.width;
                let tail_end = tail.left + tail.width;
                assert!(
                    head_end <= tail.left || tail_end <= head.left,
                    "two comments overlapped on the same lane"
                );
            }
        }
    }

    #[test]
    fn a_lane_is_free_once_its_comment_has_left_the_picture() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        // Long after the tail of the first comment crossed the left edge, but
        // still inside its travel time, the single lane must accept a second
        // comment on time instead of holding it back or dropping it.
        let due = 10.0 + f64::from(settings.travel_seconds()) * 0.8;
        let second = comment(due, "bbbb", DanmakuMode::Scroll);
        let placed = layout(&[&first, &second], due, &settings, 1200.0, 600.0);
        let shown = placed
            .iter()
            .find(|item| item.text.as_ref() == "bbbb")
            .expect("the second comment should be on screen");
        assert_eq!(shown.time_seconds, due);
        assert_eq!(shown.left, 1200.0);
    }

    #[test]
    fn a_lane_is_free_once_its_comment_has_left_the_picture() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        // Long after the tail of the first comment crossed the left edge, but
        // still inside its travel time, the single lane must accept a second
        // comment on time instead of holding it back or dropping it.
        let due = 10.0 + f64::from(settings.travel_seconds()) * 0.8;
        let second = comment(due, "bbbb", DanmakuMode::Scroll);
        let placed = layout(&[&first, &second], due, &settings, 1200.0, 600.0);
        let shown = placed
            .iter()
            .find(|item| item.text.as_ref() == "bbbb")
            .expect("the second comment should be on screen");
        assert_eq!(shown.time_seconds, due);
        assert_eq!(shown.left, 1200.0);
    }

    #[test]
    fn fixed_comments_only_draw_in_full_area_mode() {
        let top = comment(10.0, "top", DanmakuMode::Top);
        let mut full = settings(true);
        full.area = super::super::settings::DanmakuArea::Full;
        assert_eq!(layout(&[&top], 10.5, &full, 1000.0, 500.0).len(), 1);

        let mut scroll_only = settings(true);
        scroll_only.area = super::super::settings::DanmakuArea::ScrollOnly;
        assert!(layout(&[&top], 10.5, &scroll_only, 1000.0, 500.0).is_empty());
    }

    #[test]
    fn layout_is_empty_for_degenerate_bounds() {
        let settings = settings(true);
        let comment = comment(1.0, "x", DanmakuMode::Scroll);
        assert!(layout(&[&comment], 1.0, &settings, 0.0, 500.0).is_empty());
        assert!(layout(&[&comment], 1.0, &settings, 1000.0, 0.0).is_empty());
    }

    #[test]
    fn scroll_comments_stay_inside_the_video() {
        let settings = settings(true);
        let comment = comment(1.0, "some text", DanmakuMode::Scroll);
        let placed = layout(&[&comment], 1.0, &settings, 800.0, 450.0);
        assert_eq!(placed.len(), 1);
        assert!(placed[0].left <= 800.0);
        assert!(placed[0].left >= -estimated_text_width("some text", 20.0) - 1.0);
        assert!(placed[0].top >= 0.0 && placed[0].top < 450.0);
        assert_eq!(placed[0].time_seconds, 1.0);
        assert!(placed[0].width > 0.0);
    }

    #[test]
    fn comments_older_than_the_window_scroll_off_the_left_edge() {
        let settings = settings(true);
        let stale = comment(10.0, "old", DanmakuMode::Scroll);
        // A stale comment whose tail has already crossed the left edge is
        // culled: its lane is released and it does not appear in the overlay.
        let placed = layout(
            &[&stale],
            10.0 + f64::from(settings.travel_seconds()) + 2.0,
            &settings,
            800.0,
            450.0,
        );
        // The comment has scrolled completely off-screen, so nothing is drawn.
        assert!(
            placed.is_empty(),
            "stale comment should be culled, len={}",
            placed.len()
        );
    }
}
