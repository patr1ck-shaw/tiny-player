//! Danmaku overlay layout and rendering.
//!
//! Lane assignment is kept apart from drawing on purpose:
//!
//! * [`plan`] is the pure function that fixes every comment's lane and the
//!   moment it really starts moving. It walks the whole track from the front, so
//!   a row never depends on where the caller started looking and a seek replays
//!   the same assignment instead of inventing a new one. It only runs again when
//!   the track, the speed or the video width changes.
//! * [`DanmakuOverlay`] owns the draw clock: the player polls the backend a few
//!   times per second but the overlay repaints at display refresh rate, so every
//!   repaint advances the clock by its own frame time and a poll only trims the
//!   small drift it found. Snapping to a poll instead moved the comments a whole
//!   poll interval at once every poll, which read as a low frame rate next to the
//!   video.
//!
//! Two rules keep a dense frame honest:
//!
//! * A comment only occupies a lane while it is *visible*: it is culled once its
//!   tail has crossed the frame, so a lane is released as soon as nothing is
//!   drawn on it any more.
//! * A comment that finds every lane busy is pushed back in time until a lane
//!   frees up, instead of being drawn on top of the comment already there. A
//!   comment that would have to wait longer than the burst allowance is dropped.

use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AnyElement, Bounds, Hsla, InteractiveElement, IntoElement, Pixels, SharedString, Styled,
    TextAlign, canvas, div, point, px, relative, rgba,
};

use super::model::{DanmakuComment, DanmakuMode, DanmakuTrack, FIXED_VISIBLE_SECONDS};
use super::settings::{DEFAULT_FONT_SIZE_PX, DanmakuSettings};

/// Video frames per second the overlay grid is built on.
#[allow(dead_code)]
const VIDEO_FPS: f64 = 60.0;
/// Sub-frame positions inside one video frame.
///
/// A comment moves by `(video + width) / travel` pixels per second, so the
/// sub-frame grid is a metric for how far a comment can visibly slip between
/// two frames; it bounds `TICK_SECONDS`, which tests use as "one visible step".
#[allow(dead_code)]
const FRAME_SUB_STEPS: f64 = 4.0;
/// One sub-frame position, in seconds.
#[allow(dead_code)]
const TICK_SECONDS: f64 = 1.0 / (VIDEO_FPS * FRAME_SUB_STEPS);
/// Share of the poll drift one repaint removes. The poll is coarse, so the
/// clock trims the error over a few frames instead of snapping to it: one snap
/// per poll is what read as a low frame rate next to the video.
const DRIFT_CORRECTION: f64 = 0.2;
/// One repaint's worth of clock, in seconds, and the gate the view repaints on.
///
/// The first repaint after a poll covers the poll gap, which is far wider than a
/// frame, so it draws one frame of movement and the poll that rings next settles
/// the rest instead of moving the comments a whole polling period at once.
const FRAME_SECONDS: f64 = 1.0 / 60.0;
/// Widest gap a repaint still covers.
///
/// Polls ring far enough apart that a frame which took the whole gap moved a
/// whole polling period in one step. Past this gap there is nothing worth
/// drawing before the next poll, so the loop rests on the poll instead of
/// presenting frames that change nothing.
const CATCH_UP_CEILING_SECONDS: f64 = 1.0 / 30.0;
/// A polled position further than this from the clock prediction is a seek or a
/// stalled poll, not a steady stream.
const STEADY_TOLERANCE_SECONDS: f64 = 0.3;

/// One comment placed on screen for a given playback position.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlacedDanmaku {
    pub(crate) text: Arc<str>,
    pub(crate) color: u32,
    /// Width of the text at the current font size, in pixels.
    pub(crate) width: f32,
    /// When the comment entered the frame, on the playback timeline.
    pub(crate) time_seconds: f64,
    /// Horizontal offset from the left edge of the video, in pixels.
    pub(crate) left: f32,
    /// Vertical offset from the top edge of the video, in pixels.
    pub(crate) top: f32,
}

/// What the overlay draws for one repaint.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DanmakuFrame {
    pub(crate) placed: Vec<PlacedDanmaku>,
    /// The fitted video rectangle the comments are placed in, when the page had
    /// one to lay them out against.
    bounds: Option<Bounds<Pixels>>,
    /// Whether the next repaint can still differ, so the view keeps asking for
    /// frames while the backend presenter is idle.
    pub(crate) animating: bool,
}

impl DanmakuFrame {
    /// Attach the rectangle the comments were laid out against.
    pub(crate) fn with_bounds(mut self, bounds: Option<Bounds<Pixels>>) -> Self {
        self.bounds = bounds;
        self
    }

    /// The rectangle `render` should paint this frame into.
    pub(crate) fn bounds(&self) -> Option<Bounds<Pixels>> {
        self.bounds
    }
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
/// Clearance a same-coloured neighbour has to leave behind the previous
/// comment, as a share of the frame width.
///
/// Two comments of one colour separated only by the lane gap read as a single
/// long comment, which is what "overlapping" looks like even though the boxes
/// never intersect; the rest keeps the two visually apart.
///
/// The rest is turned into seconds with the previous comment's own clock, so it
/// always covers this many pixels instead of a fixed slice of the travel; the
/// old shape divided by the frame width, which on a wide frame came out at a
/// couple of milliseconds and let the two boxes touch anyway.
const SAME_COLOR_REST_PIXELS: f32 = 0.20;
/// Smallest same-coloured rest, as a last resort on a very narrow frame.
const SAME_COLOR_GAP_SECONDS: f64 = 0.05;
/// Offsets, in outline widths, of the painted copies that form a comment's ring.
///
/// Eight directions instead of four: the four axis-aligned copies alone leave
/// the diagonal corners of every glyph open, which on a dense frame reads as a
/// ragged, soft edge rather than an outline.
const RING_OFFSETS: [(f32, f32); 8] = [
    (1.0, 0.0),
    (-1.0, 0.0),
    (0.0, 1.0),
    (0.0, -1.0),
    (DIAGONAL, DIAGONAL),
    (DIAGONAL, -DIAGONAL),
    (-DIAGONAL, DIAGONAL),
    (-DIAGONAL, -DIAGONAL),
];
/// Offset of the diagonal ring copies, as a share of one outline width.
const DIAGONAL: f32 = 0.75;
/// RGB the ring is drawn with.
///
/// Black, like the subtitles: a white ring under bright body colours washed the
/// whole comment out on a pale frame and read as the "blur" the player was
/// reported to have.
const RING_COLOR_RGB: u32 = 0x000000;
/// Opacity the ring is painted at, out of 255.
///
/// The ring does not follow the configured comment opacity: it is the contrast
/// the text sits on, and a ring faded with the body stops separating the glyph
/// from a bright frame exactly when the body is faintest.
const RING_ALPHA: u8 = 200;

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

/// Rows a fixed top comment may use: the band from the top edge down to the
/// first scrolling lane, clamped by the lane budget.
///
/// The plan and the layout both call this, so the row a fixed comment was
/// planned onto is exactly the row it is drawn on.
pub(crate) fn fixed_lane_capacity(
    video_height: f32,
    font_size: f32,
    has_fixed_top: bool,
    band_top: f32,
) -> usize {
    let bottom = if has_fixed_top {
        video_height - band_top
    } else {
        0.0
    };
    lane_count_within(video_height, font_size, 0.0, bottom)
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

/// Gap between two comments that share a lane, in pixels.
fn lane_gap(video_width: f32, font_size: f32) -> f64 {
    f64::from((video_width * LANE_GAP_FRACTION).max(font_size * LANE_GAP_FONT_FRACTION))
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
    #[cfg(test)]
    #[allow(dead_code)]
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
    /// Colour of the comment now on this lane.
    color: u32,
}

impl LaneState {
    fn free() -> Self {
        Self {
            busy: false,
            width: 0.0,
            start: f64::NEG_INFINITY,
            color: 0,
        }
    }
}

/// Lane and start time of every comment in a track.
///
/// Computed once per track, speed and video width: the drawn frame only looks
/// the values up, so a dense stretch costs no lane bookkeeping per repaint.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DanmakuPlan {
    /// Per comment, in track order: lane in the even slot (`usize::MAX` when it
    /// was dropped), start time bits in the odd slot.
    entries: Vec<u64>,
    /// Same layout alongside `entries`, for the comments laid into a fixed
    /// (top/bottom) row; `u64::MAX` in both slots when the comment is not one.
    fixed: Vec<u64>,
    width: f32,
    travel: f64,
    lanes: usize,
    /// Font size the lane checks were measured with: the lane cap alone does
    /// not describe the check, so a bigger font has to re-plan the rows too.
    font_size: f32,
}

impl DanmakuPlan {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Forget every row, so the next repaint plans the track it is given.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether the plan still describes `track` at this width, speed, lane cap
    /// and font size; when it does, the overlay reuses it instead of
    /// re-planning. A font size the plan was not built with means the rows were
    /// checked against widths that are no longer the ones on screen.
    pub(crate) fn covers(
        &self,
        track: &DanmakuTrack,
        video_width: f32,
        travel: f64,
        lanes: usize,
        font_size: f32,
    ) -> bool {
        !self.is_empty()
            && self.width == video_width
            && self.travel == travel
            && self.lanes == lanes
            && self.font_size == font_size
            && self.entries.len() == track.len().saturating_mul(2)
            && self.fixed.len() == self.entries.len()
    }

