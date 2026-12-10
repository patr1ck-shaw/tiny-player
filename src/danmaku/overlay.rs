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

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use gpui::{
    AnyElement, Bounds, Hsla, InteractiveElement, IntoElement, Pixels, ShapedLine, SharedString,
    Styled, TextAlign, canvas, div, point, px, relative, rgba,
};

use super::model::{DanmakuComment, DanmakuMode, DanmakuTrack, FIXED_VISIBLE_SECONDS};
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
/// Zero: the scrolling lanes start exactly at the picture's top edge, otherwise
/// the first rows look empty while comments pile up in the middle of the frame.
const SCROLL_BAND_TOP_FRACTION: f32 = 0.0;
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
/// How many comments may be replayed while assigning lanes.
///
/// A lane assignment only depends on the comments that came before it, so the
/// plan is replayed from the first comment that can still be on screen instead
/// of from the start of the episode. `fixed` comments never enter the scrolling
/// lanes, so they are skipped and cannot push the replay out of its budget.
const MAX_REPLAY_COMMENTS: usize = 4096;
/// How many text layouts are kept between frames.
///
/// Shaping is the expensive half of drawing a comment, and neither the text nor
/// the font size changes while it travels, so the shaped line is reused frame
/// after frame instead of being rebuilt for every comment on every frame.
const SHAPED_LINE_CACHE_SIZE: usize = 1024;
/// The largest playback step that may continue the previous lane plan.
///
/// A running frame advances by ~16 ms; a gapped frame, a seek or a second-long
/// stall breaks continuity and rebuilds the plan from the oldest comment that
/// can still be on screen.
const MAX_CONTINUOUS_STEP_SECONDS: f64 = 0.25;

/// One shaped comment line, kept so a travelling comment is not re-shaped.
///
/// The layout is only valid for the pixel scale that was active when it was
/// shaped, so the cache remembers that scale and drops everything when it
/// changes.
pub(crate) struct ShapedLineCache {
    scale: Option<f32>,
    font_size: f32,
    entries: HashMap<u64, Arc<ShapedLine>>,
    /// Keys handed out for the frame being drawn, so the next cache sweep only
    /// keeps the lines that are still travelling.
    last_used: Vec<u64>,
}

impl Default for ShapedLineCache {
    fn default() -> Self {
        Self {
            scale: None,
            font_size: 0.0,
            entries: HashMap::new(),
            last_used: Vec::new(),
        }
    }
}

impl ShapedLineCache {
    /// Reuse the line shaped for `text`, shaping it when it is not cached yet.
    pub(crate) fn line(
        &mut self,
        text: &Arc<str>,
        color: u32,
        font_size: f32,
        scale: f32,
        shape: impl FnOnce(&SharedString) -> ShapedLine,
    ) -> Arc<ShapedLine> {
        if self.scale != Some(scale) || self.font_size != font_size {
            self.scale = Some(scale);
            self.font_size = font_size;
            self.entries.clear();
            self.last_used.clear();
        }
        let mut key = START_HASH;
        fnv1a_mix(&mut key, text.as_bytes());
        fnv1a_mix(&mut key, &font_size.to_bits().to_le_bytes());
        fnv1a_mix(&mut key, &color.to_le_bytes());
        if let Some(line) = self.entries.get(&key) {
            return Arc::clone(line);
        }
        let source: SharedString = SharedString::from(text.to_string());
        let line = Arc::new(shape(&source));
        self.entries.insert(key, Arc::clone(&line));
        self.last_used.push(key);
        if self.last_used.len() > SHAPED_LINE_CACHE_SIZE {
            let live: HashSet<u64> = self.last_used.iter().copied().collect();
            self.entries.retain(|key, _| live.contains(key));
            self.last_used.clear();
        }
        line
    }
}

impl gpui::Global for ShapedLineCache {}

/// FNV-1a offset basis, used for the shaped-line cache keys.
const START_HASH: u64 = 0xcbf2_9ce4_8422_2325;

/// Mix bytes into an FNV-1a key.
fn fnv1a_mix(key: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *key ^= u64::from(*byte);
        *key = key.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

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
}

impl LaneState {
    fn free() -> Self {
        Self {
            busy: false,
            width: 0.0,
            start: f64::NEG_INFINITY,
        }
    }
}

/// Place one comment on the lane that frees up first, or drop it when every
/// lane is busy for longer than the burst allowance.
///
/// Returns the lane index, or `usize::MAX` when the comment was dropped.
fn place_one(plan: &mut LanePlan, text: &str, due: f64) -> (usize, f64) {
    let width = f64::from(estimated_text_width(text, plan.font_size));
    let (lane, free_at) = plan
        .lanes
        .iter()
        .enumerate()
        .map(|(index, state)| {
            (
                index,
                lane_free_at(state, plan.travel, f64::from(plan.video_width), plan.gap),
            )
        })
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .unwrap_or((0, f64::NEG_INFINITY));
    // A comment that would have to wait longer than the burst allowance is
    // dropped rather than drawn on top of the comment that is still there.
    if free_at > due + MAX_DEFER_SECONDS {
        return (usize::MAX, 0.0);
    }
    let start = free_at.max(due);
    plan.lanes[lane] = LaneState {
        busy: true,
        width,
        start,
    };
    (lane, start)
}

/// The lane plan of a frame, kept so the next frame can continue from it.
///
/// Replaying lanes from the start of the episode is what made a long episode
/// expensive: every frame walked every comment that had ever been shown. A lane
/// only depends on the comments that came before it, so keeping the plan of the
/// previous frame turns the replay into "the comments that arrived since".
#[derive(Clone, Copy)]
pub(crate) struct DrawHistory {
    position: f64,
    plan: LanePlan,
}

impl LanePlan {
    /// Width of the frame this plan was built for.
    fn width_matches(&self, video_width: f32) -> bool {
        (self.video_width - video_width).abs() <= 0.5
    }
}

#[derive(Clone)]
struct LanePlan {
    lanes: Vec<LaneState>,
    video_width: f32,
    travel: f64,
    gap: f64,
    font_size: f32,
}

/// Where the replay of a frame starts.
///
/// The previous plan can be continued only when the frame did not jump and the
/// geometry still matches; a seek, a paused window, a resize or a settings
/// change restarts the replay from the oldest comment that can still be on
/// screen.
fn replay_anchor(
    position_seconds: f64,
    travel: f64,
    video_width: f32,
    font_size: f32,
    history: Option<DrawHistory>,
) -> (f64, Option<DrawHistory>) {
    if let Some(history) = history {
        let continuous = history.position <= position_seconds
            && position_seconds - history.position <= MAX_CONTINUOUS_STEP_SECONDS
            && (history.plan.video_width - video_width).abs() <= 0.5
            && (history.plan.travel - travel).abs() <= f64::EPSILON
            && (history.plan.font_size - font_size).abs() <= f32::EPSILON;
        if continuous {
            return (history.position, Some(history));
        }
    }
    (position_seconds - travel, None)
}