    /// Row and start of the fixed-band comment at `index`.
    fn fixed_row(&self, index: usize) -> Option<Assigned> {
        let lane = *self.fixed.get(index.checked_mul(2)?)?;
        if lane == u64::MAX {
            return None;
        }
        let start = *self.fixed.get(index.checked_mul(2)?.checked_add(1)?)?;
        Some(Assigned {
            lane: usize::try_from(lane).unwrap_or(usize::MAX),
            start: f64::from_bits(start),
        })
    }

    fn assigned(&self, index: usize) -> Option<Assigned> {
        let lane = *self.entries.get(index.checked_mul(2)?)?;
        let start = *self.entries.get(index.checked_mul(2)?.checked_add(1)?)?;
        Some(Assigned {
            lane: if lane == u64::MAX {
                usize::MAX
            } else {
                usize::try_from(lane).unwrap_or(usize::MAX)
            },
            start: f64::from_bits(start),
        })
    }
}

/// Rows for every comment in the track, scrolling and fixed alike.
///
/// Walks the track from the front instead of from the visible window, so the row
/// of a comment never depends on where the caller started looking.
///
/// `video_height` is what the text is measured with: the lane checks and the
/// drawn widths have to agree, otherwise a bigger font packs the rows as if the
/// comments were still small and neighbours end up drawn on top of each other.
/// `None` keeps the previous plan-font behaviour, for callers that only know the
/// width.
pub(crate) fn plan(
    track: &DanmakuTrack,
    settings: &DanmakuSettings,
    video_width: f32,
    video_height: Option<f32>,
) -> DanmakuPlan {
    plan_for(
        track,
        settings,
        video_width,
        f64::from(settings.travel_seconds().max(1.0)),
        video_height,
    )
}

fn plan_for(
    track: &DanmakuTrack,
    settings: &DanmakuSettings,
    video_width: f32,
    travel: f64,
    video_height: Option<f32>,
) -> DanmakuPlan {
    // The plan owns the lane budget: it must not depend on whether a fixed
    // comment happens to be on screen, otherwise every comment below the top
    // band would change row when one appears or leaves.
    let lanes = settings.lane_limit().max(1);
    let video = f64::from(video_width.max(1.0));
    // Comments are measured against the plan while it is built and re-measured
    // against the real font size while they are drawn; both have to use the
    // same size, so the distance the plan reserved still holds.
    let font_size = plan_font_size(video_height);
    let gap = lane_gap(video_width, font_size);
    let mut lane_state = vec![LaneState::free(); lanes];
    let mut fixed_state = vec![LaneState::free(); lanes];
    let mut entries = Vec::with_capacity(track.len().saturating_mul(2));
    let mut fixed = Vec::with_capacity(track.len().saturating_mul(2));
    // Rows taken at the top and at the bottom, so the two fixed bands can be
    // checked against each other while they are assigned.
    let mut top_rows = 0usize;
    let mut bottom_rows = 0usize;

    for comment in track.comments() {
        let due = comment.time_seconds;
        if comment.mode != DanmakuMode::Scroll {
            entries.extend_from_slice(&[0, due.to_bits()]);
            // A fixed comment stays where it was put for its whole window, so
            // the row is part of the plan: picking it while drawing is what let
            // two fixed comments take turns covering each other.
            let busy = fixed_state
                .iter()
                .take(lanes)
                .filter(|state| {
                    state.busy && (due - state.start) < FIXED_VISIBLE_SECONDS && state.start <= due
                })
                .count();
            let total = top_rows.max(bottom_rows).max(busy);
            let row = if lanes == 0 || total >= lanes {
                // The band is full: this comment waits its turn outside the
                // picture instead of being drawn on top of another.
                fixed.extend_from_slice(&[u64::MAX, 0]);
                continue;
            } else {
                total
            };
            fixed_state[row] = LaneState {
                busy: true,
                width: 0.0,
                start: due,
                color: comment.color,
            };
            match comment.mode {
                DanmakuMode::Top => top_rows = top_rows.max(row + 1),
                _ => bottom_rows = bottom_rows.max(row + 1),
            }
            fixed.extend_from_slice(&[row as u64, due.to_bits()]);
            continue;
        }
        fixed.extend_from_slice(&[u64::MAX, 0]);
        let width = f64::from(estimated_text_width(&comment.text, font_size));
        // The lane that frees up first is the one the comment belongs on. A free
        // lane frees up immediately, so a quiet frame keeps assigning rows from
        // the top down as it always did. A lane whose previous comment has the
        // same colour is not chosen: two same-coloured comments touching read as
        // one long comment, so it waits one round longer instead.
        let (lane, free_at) = lane_state
            .iter()
            .enumerate()
            .map(|(index, state)| {
                let mut free_at = lane_free_at(state, travel, video, gap);
                if state.busy && state.color == comment.color {
                    // `lane_free_at` is exactly where the previous comment's
                    // drawn tail is, so time is seconds per pixel: walking the
                    // clearance through it keeps the gap in pixels whatever the
                    // length of the comment or the width of the frame.
                    let clearance = f64::from(SAME_COLOR_REST_PIXELS * video_width);
                    let rest = travel * clearance / (video + state.width).max(1.0);
                    free_at += rest.max(SAME_COLOR_GAP_SECONDS);
                }
                (index, free_at)
            })
            .min_by(|left, right| left.1.total_cmp(&right.1))
            .unwrap_or((0, f64::NEG_INFINITY));
        // A comment that would have to wait longer than the burst allowance is
        // dropped rather than drawn on top of the comment that is still there.
        if free_at > due + MAX_DEFER_SECONDS {
            entries.extend_from_slice(&[u64::MAX, 0]);
            continue;
        }
        let start = free_at.max(due);
        lane_state[lane] = LaneState {
            busy: true,
            width,
            start,
            color: comment.color,
        };
        entries.extend_from_slice(&[lane as u64, start.to_bits()]);
    }

    DanmakuPlan {
        entries,
        fixed,
        width: video_width,
        travel,
        lanes,
        font_size,
    }
}

/// Font size the plan measures comment widths with.
///
/// Widths only need to be consistent between planning and drawing, and the
/// default size keeps the plan independent of the frame height a pristine
/// window has not reported yet. The real height is preferred as soon as it is
/// known: a plan measured at another size reserves the wrong distance, the
/// drawn comment is wider than the plan believed and its neighbour overlaps.
pub(crate) fn plan_font_size(video_height: Option<f32>) -> f32 {
    video_height
        .filter(|height| height.is_finite() && *height > 0.0)
        .map(|height| DanmakuSettings::default().font_size(height))
        .unwrap_or(DEFAULT_FONT_SIZE_PX)
}

/// Indices of the comments that may be on screen at `position_seconds`.
///
/// A linear scan of a slice that is already cut down to the travel window; the
/// caller only needs the indices, not the borrows.
fn visible_indices(track: &DanmakuTrack, position_seconds: f64, travel: f64) -> Vec<usize> {
    // Past the longest of the two windows nothing can be on screen, so a seek
    // into the middle of a long video still walks a short slice of the track.
    let start = position_seconds - travel.max(FIXED_VISIBLE_SECONDS);
    let first = track
        .comments()
        .partition_point(|comment| comment.time_seconds < start);
    let mut indices = Vec::new();
    for (offset, comment) in track.comments()[first..].iter().enumerate() {
        if comment.time_seconds > position_seconds {
            break;
        }
        let active = match comment.mode {
            DanmakuMode::Scroll => comment.is_active(position_seconds, travel),
            DanmakuMode::Top | DanmakuMode::Bottom => is_fixed_on_screen(comment, position_seconds),
        };
        if active {
            indices.push(first + offset);
        }
    }
    indices
}

/// Whether a fixed (top/bottom) comment is on screen at `position_seconds`.
///
/// Unlike [`DanmakuComment::is_active`] this also counts the second before the
/// comment's moment, so a pinned comment never pops into existence half drawn:
/// it is on screen exactly while it is drawn.
pub(crate) fn is_fixed_on_screen(comment: &DanmakuComment, position_seconds: f64) -> bool {
    let elapsed = position_seconds - comment.time_seconds;
    (0.0..FIXED_VISIBLE_SECONDS).contains(&elapsed)
}

/// Horizontal offset at which a comment of `width` pixels sits `elapsed`
/// seconds after it entered the frame.
fn travel_position(video_width: f32, width: f32, elapsed: f64, travel: f64) -> f64 {
    let progress = (elapsed / travel.max(f64::MIN_POSITIVE)).clamp(0.0, 1.0);
    f64::from(video_width) - progress * f64::from(video_width + width)
}

/// Place the comments that should be visible at `position_seconds`.
pub(crate) fn layout(
    track: &DanmakuTrack,
    plan: &DanmakuPlan,
    position_seconds: f64,
    settings: &DanmakuSettings,
    video_width: f32,
    video_height: f32,
    paused: bool,
) -> Vec<PlacedDanmaku> {
    if track.is_empty()
        || plan.is_empty()
        || !video_width.is_finite()
        || !video_height.is_finite()
        || video_width <= 0.0
        || video_height <= 0.0
        || !position_seconds.is_finite()
    {
        return Vec::new();
    }

    let travel = f64::from(settings.travel_seconds().max(1.0));
    let font_size = settings.font_size(video_height);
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
        && track.comments().iter().any(|comment| {
            comment.mode == DanmakuMode::Top && is_fixed_on_screen(comment, position_seconds)
        });
    let band_top = top_margin + if has_fixed_top { fixed_band } else { 0.0 };
    let lanes = lane_count_within(video_height, font_size, band_top, bottom_margin)
        .min(settings.lane_limit().max(1));
    // Top fixed comments are limited to the rows between the top edge and the
    // first scrolling lane, so the two bands can never overlap. The plan sizes
    // its fixed band with the same helper, so the rows it handed out fit here.
    let fixed_lanes = fixed_lane_capacity(video_height, font_size, has_fixed_top, band_top);

    let mut placed = Vec::new();
    // Nothing may appear while the picture is held: a comment whose time has
    // merely been reached keeps waiting until playback moves again, otherwise
    // pausing would let a whole batch of comments pop in, each one sliding into
    // the row the previous one still occupies. A comment that was already on
    // screen stays where it is, so a paused repaint holds the picture.
    let appearing_allowed = !paused;
    let mut fixed_seen = false;
    for index in visible_indices(track, position_seconds, travel) {
        let Some(comment) = track.comments().get(index) else {
            continue;
        };
        let Some(assigned) = plan.assigned(index) else {
            continue;
        };
        // A fixed comment owns the row the plan gave it; only scrolling comments
        // fall back to the plan's lane table below. Re-deriving the row here is
        // what used to let two fixed comments take turns covering each other as
        // the visible window shifted.
        let assigned = match comment.mode {
            DanmakuMode::Scroll => Some(assigned),
            _ => plan.fixed_row(index),
        };
        let Some(assigned) = assigned else {
            // A fixed comment the plan had no room for is not drawn on top of
            // another one; it waits its turn outside the picture.
            continue;
        };
        if assigned.lane == usize::MAX {
            continue;
        }
        let width = estimated_text_width(&comment.text, font_size);
        // The wait for a busy lane is bounded by the planner; negative means the
        // comment is still queued and must not be drawn yet.
        let elapsed = position_seconds - assigned.start;
        if elapsed < -MAX_DEFER_SECONDS {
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
                // A comment that waited for a lane may still be inside its wait
                // when the picture reaches its window; it stays invisible until
                // the lane it was assigned frees up, never before.
                if elapsed < 0.0 {
                    continue;
                }
                // Nothing may appear while the picture is held: a comment whose
                // time has been reached keeps waiting until playback moves
                // again, otherwise pausing let a whole batch pop in, each one
                // sliding into the row the previous one still occupied. A
                // comment that was already on screen stays where it is, so a
                // paused repaint holds the picture instead of emptying it.
                if !appearing_allowed && elapsed <= 0.0 {
                    continue;
                }
                // A row is measured once per height change, so the band the plan
                // picked a lane for is the band the comment is drawn in: a lane
                // past the last one that fits is pooled onto the bottom row
                // rather than drawn outside the picture.
                let lane = assigned.lane.min(lanes.saturating_sub(1));
                placed.push(PlacedDanmaku {
                    text: Arc::clone(&comment.text),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: left as f32,
                    top: band_top + height * lane as f32,
                });
            }
            DanmakuMode::Top if fixed_band > 0.0 => {
                if appearing_allowed {
                    if is_fixed_on_screen(comment, position_seconds) {
                        fixed_seen = true;
                    } else {
                        continue;
                    }
                } else if !fixed_seen {
                    continue;
                }
                let row = assigned.lane.min(fixed_lanes.saturating_sub(1));
                placed.push(PlacedDanmaku {
                    text: Arc::clone(&comment.text),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: (video_width - width).max(0.0) * 0.5,
                    top: height * row as f32,
                });
            }
            DanmakuMode::Bottom if fixed_band > 0.0 => {
                if appearing_allowed {
                    if is_fixed_on_screen(comment, position_seconds) {
                        fixed_seen = true;
                    } else {
                        continue;
                    }
                } else if !fixed_seen {
                    continue;
                }
                let row = assigned.lane.min(lanes.saturating_sub(1));
                placed.push(PlacedDanmaku {
                    text: Arc::clone(&comment.text),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: (video_width - width).max(0.0) * 0.5,
                    top: video_height - bottom_margin - height * (row + 1) as f32,
                });
            }
            _ => {}
        }
    }
    placed
}