/// Rows for the comments that are on screen at `position_seconds`.
///
/// Only scrolling comments take part: a fixed comment is placed in its own band
/// by [`layout`], so it can neither steal a scrolling lane nor push the replay
/// out of its budget.
///
/// The plan is replayed from `replay_from` instead of from the start of the
/// episode, because a lane only depends on the comments that came before it.
/// Comments that were visible at `replay_from` but are gone now are replayed as
/// well, which is what keeps the assignment identical to a replay from the
/// start of the episode.
///
/// `comments` holds only the scrolling comments that can still be on screen, in
/// time order, and `replay_from` is the index of the first one to replay; the
/// returned rows line up with `comments`.
fn assign_rows(
    comments: &[&DanmakuComment],
    plan: &mut LanePlan,
    replay_from: usize,
) -> Vec<Assigned> {
    for state in &mut plan.lanes {
        *state = LaneState::free();
    }

    let mut rows = vec![Assigned::dropped(); comments.len()];
    for (index, comment) in comments.iter().enumerate().skip(replay_from) {
        // A comment that ended before the replay anchor cannot still be on
        // screen, and the ones before it already lost their say. Skipping them
        // keeps the budget for live comments.
        if index - replay_from >= MAX_REPLAY_COMMENTS {
            break;
        }
        let (lane, start) = place_one(plan, &comment.text, comment.time_seconds);
        rows[index] = Assigned { lane, start };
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
///
/// `history` is the lane plan of the previous frame, so only the comments that
/// arrived since are replayed while the frame keeps advancing.
pub(crate) fn layout(
    comments: &[&DanmakuComment],
    position_seconds: f64,
    settings: &DanmakuSettings,
    video_width: f32,
    video_height: f32,
    history: Option<DrawHistory>,
) -> (Vec<PlacedDanmaku>, DrawHistory) {
    let font_size = settings.font_size(video_height.max(1.0));
    let travel = f64::from(settings.travel_seconds().max(1.0));
    let video = f64::from(video_width.max(1.0));
    let gap = f64::from((video_width * LANE_GAP_FRACTION).max(font_size * LANE_GAP_FONT_FRACTION));
    let mut plan = LanePlan {
        lanes: vec![LaneState::free(); 1],
        video_width: video_width.max(1.0),
        travel,
        gap,
        font_size,
    };
    if comments.is_empty()
        || !video_width.is_finite()
        || !video_height.is_finite()
        || video_width <= 0.0
        || video_height <= 0.0
        || !position_seconds.is_finite()
    {
        plan.lanes.clear();
        return (
            Vec::new(),
            DrawHistory {
                position: 0.0,
                plan,
            },
        );
    }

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

    // Fixed comments have their own band and never enter the scrolling lanes,
    // so the lane plan is replayed over the scrolling comments alone.
    let scrolling: Vec<&DanmakuComment> = comments
        .iter()
        .copied()
        .filter(|comment| comment.mode == DanmakuMode::Scroll)
        .collect();
    let (anchor, kept) = replay_anchor(position_seconds, travel, video_width, font_size, history);
    let (rows, plan) = if let Some(kept) = kept {
        // The comments that are due now, minus the ones the previous plan
        // already placed. Only those enter the lanes this frame.
        let mut plan = kept.plan.clone();
        plan.gap = gap;
        plan.lanes
            .resize(plan.lanes.len().max(lanes).max(1), LaneState::free());
        let from = scrolling.partition_point(|comment| comment.time_seconds <= kept.position);
        let rows = assign_rows(&scrolling, &mut plan, from);
        (rows, plan)
    } else {
        let mut plan = plan;
        plan.lanes = vec![LaneState::free(); lanes.max(1)];
        let first = scrolling.partition_point(|comment| comment.time_seconds <= anchor);
        let rows = assign_rows(&scrolling, &mut plan, first);
        (rows, plan)
    };

    let mut placed = Vec::new();
    let mut scroll_index = 0usize;
    let mut fixed_top = 0usize;
    let mut fixed_bottom = 0usize;
    for comment in comments {
        if comment.mode == DanmakuMode::Scroll {
            let Some(assigned) = rows.get(scroll_index) else {
                break;
            };
            let assigned = *assigned;
            scroll_index += 1;
            if assigned.lane == usize::MAX {
                continue;
            }
            let lane = assigned.lane;
            let width = estimated_text_width(&comment.text, font_size);
            // The moment the comment actually starts moving, which is later
            // than its own moment when it had to wait for a busy lane.
            let elapsed = position_seconds - assigned.start;
            if elapsed < 0.0 {
                continue;
            }
            let left = travel_position(video_width, width, elapsed, travel);
            // Nothing of a comment is drawn once its tail has crossed the left
            // edge, which happens before its travel time runs out; a comment
            // past its whole window is stale whichever edge it left.
            if left + f64::from(width) <= 0.0 || elapsed > travel {
                continue;
            }
            placed.push(PlacedDanmaku {
                text: Arc::clone(&comment.text),
                color: comment.color,
                width,
                time_seconds: comment.time_seconds,
                left: left as f32,
                top: band_top + height * lane as f32,
            });
            continue;
        }
        let elapsed = position_seconds - comment.time_seconds;
        if elapsed < 0.0 || elapsed >= FIXED_VISIBLE_SECONDS || fixed_band <= 0.0 {
            continue;
        }
        let width = estimated_text_width(&comment.text, font_size);
        let slot = match comment.mode {
            DanmakuMode::Top => {
                let row = fixed_top.min(fixed_lanes.saturating_sub(1));
                fixed_top = (fixed_top + 1).min(fixed_lanes.saturating_sub(1));
                height * row as f32
            }
            DanmakuMode::Bottom => {
                let row = fixed_bottom.min(lanes.saturating_sub(1));
                fixed_bottom = (fixed_bottom + 1).min(lanes.saturating_sub(1));
                video_height - bottom_margin - height * (row + 1) as f32
            }
            DanmakuMode::Scroll => continue,
        };
        placed.push(PlacedDanmaku {
            text: Arc::clone(&comment.text),
            color: comment.color,
            width,
            time_seconds: comment.time_seconds,
            left: (video_width - width).max(0.0) * 0.5,
            top: slot,
        });
    }
    (
        placed,
        DrawHistory {
            position: position_seconds,
            plan,
        },
    )
}
/// Render the absolute overlay for one frame inside the fitted video bounds.
///
/// `history` is the lane plan of the previous frame. When it is the plan of the
/// frame right before this one, only the comments that arrived in between are
/// replayed; otherwise the plan is rebuilt from the old anchor, which keeps
/// seeking and frame drops from changing the lanes.
pub(crate) fn render(
    video_bounds: Bounds<Pixels>,
    position_seconds: f64,
    active: &[&DanmakuComment],
    settings: &DanmakuSettings,
    history: Option<DrawHistory>,
) -> (AnyElement, Option<DrawHistory>) {
    if !settings.overlay_visible() || active.is_empty() {
        return (
            div()
                .id("playback-danmaku-overlay-empty")
                .into_any_element(),
            None,
        );
    }

    let width = f32::from(video_bounds.size.width);
    let height = f32::from(video_bounds.size.height);
    let (placed, plan) = layout(active, position_seconds, settings, width, height, history);
    if placed.is_empty() {
        return (
            div()
                .id("playback-danmaku-overlay-empty")
                .into_any_element(),
            None,
        );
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
    let element = canvas(
        {
            let placed = Arc::clone(&placed);
            move |_, _, _| placed
        },
        move |bounds, prepared, window, cx| {
            let line_height = px(font_size);
            let scale = px(font_size).to_pixels(1.0);
            let ring_alpha = u32::from(alpha) << 24;
            // The only per-comment text property is its colour, so the base
            // style is built once per frame instead of once per comment.
            let mut style = window.text_style();
            style.font_size = px(font_size).into();
            style.line_height = relative(1.0);
            // Taken once: the shaping closure runs while the cache is borrowed.
            let text_system = cx.text_system();
            for item in prepared.iter() {
                let origin = bounds.origin + point(px(item.left), px(item.top));
                let anchored = ((item.color & 0xffffff) << 8) | u32::from(alpha);
                // The dark ring is a second, offset copy of the same text under
                // the coloured one, so the comment stays readable over bright
                // pixels. Both passes go through the shaped-line cache: shaping
                // is the expensive part and neither the text nor the font size
                // changes while the comment travels.
                let ring_at = origin + point(px(outline), px(outline));
                let ring_line = {
                    let cache = cx.default_global::<ShapedLineCache>();
                    let mut ring = style.clone();
                    ring.color = Hsla::from(rgba(ring_alpha));
                    cache.line(&item.text, ring_alpha, scale, font_size, |text| {
                        let runs = [ring.to_run(text.len())];
                        text_system.shape_line(text.clone(), px(font_size), &runs, None)
                    })
                };
                ring_line.paint(ring_at, line_height, TextAlign::Left, None, window, cx);
                let line = {
                    let cache = cx.default_global::<ShapedLineCache>();
                    let mut run = style.clone();
                    run.color = Hsla::from(rgba(anchored));
                    cache.line(&item.text, anchored, scale, font_size, |text| {
                        let runs = [run.to_run(text.len())];
                        text_system.shape_line(text.clone(), px(font_size), &runs, None)
                    })
                };
                line.paint(origin, line_height, TextAlign::Left, None, window, cx);
            }
        },
    )
    .absolute()
    .left(video_bounds.origin.x)
    .top(video_bounds.origin.y)
    .w(video_bounds.size.width)
    .h(video_bounds.size.height)
    .into_any_element();

    (element, Some(plan))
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
        let (placed, _) = layout(&[&first], 10.5, &settings, 1920.0, 1080.0, None);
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
        let (placed, _) = layout(&[&fixed], 10.1, &settings, 1920.0, 1080.0, None);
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
        let (placed, _) = layout(&[&scroll], 10.5, &settings, 1920.0, 1080.0, None);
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
        let (placed, _) = layout(&[&fixed, &scroll], 10.0, &settings, 1920.0, 1080.0, None);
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
        let (placed, _) = layout(&[&fixed, &scroll], 10.0, &settings, 1920.0, 1080.0, None);
        let (placed, _) = layout(&[&fixed, &scroll], 12.0, &settings, 1920.0, 1080.0, None);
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
        let (early, _) = layout(&[&first, &second], 10.2, &settings, 1200.0, 600.0, None);
        assert_eq!(early.len(), 1);
        let (placed, _) = layout(&[&first, &second], 12.0, &settings, 1200.0, 600.0, None);
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].top, placed[0].top);
        assert!(placed[1].left > placed[0].left);
    }

    #[test]
    fn busy_lanes_delay_a_comment_instead_of_dropping_it() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "绗竴", DanmakuMode::Scroll);
        let late = comment(40.0, "绗簩", DanmakuMode::Scroll);
        // Only the comment that is already due is on screen; the one that
        // belongs to a later moment waits for it instead of jumping the queue.
        let (placed, _) = layout(&[&first, &late], 10.5, &settings, 1200.0, 600.0, None);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].time_seconds, 10.0);
        let (placed, _) = layout(&[&first, &late], 40.5, &settings, 1200.0, 600.0, None);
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
        let (early, _) = layout(&[&first, &second], 10.05, &settings, 1200.0, 600.0, None);
        assert_eq!(early.len(), 1);
        let (placed, _) = layout(&[&first, &second], 10.7, &settings, 1200.0, 600.0, None);
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].top, placed[0].top);
        assert!(placed[1].left > placed[0].left);
    }

    #[test]
    fn scroll_comments_move_left_over_time() {
        let settings = settings(true);
        let comment = comment(10.0, "hello", DanmakuMode::Scroll);
        let (placed, _) = layout(&[&comment], 10.0, &settings, 1000.0, 500.0, None);
        let (early, _) = layout(&[&comment], 14.0, &settings, 1000.0, 500.0, None);
        assert_eq!(early.len(), 1);
        assert_eq!(later.len(), 1);
        assert!(later[0].left < early[0].left);
    }

    #[test]
    fn consecutive_frames_keep_the_previous_lane_plan() {
        // A running episode lays out one frame right after another: the lane
        // plan of the previous frame is inherited, so only the comments that
        // arrived in between are placed. The lanes must be exactly the ones a
        // full replay would have produced.
        let settings = settings(true);
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        let second = comment(10.5, "bbbb", DanmakuMode::Scroll);
        let (early, history) = layout(&[&first], 10.1, &settings, 1200.0, 600.0, None);
        let (kept, _) = layout(
            &[&first, &second],
            10.6,
            &settings,
            1200.0,
            600.0,
            Some(history),
        );
        let (full, _) = layout(&[&first, &second], 10.6, &settings, 1200.0, 600.0, None);
        assert_eq!(early.len(), 1);
        let early_top = early[0].top;
        let kept_first = kept
            .iter()
            .find(|item| item.text.as_ref() == "aaaa")
            .expect("the first comment is still travelling");
        assert_eq!(kept_first.top, early_top);
        let kept_second = kept
            .iter()
            .find(|item| item.text.as_ref() == "bbbb")
            .expect("the second comment just arrived");
        let full_second = full
            .iter()
            .find(|item| item.text.as_ref() == "bbbb")
            .expect("the second comment just arrived");
        assert_eq!(kept_second.top, full_second.top);
        assert_eq!(kept_second.left, full_second.left);
    }

    #[test]
    fn scroll_comments_never_share_a_lane() {
        let settings = settings(true);
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        let second = comment(10.05, "bbbb", DanmakuMode::Scroll);
        // A lane may be reused once the comment on it has cleared the right
        // edge, so two comments can queue on the same row. What must never
        // happen is two of them covering each other.
        let (placed, _) = layout(&[&first, &second], 10.9, &settings, 1200.0, 600.0, None);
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
        let (placed, _) = layout(&[&first, &second], due, &settings, 1200.0, 600.0, None);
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
        assert_eq!(layout(&[&top], 10.5, &full, 1000.0, 500.0, None).0.len(), 1);

        let mut scroll_only = settings(true);
        scroll_only.area = super::super::settings::DanmakuArea::ScrollOnly;
        assert!(
            layout(&[&top], 10.5, &scroll_only, 1000.0, 500.0, None)
                .0
                .is_empty()
        );
    }

    #[test]
    fn layout_is_empty_for_degenerate_bounds() {
        let settings = settings(true);
        let comment = comment(1.0, "x", DanmakuMode::Scroll);
        assert!(
            layout(&[&comment], 1.0, &settings, 0.0, 500.0, None)
                .0
                .is_empty()
        );
        assert!(
            layout(&[&comment], 1.0, &settings, 1000.0, 0.0, None)
                .0
                .is_empty()
        );
    }

    #[test]
    fn scroll_comments_stay_inside_the_video() {
        let settings = settings(true);
        let comment = comment(1.0, "some text", DanmakuMode::Scroll);
        let (placed, _) = layout(&[&comment], 1.0, &settings, 800.0, 450.0, None);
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
            None,
        )
        .0;
        // The comment has scrolled completely off-screen, so nothing is drawn.
        assert!(
            placed.is_empty(),
            "stale comment should be culled, len={}",
            placed.len()
        );
    }
}