/// The overlay's own clock: it turns polled playback positions into a smooth,
/// monotonic draw position.
///
/// The player polls the backend a few times per second, far below the rate the
/// overlay repaints at. Every repaint therefore advances the clock by the time
/// since the previous repaint, so the position is continuous and a poll only
/// trims the small drift it found. Extrapolating a single poll instead left the
/// overlay frozen for the rest of every poll gap, which read as a low frame rate
/// next to the video.
#[derive(Clone, Debug)]
pub(crate) struct DanmakuOverlay {
    /// Last polled position.
    target: f64,
    /// Last drawn position.
    shown: f64,
    /// The drawn position when the last poll landed: the seek check compares
    /// the poll against the progress the draw clock has made since then.
    shown_at_poll: f64,
    /// When `sync` last stored a poll.
    polled_at: Option<Instant>,
    /// When the clock last advanced, and the step it took then.
    drawn_at: Option<Instant>,
    last_step: f64,
    stopped: bool,
}

impl Default for DanmakuOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl DanmakuOverlay {
    pub(crate) fn new() -> Self {
        Self {
            target: 0.0,
            shown: 0.0,
            shown_at_poll: 0.0,
            polled_at: None,
            drawn_at: None,
            last_step: 0.0,
            // A freshly opened playback is running until a poll says otherwise;
            // starting stopped meant the first poll after a seek was read as a
            // stall and the overlay froze for as long as the last pause lasted.
            stopped: false,
        }
    }

    /// Feed the freshly polled position; `paused` holds the clock still.
    ///
    /// A steady poll never moves `shown` on its own: the drift it found is
    /// trimmed frame by frame in [`Self::advance`], so the drawn position stays
    /// continuous across polls. A seek or a resume does restart it here, because
    /// neither has anything in common with the position drawn a moment ago.
    pub(crate) fn sync(&mut self, position: f64, paused: bool, now: Instant) {
        if !position.is_finite() || position < 0.0 {
            return;
        }
        let first_poll = self.polled_at.is_none();
        let predicted = self.predicted(now);
        let jumped = !first_poll && (position - predicted).abs() > STEADY_TOLERANCE_SECONDS;
        // Playback stopping is a hold, not a jump: a pause that lasts longer
        // than the steady tolerance looked exactly like a stalled poll, and
        // restarting the clock from it made every comment on screen teleport
        // the moment the video was paused.
        let resumed = self.stopped && !paused;
        if first_poll || jumped || resumed {
            // A seek, the first poll, or a playback that just resumed: restart
            // from here so the overlay never trails the picture. A resume is not
            // a stall – the poll gap that contains the pause is as long as the
            // pause – and reading it as one kept the clock at the pre-pause
            // position for good.
            self.shown = position;
        } else if paused {
            // The picture is held: keep what is drawn, never move backwards, but
            // pick up a position that caught up while it was held.
            self.shown = self.shown.max(position);
        }
        // A poll opens a fresh catch-up budget: the next repaint starts at one
        // frame instead of inheriting the step a repaint took while no poll was
        // arriving, which would read the poll gap as a stall for ever.
        self.drawn_at = None;
        self.last_step = 0.0;
        self.shown_at_poll = self.shown;
        // A steady poll only records what the picture is at; `advance` closes the
        // rest of the gap over the next few frames instead of snapping to it.
        self.target = position;
        self.polled_at = Some(now);
        self.stopped = paused;
    }

    /// The draw position at `now`.
    ///
    /// A frame drawn at `now` shows the picture as far as `now`, so the clock
    /// advances by the real frame time and lets the poll trim its share of the
    /// drift. A small correction on every frame is invisible; a single snap per
    /// poll is exactly the stutter that reads as a low frame rate, and a frame
    /// that had to wait for the poll is a frame that never happened.
    pub(crate) fn advance(&mut self, now: Instant) -> f64 {
        // A held picture keeps what was drawn; moving the clock to the newest
        // target would freeze the comments at the end of the wait instead of
        // where they actually are.
        if self.stopped || self.polled_at.is_none() {
            // A held picture restarts the catch-up budget: the first frame after
            // playback resumes is a first step again, not a stalled one.
            self.drawn_at = Some(now);
            self.last_step = 0.0;
            return self.shown;
        }
        let step = match self.drawn_at {
            Some(drawn) => (now.saturating_duration_since(drawn).as_secs_f64())
                .min(self.last_step * 2.0)
                .min(CATCH_UP_CEILING_SECONDS),
            // Start an accelerated catch-up at the first frame instead of
            // doubling a frame step fifteen times before the poll lands again.
            None => CATCH_UP_CEILING_SECONDS,
        };
        self.last_step = step;
        self.drawn_at = Some(now);
        // A repaint that took far longer than the previous one (a hitch, a
        // stalled present) catches the overshoot up over the next few frames
        // instead of leaping in one step, and the poll trims the rest.
        self.shown += step;
        self.shown += (self.target - self.shown) * DRIFT_CORRECTION;
        self.shown
    }

    /// Whether the next repaint can still differ from this one.
    pub(crate) fn is_animating(&self, now: Instant) -> bool {
        // A running picture is due a repaint as soon as the last one covers a
        // real frame, however far the next poll is away. A repaint slower than
        // the ceiling covers nothing new until the poll lands, so the loop rests
        // there instead of presenting frames that change nothing.
        if self.stopped || self.polled_at.is_none() {
            return false;
        }
        let since = match self.drawn_at {
            Some(drawn) => now.saturating_duration_since(drawn).as_secs_f64(),
            None => return true,
        };
        since >= FRAME_SECONDS && since < CATCH_UP_CEILING_SECONDS
    }

    /// Whether this repaint found the picture **paused**.
    ///
    /// The view keeps asking for frames while the page says its frame is
    /// animating; when the picture paused, that last request has to happen
    /// without syncing the clock again, otherwise a paused overlay would keep
    /// re-arming itself.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// The position the last poll implies, used only to recognise a seek: the
    /// draw clock itself is driven by [`Self::advance`], never by this.
    fn predicted(&self, now: Instant) -> f64 {
        let Some(polled_at) = self.polled_at else {
            return self.shown;
        };
        if self.stopped {
            return self.shown.max(self.target);
        }
        let since = now.saturating_duration_since(polled_at).as_secs_f64();
        // The draw clock advances one frame at a time, so the picture it
        // describes at `now` sits a frame behind the poll: comparing an
        // unadjusted `target + since` against a position a few milliseconds
        // behind it read every late poll as a seek and restarted the clock.
        self.target + since - (since - self.covered_since_poll()).max(0.0)
    }

    /// How much of the current poll gap the draw clock has covered.
    fn covered_since_poll(&self) -> f64 {
        self.shown - self.shown_at_poll
    }
}

/// Where and when one repaint happens: everything except the track itself.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameQuery {
    pub(crate) position_seconds: f64,
    pub(crate) paused: bool,
    pub(crate) video_width: f32,
    pub(crate) video_height: f32,
    pub(crate) now: Instant,
}

/// Build one repaint from the polled position.
///
/// Syncs the draw clock, places the comments and says whether another frame is
/// worth requesting while the backend presenter is idle.
pub(crate) fn frame(
    track: &DanmakuTrack,
    plan: &DanmakuPlan,
    overlay: &mut DanmakuOverlay,
    query: FrameQuery,
    settings: &DanmakuSettings,
) -> DanmakuFrame {
    overlay.sync(query.position_seconds, query.paused, query.now);
    let draw_at = overlay.advance(query.now);
    // A paused picture shows the comments that were already on screen, frozen
    // where they are: pausing used to empty the overlay, which reads as the
    // comments vanishing the moment the video stops. Nothing moves while the
    // clock is held, so the layout is computed once here and the paused repaint
    // is a single frame with no further requests behind it.
    let placed = layout(
        track,
        plan,
        draw_at,
        settings,
        query.video_width,
        query.video_height,
        query.paused,
    );
    DanmakuFrame {
        placed,
        bounds: None,
        animating: overlay.is_animating(query.now),
    }
}

/// Render the absolute overlay for one frame inside the fitted video bounds.
pub(crate) fn render(
    video_bounds: Bounds<Pixels>,
    placed: &[PlacedDanmaku],
    settings: &DanmakuSettings,
) -> AnyElement {
    if !settings.overlay_visible() || placed.is_empty() {
        return div()
            .id("playback-danmaku-overlay-empty")
            .into_any_element();
    }

    let height = f32::from(video_bounds.size.height);
    let font_size = settings.font_size(height);
    let alpha = settings.alpha();
    let outline = (font_size * 0.045).max(1.0);
    let outline_px = px(outline);
    let placed = placed.to_vec();
    let settings = settings.clone();

    // A canvas instead of one div per comment: the child tree keeps the same
    // size no matter how many comments are on screen, and each comment is
    // shaped and painted straight into the scene. A div per comment meant a
    // layout and a text layout for every comment on every frame, which is what
    // made a dense stretch of comments fall far behind the 60 fps the video
    // itself runs at.
    canvas(
        {
            let placed = placed.clone();
            move |_, _, _| placed
        },
        move |bounds, prepared, window, cx| {
            paint_comments(
                window, cx, bounds, &prepared, font_size, &settings, alpha, outline_px,
            );
        },
    )
    .absolute()
    .left(video_bounds.origin.x)
    .top(video_bounds.origin.y)
    .w(video_bounds.size.width)
    .h(video_bounds.size.height)
    .into_any_element()
}

/// Shape every visible comment once and paint its ring and body.
///
/// Kept out of the `canvas` closure so the closure stays a call instead of an
/// indented wall that rustfmt has to re-wrap.
#[allow(clippy::too_many_arguments)]
fn paint_comments(
    window: &mut gpui::Window,
    cx: &mut gpui::App,
    bounds: Bounds<Pixels>,
    prepared: &[PlacedDanmaku],
    font_size: f32,
    settings: &DanmakuSettings,
    alpha: u8,
    outline_px: Pixels,
) {
    let line_height = px(font_size);
    let mut style = window.text_style();
    style.font_size = px(font_size).into();
    style.line_height = relative(1.0);
    if !settings.font_family.is_empty() {
        style.font_family = settings.font_family.clone().into();
    }
    style.font_weight = gpui::FontWeight::SEMIBOLD;
    // Two shaped lines per comment, not two runs in one line: a run covering a
    // partial range makes DirectWrite lay the same glyph out twice and panic on
    // a dense frame. Shaping the ring separately costs one extra shaper call
    // per visible comment and keeps both cache keys stable, because the origin
    // no longer moves between repaints.
    let mut ring_style = style.clone();
    ring_style.color = Hsla::from(rgba((RING_COLOR_RGB << 8) | u32::from(RING_ALPHA)));
    ring_style.background_color = None;
    for item in prepared.iter() {
        // The body is snapped to whole pixels and the ring is threaded from
        // the same snapped origin. A comment whose body sat on a fraction of
        // a pixel was rasterised again as a different subpixel variant on
        // every repaint: the text looked soft and the glyph cache churned
        // while a dense stretch scrolled.
        let body_at = bounds.origin + point(px(item.left.round()), px(item.top.round()));
        let size = px(font_size);
        let text: SharedString = SharedString::from(item.text.to_string());
        let length = text.len();
        let mut run = style.to_run(length);
        run.color = Hsla::from(rgba(((item.color & 0xffffff) << 8) | u32::from(alpha)));
        run.background_color = None;
        let mut ring_run = ring_style.to_run(length);
        ring_run.background_color = None;
        let body = window
            .text_system()
            .shape_line(text.clone(), size, &[run], None);
        let ring = window
            .text_system()
            .shape_line(text, size, &[ring_run], None);
        for (dx, dy) in RING_OFFSETS {
            let ring_at = body_at + point(outline_px * dx, outline_px * dy);
            _ = ring.paint(ring_at, line_height, TextAlign::Left, None, window, cx);
        }
        _ = body.paint(body_at, line_height, TextAlign::Left, None, window, cx);
    }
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

    fn track(comments: Vec<DanmakuComment>) -> DanmakuTrack {
        DanmakuTrack::new(comments, None)
    }

    /// Plan once, then draw at `position`, the way one repaint does.
    fn draw(
        track: &DanmakuTrack,
        settings: &DanmakuSettings,
        position: f64,
        width: f32,
        height: f32,
    ) -> Vec<PlacedDanmaku> {
        let plan = plan(track, settings, width, Some(height));
        layout(track, &plan, position, settings, width, height, false)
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
        let track = track(vec![comment(10.0, "first", DanmakuMode::Scroll)]);
        let placed = draw(&track, &settings, 10.5, 1920.0, 1080.0);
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
        let track = track(vec![comment(10.0, "top", DanmakuMode::Top)]);
        let placed = draw(&track, &settings, 10.1, 1920.0, 1080.0);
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
        let only_scroll = track(vec![scroll.clone()]);
        let placed = draw(&only_scroll, &settings, 10.5, 1920.0, 1080.0);
        assert_eq!(placed.len(), 1);
        assert!(placed[0].top < band);

        // Past the visible window of that fixed comment the band is empty
        // again, so the scrolling lane goes back to the top edge. The moving
        // comment is kept in the same window so it is still travelling.
        // Exactly FIXED_VISIBLE_SECONDS past the pinned moment it is gone, and
        // a comment that just fell out of its window is still walking left.
        let stale_at = 10.0 + FIXED_VISIBLE_SECONDS;
        let stale = comment(10.0, "pinned", DanmakuMode::Top);
        let moving = comment(stale_at - 1.0, "moving", DanmakuMode::Scroll);
        let stale_track = track(vec![stale, moving]);
        let placed = draw(&stale_track, &settings, stale_at, 1920.0, 1080.0);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].text.as_ref(), "moving");
        assert!(placed[0].top < band);
    }

    #[test]
    fn scrolling_lanes_never_overlap_a_visible_fixed_comment() {
        let mut settings = settings(true);
        settings.area = super::super::settings::DanmakuArea::Full;
        let track = track(vec![
            comment(10.0, "pinned", DanmakuMode::Top),
            comment(10.0, "moving", DanmakuMode::Scroll),
        ]);
        let placed = draw(&track, &settings, 10.0, 1920.0, 1080.0);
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
        let track = track(vec![
            comment(10.0, "pinned", DanmakuMode::Top),
            comment(10.0, "moving", DanmakuMode::Scroll),
        ]);
        let pick = |placed: &[PlacedDanmaku]| {
            placed
                .iter()
                .find(|item| item.text.as_ref() == "moving")
                .map(|item| item.left)
        };
        let early = draw(&track, &settings, 10.0, 1920.0, 1080.0);
        let later = draw(&track, &settings, 12.0, 1920.0, 1080.0);
        let early = pick(&early);
        let later = pick(&later);
        assert!(early.is_some() && later.is_some());
        assert!(later.unwrap_or_default() < early.unwrap_or_default());
    }

    #[test]
    fn lane_cap_keeps_further_comments_off_screen() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let track = track(vec![
            comment(10.0, "aaaa", DanmakuMode::Scroll),
            comment(10.5, "bbbb", DanmakuMode::Scroll),
        ]);
        // Both comments share the single lane, but the later one waits for the
        // first to clear the right edge instead of landing on top of it.
        let early = draw(&track, &settings, 10.2, 1200.0, 600.0);
        assert_eq!(early.len(), 1);
        // The wait is the room a same-coloured neighbour has to leave, so the
        // second comment only starts a moment after 12.0: give it that moment.
        let placed = draw(&track, &settings, 12.5, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].top, placed[0].top);
        assert!(placed[1].left > placed[0].left);
    }

    #[test]
    fn busy_lanes_delay_a_comment_instead_of_dropping_it() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let track = track(vec![
            comment(10.0, "第一", DanmakuMode::Scroll),
            comment(40.0, "第二", DanmakuMode::Scroll),
        ]);
        // Only the comment that is already due is on screen; the one that
        // belongs to a later moment waits for it instead of jumping the queue.
        let placed = draw(&track, &settings, 10.5, 1200.0, 600.0);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].time_seconds, 10.0);
        let later = draw(&track, &settings, 40.5, 1200.0, 600.0);
        assert!(later.iter().any(|item| item.time_seconds == 40.0));
    }

    #[test]
    fn a_full_lane_gets_its_comment_on_the_next_free_slot() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let track = track(vec![
            comment(10.0, "aaaa", DanmakuMode::Scroll),
            comment(10.05, "bbbb", DanmakuMode::Scroll),
        ]);
        // The lane is still busy, so the second comment is held back until the
        // first has moved clear and then trails it on the same row. The wait is
        // longer than the same-coloured rest, so the slot is due by now.
        let early = draw(&track, &settings, 10.05, 1200.0, 600.0);
        assert_eq!(early.len(), 1);
        let placed = draw(&track, &settings, 12.2, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].top, placed[0].top);
        assert!(placed[1].left > placed[0].left);
    }

    #[test]
    fn scroll_comments_move_left_over_time() {
        let settings = settings(true);
        let track = track(vec![comment(10.0, "hello", DanmakuMode::Scroll)]);
        let early = draw(&track, &settings, 10.0, 1000.0, 500.0);
        let later = draw(&track, &settings, 14.0, 1000.0, 500.0);
        assert_eq!(early.len(), 1);
        assert_eq!(later.len(), 1);
        assert!(later[0].left < early[0].left);
    }

    /// Two same-coloured comments must not run back to back on one lane: the
    /// lane gap alone reads as one long comment, which is what "overlapping"
    /// looks like on screen even though the boxes never touch.
    #[test]
    fn a_same_coloured_neighbour_keeps_its_distance() {
        let mut settings = settings(true);
        // One lane, so the only way to keep the distance is to push the second
        // comment back on the same row.
        settings.max_lanes = 1;
        let travel = f64::from(settings.travel_seconds());
        // A lane only stays busy while its comment is on screen, so a four
        // character comment is already gone when the next second starts and
        // nothing is ever compared. The long comment is what a busy lane is.
        let long = "很长很长很长很长很长的弹幕很长很长很长很长很长的弹幕";
        // Due well inside the long comment's travel: the wait of the second one
        // is then the same-coloured rest, not the moment the row clears.
        let due = 10.0 + travel * 0.3;
        let same = track(vec![
            comment(10.0, long, DanmakuMode::Scroll),
            comment(due, long, DanmakuMode::Scroll),
        ]);
        let same_plan = plan(&same, &settings, 1200.0, Some(600.0));
        let first = same_plan.assigned(0).expect("first comment is planned");
        let second = same_plan.assigned(1).expect("second comment is planned");
        assert_eq!(first.lane, second.lane);
        let rest = second.start - due;
        assert!(rest >= 0.5, "a same-coloured comment waited only {rest}s");
        // The clearance is what has to be covered: the previous comment is
        // `rest * width / travel` pixels further along its way by then.
        let cleared = rest * 1200.0 / travel;
        assert!(
            cleared >= 120.0,
            "the neighbour was only {cleared:.0}px behind the previous comment"
        );

        // Another colour due at the same moment is pushed by the lane gap only:
        // the rest is reserved for the colour it was meant for.
        let mut other = comment(due, long, DanmakuMode::Scroll);
        other.color = 0xff0000;
        let contrast = plan(
            &track(vec![comment(10.0, long, DanmakuMode::Scroll), other]),
            &settings,
            1200.0,
            Some(600.0),
        );
        let contrasting_start = contrast.assigned(1).expect("comment is planned").start;
        let contrasting_rest = contrasting_start - due;
        assert!(
            contrasting_rest < rest / 2.0,
            "another colour waited {contrasting_rest}s, as long as the same-coloured rest"
        );
    }

    /// Pausing freezes the picture instead of clearing it: the comments that
    /// were on screen stay exactly where they were.
    #[test]
    fn a_paused_frame_keeps_the_comments_on_screen() {
        let now = Instant::now();
        let settings = settings(true);
        let track = track(vec![comment(10.0, "hello", DanmakuMode::Scroll)]);
        let plan = plan(&track, &settings, 1200.0, None);
        let mut overlay = DanmakuOverlay::new();
        let query = FrameQuery {
            position_seconds: 12.0,
            paused: false,
            video_width: 1200.0,
            video_height: 600.0,
            now,
        };
        let running = frame(&track, &plan, &mut overlay, query, &settings);
        assert_eq!(running.placed.len(), 1);

        let paused = frame(
            &track,
            &plan,
            &mut overlay,
            FrameQuery {
                paused: true,
                now: now + std::time::Duration::from_millis(16),
                ..query
            },
            &settings,
        );
        assert_eq!(paused.placed.len(), 1, "a pause emptied the overlay");
        assert!(
            (paused.placed[0].left - running.placed[0].left).abs() < 1.0,
            "the comment jumped from {} to {} when the picture paused",
            running.placed[0].left,
            paused.placed[0].left
        );
        assert!(!paused.animating);
    }

    #[test]
    fn scroll_comments_never_share_a_lane() {
        let settings = settings(true);
        let track = track(vec![
            comment(10.0, "aaaa", DanmakuMode::Scroll),
            comment(10.05, "bbbb", DanmakuMode::Scroll),
        ]);
        // A lane may be reused once the comment on it has cleared the right
        // edge, so two comments can queue on the same row. What must never
        // happen is two of them covering each other.
        let placed = draw(&track, &settings, 10.9, 1200.0, 600.0);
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
        let due = 10.0 + f64::from(settings.travel_seconds()) * 0.8;
        let track = track(vec![
            comment(10.0, "aaaa", DanmakuMode::Scroll),
            comment(due, "bbbb", DanmakuMode::Scroll),
        ]);
        // Long after the tail of the first comment crossed the left edge, but
        // still inside its travel time, the single lane must accept a second
        // comment on time instead of holding it back or dropping it.
        let placed = draw(&track, &settings, due, 1200.0, 600.0);
        let shown = placed
            .iter()
            .find(|item| item.text.as_ref() == "bbbb")
            .expect("the second comment should be on screen");
        assert_eq!(shown.time_seconds, due);
        assert_eq!(shown.left, 1200.0);
    }

    #[test]
    fn fixed_comments_only_draw_in_full_area_mode() {
        let full_track = track(vec![comment(10.0, "top", DanmakuMode::Top)]);
        let mut full = settings(true);
        full.area = super::super::settings::DanmakuArea::Full;
        assert_eq!(draw(&full_track, &full, 10.5, 1000.0, 500.0).len(), 1);

        let mut scroll_only = settings(true);
        scroll_only.area = super::super::settings::DanmakuArea::ScrollOnly;
        assert!(draw(&full_track, &scroll_only, 10.5, 1000.0, 500.0).is_empty());
    }

    #[test]
    fn layout_is_empty_for_degenerate_bounds() {
        let settings = settings(true);
        let track = track(vec![comment(1.0, "x", DanmakuMode::Scroll)]);
        assert!(draw(&track, &settings, 1.0, 0.0, 500.0).is_empty());
        assert!(draw(&track, &settings, 1.0, 1000.0, 0.0).is_empty());
    }

    #[test]
    fn scroll_comments_stay_inside_the_video() {
        let settings = settings(true);
        let track = track(vec![comment(1.0, "some text", DanmakuMode::Scroll)]);
        let placed = draw(&track, &settings, 1.0, 800.0, 450.0);
        assert_eq!(placed.len(), 1);
        let font_size = settings.font_size(450.0);
        assert!(placed[0].left <= 800.0);
        assert!(placed[0].left >= -estimated_text_width("some text", font_size) - 1.0);
        assert!(placed[0].top >= 0.0 && placed[0].top < 450.0);
        assert_eq!(placed[0].time_seconds, 1.0);
        assert!(placed[0].width > 0.0);
    }

    #[test]
    fn comments_older_than_the_window_scroll_off_the_left_edge() {
        let settings = settings(true);
        let track = track(vec![comment(10.0, "old", DanmakuMode::Scroll)]);
        // A stale comment whose tail has already crossed the left edge is
        // culled: its lane is released and it does not appear in the overlay.
        let placed = draw(
            &track,
            &settings,
            10.0 + f64::from(settings.travel_seconds()) + 2.0,
            800.0,
            450.0,
        );
        assert!(
            placed.is_empty(),
            "stale comment should be culled, len={}",
            placed.len()
        );
    }

    /// Planning is index based, so a comment that waited for its lane has to
    /// keep the slot it was given even when only the tail of its wait is on
    /// screen.
    #[test]
    fn a_waiting_comment_keeps_its_assigned_lane() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let track = track(vec![
            comment(10.0, "aaaa", DanmakuMode::Scroll),
            comment(10.05, "bbbb", DanmakuMode::Scroll),
        ]);
        let plan = plan(&track, &settings, 1200.0, None);
        let assigned = plan.assigned(1).expect("the second comment is planned");
        assert!(assigned.start > 10.05, "the second comment should wait");
        // Right before its start nothing of it may be drawn.
        let before = layout(
            &track,
            &plan,
            assigned.start - 0.05,
            &settings,
            1200.0,
            600.0,
            false,
        );
        assert!(before.iter().all(|item| item.text.as_ref() != "bbbb"));
        // From its start on it enters at the right edge, on the shared lane.
        let shown = layout(
            &track,
            &plan,
            assigned.start,
            &settings,
            1200.0,
            600.0,
            false,
        );
        let waited = shown
            .iter()
            .find(|item| item.text.as_ref() == "bbbb")
            .expect("the waited comment should be on screen");
        assert_eq!(waited.left, 1200.0);
        let first = shown
            .iter()
            .find(|item| item.text.as_ref() == "aaaa")
            .expect("the first comment should still be on screen");
        assert_eq!(waited.top, first.top);
    }

    /// The plan is what keeps a dense track cheap: it walks the whole track once
    /// and every later repaint only looks values up.
    #[test]
    fn planning_once_matches_every_repaint() {
        let settings = settings(true);
        let track = track(vec![
            comment(10.0, "one", DanmakuMode::Scroll),
            comment(10.05, "two", DanmakuMode::Scroll),
            comment(11.0, "three", DanmakuMode::Scroll),
        ]);
        let plan = plan(&track, &settings, 1200.0, None);
        for position in [10.05, 10.3, 10.5, 10.9, 11.2] {
            let fresh = plan_for(
                &track,
                &settings,
                1200.0,
                f64::from(settings.travel_seconds().max(1.0)),
                Some(600.0),
            );
            assert_eq!(
                layout(&track, &plan, position, &settings, 1200.0, 600.0, false),
                layout(&track, &fresh, position, &settings, 1200.0, 600.0, false),
                "reusing the plan changed the frame at {position}"
            );
        }
    }

    #[test]
    fn plan_is_reused_only_for_the_same_track_width_and_font() {
        let settings = settings(true);
        let shorter = track(vec![comment(10.0, "one", DanmakuMode::Scroll)]);
        let travel = f64::from(settings.travel_seconds().max(1.0));
        let plan = plan(&shorter, &settings, 1200.0, None);
        let font = plan_font_size(None);
        assert!(plan.covers(&shorter, 1200.0, travel, settings.lane_limit(), font));
        assert!(!plan.covers(&shorter, 1600.0, travel, settings.lane_limit(), font));
        assert!(!plan.covers(&shorter, 1200.0, travel, 2, font));
        // A bigger font measures the comments differently, so the rows the plan
        // reserved are no longer the rows the drawn comments need.
        assert!(!plan.covers(&shorter, 1200.0, travel, settings.lane_limit(), font * 2.0));
        let longer = track(vec![
            comment(10.0, "one", DanmakuMode::Scroll),
            comment(20.0, "two", DanmakuMode::Scroll),
        ]);
        assert!(!plan.covers(&longer, 1200.0, travel, settings.lane_limit(), font));
    }

    /// The clock advances between repaints even while the polled position is
    /// still the same, which is what makes the movement smooth.
    #[test]
    fn the_clock_advances_between_polls() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, now);
        let first = overlay.advance(now);
        let later = overlay.advance(now + std::time::Duration::from_millis(16));
        let again = overlay.advance(now + std::time::Duration::from_millis(32));
        assert!(later > first, "{later} should be past {first}");
        assert!(again > later, "{again} should be past {later}");
        // The repaint a poll lands on starts an accelerated catch-up instead of
        // drawing the whole poll gap in one step, and the step it can take is
        // bounded both by the ceiling and by twice the step the previous frame
        // took, so a poll never turns into a jump.
        let opening = CATCH_UP_CEILING_SECONDS.min(FRAME_SECONDS + 1e-9);
        assert!((first - (10.0 + opening)).abs() < 1e-9, "first was {first}");
        let expected = (16e-3f64).min(opening * 2.0).min(CATCH_UP_CEILING_SECONDS);
        assert!(
            (later - (first + expected)).abs() < 1e-9,
            "later was {later}"
        );
    }

    /// A frame that arrives a hair before the video's next frame time is drawn
    /// at the position it interpolated, not rounded back onto a grid: rounding
    /// is what made every repaint repeat the previous one.
    #[test]
    fn frames_are_not_rounded_back_onto_a_grid() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, now);
        let first = overlay.advance(now + std::time::Duration::from_millis(8));
        let second = overlay.advance(now + std::time::Duration::from_millis(16));
        assert!(second > first, "{second} should be past {first}");
        assert!(
            second - first <= 0.016 + 1e-9,
            "{second} moved too far past {first}"
        );
        assert!(second - first > 0.0, "{second} should still move");
    }

    #[test]
    fn the_clock_never_runs_backwards_on_a_late_poll() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, now);
        // One frame then a poll a second later at a position that barely moved:
        // the clock trims that drift at the ceiling rate over the following
        // frames instead of snapping back.
        let ahead = overlay.advance(now);
        overlay.sync(10.02, false, now + std::time::Duration::from_secs(1));
        let after = overlay.advance(now + std::time::Duration::from_secs(1));
        let mut caught_up = after;
        for step in 1..=40u32 {
            let at = now + std::time::Duration::from_millis(1000 + 16 * u64::from(step));
            caught_up = overlay.advance(at);
        }
        assert!(
            caught_up >= ahead,
            "{caught_up} should not step back from {ahead}"
        );
        assert!(
            (caught_up - 10.02).abs() < 0.05,
            "{caught_up} should reach the poll"
        );
    }

    #[test]
    fn the_clock_jumps_on_a_seek_and_holds_when_paused() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, now);
        overlay.sync(300.0, false, now + std::time::Duration::from_millis(16));
        let seeked = overlay.advance(now + std::time::Duration::from_millis(16));
        // The clock restarts on the polled position here, then trims the gap the
        // seek left over a frame or two instead of teleporting onto it.
        assert!(
            (300.0 - seeked).abs() <= 300.0 * DRIFT_CORRECTION + 1e-9,
            "{seeked} should be within one correction of the seek"
        );

        let paused_at = now + std::time::Duration::from_millis(16);
        overlay.sync(300.0, true, paused_at);
        let held = overlay.advance(paused_at);
        let later = overlay.advance(paused_at + std::time::Duration::from_millis(500));
        assert_eq!(held, later);
        assert!(!overlay.is_animating(paused_at + std::time::Duration::from_millis(500)));
    }

    /// Every repaint keeps asking for the next one while the picture runs, so a
    /// poll gap never drops the frame loop.
    #[test]
    fn a_steady_clock_always_asks_for_the_next_frame() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, now);
        assert!(overlay.is_animating(now));
        // The first repaint starts the accelerated catch-up, so it must still
        // be a movement past the poll it started from.
        let first = overlay.advance(now);
        assert!(
            first > 10.0,
            "{first} should be past the poll it started from"
        );
        // A repaint a frame later is due again, however far the poll is away.
        assert!(overlay.is_animating(now + std::time::Duration::from_millis(16)));
        // But a repaint in the same instant is not: the loop rests until the
        // next frame instead of spinning a present per microsecond.
        assert!(!overlay.is_animating(now + std::time::Duration::from_millis(2)));
        // A poll that keeps arriving is drawn too, so the view must never drop
        // the frame loop while the clock still has something to move.
        let settled = now + std::time::Duration::from_millis(100);
        overlay.sync(10.1, false, settled);
        let soon = settled + std::time::Duration::from_millis(16);
        assert!(overlay.is_animating(soon));
        // A poll that keeps arriving must not drop the frame loop either: while
        // the picture runs the overlay keeps asking, so the drift the poll
        // found is trimmed on screen instead of waiting for the next poll.
        let drained = settled + std::time::Duration::from_millis(500);
        assert!(overlay.is_animating(drained));
    }
    /// A pause leaves the clock stopped; the first poll after playback resumes
    /// must start it again, otherwise one pause froze the overlay for good.
    #[test]
    fn playback_resuming_restarts_the_clock() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, now);
        overlay.sync(10.0, true, now + std::time::Duration::from_millis(16));
        let held = overlay.advance(now + std::time::Duration::from_secs(30));
        assert_eq!(held, 10.0);
        assert!(!overlay.is_animating(now + std::time::Duration::from_secs(30)));

        let resumed_at = now + std::time::Duration::from_secs(30);
        overlay.sync(10.1, false, resumed_at);
        let soon = resumed_at + std::time::Duration::from_millis(16);
        assert!(overlay.is_animating(soon));
        assert!(overlay.advance(soon) > 10.0);
    }
}
