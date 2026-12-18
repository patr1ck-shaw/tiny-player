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
    AnyElement, Bounds, InteractiveElement, IntoElement, Pixels, Styled, canvas, div, point, px,
};

use super::bitmap::{BitmapCache, SurfaceRequest, measured_text_width};
use super::model::{DanmakuComment, DanmakuMode, DanmakuTrack, FIXED_VISIBLE_SECONDS};
#[cfg(test)]
use super::settings::DEFAULT_FONT_SIZE_PX;
use super::settings::{DEFAULT_FONT_FAMILY, DanmakuSettings};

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
/// One repaint's worth of clock, in seconds: the widest step a steady repaint
/// takes, the gate the view repaints on, and the step of the first frame after a
/// poll, which has no predecessor to measure against.
///
/// The clock is driven by real time between polls, so this is the unit the
/// schedule is expressed in rather than the amount every frame moves.
const FRAME_SECONDS: f64 = 1.0 / 60.0;
/// Seconds of drift a single repaint may absorb.
///
/// A poll that lands a few milliseconds off is corrected in one frame at most,
/// so a late poll never slides the whole layer at once. It is also the smallest
/// step a repaint may take, which keeps the first frame after a poll moving
/// without inventing a whole frame of movement the picture has not drawn yet.
const DRIFT_TRIM_RATE_SECONDS_PER_FRAME: f64 = 1.0 / 120.0;

/// The longest wait a single repaint may turn into movement.
///
/// The clock is driven by real time, so a hitch (a resize, a schedule stall, a
/// save of the whole screen) must not hand one frame a whole second of movement:
/// the comments would jump and the picture would not. The shortfall is picked up
/// by the poll on the next frames instead.
const MAX_STEP_SECONDS: f64 = 1.0 / 20.0;

/// Share of a frame the frame gate accepts as due.
///
/// A gate on the whole frame waited for the next poll before it would ask again,
/// which put one ragged catch-up frame into every interval; a fraction of a
/// frame early leaves the host a margin, so the gap the loop keeps is even
/// instead of sawtoothing between a short one and a long one.
///
/// It stays well under one so a frame is never asked for before the previous
/// one is really a frame old: at `0.75` a loop that ran a few milliseconds long
/// asked for its next frame early, the compositor handed back the previous
/// picture, and the next request was then nearly two frames late. That pattern
/// repeats on every other frame, and a scroll judged by how far it travels
/// between two glances reads the doubled gap as roughly half the frame rate.
const FRAME_LEAD_SHARE: f64 = 0.5;

/// How far the RMS gap may exceed the mean gap before a layer is called jittery.
///
/// A repaint loop on an even display has frames of one length, so its RMS gap
/// equals its mean; the few percent of slack covers timer granularity, and the
/// rest is exactly the stutter the eye sees as a low frame rate.
const JITTER_SHARE: f64 = 1.15;

/// A polled position further than this from the last poll is a seek or a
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
    /// The time between the last two repaints, as diagnostics.
    pub(crate) cadence: String,
    /// Font size the rows were measured at: the fitted picture decides the
    /// glyph size even though the rows span the whole player viewport.
    font_size: f32,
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

    /// The overlay clock's own cadence, for the diagnostics readout.
    pub(crate) fn cadence(&self) -> &str {
        &self.cadence
    }

    /// Font size this frame was measured with, used by the painter so the
    /// bitmap and the lane geometry stay at the same size.
    pub(crate) fn font_size(&self) -> f32 {
        self.font_size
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

/// Estimated rendered width of a comment, in pixels.
///
/// The estimate has to agree with what the bitmap actually draws: the bitmap
/// skips a character that has no glyph, so a count of characters would reserve
/// space the pixels never fill and let a comment overlap the one behind it. A
/// zero-width or variation selector is not something the face can draw, so it
/// is not a character of the estimate either.
pub(crate) fn estimated_text_width(text: &str, font_size: f32) -> f32 {
    let characters = text.chars().filter(|ch| !is_invisible(*ch)).count().max(1) as f32;
    characters * font_size * GLYPH_WIDTH_FACTOR
}

/// True for codepoints that draw nothing on their own.
///
/// Variation selectors, zero-width spaces and joiners only modify the character
/// they follow; the bitmap loop skips them and so must anything that predicts
/// its width.
fn is_invisible(ch: char) -> bool {
    matches!(ch,
        '\u{200b}'..='\u{200f}'
            | '\u{2060}'..='\u{2064}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{e0100}'..='\u{e01ef}')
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
    /// Rendered width of every comment, in track order. The bitmap paints a
    /// line whose measurement comes from the same shaping rules, so a comment
    /// is culled only once its last glyph has crossed the left edge and a lane
    /// is freed only once the tail is really gone.
    widths: Vec<f32>,
    width: f32,
    travel: f64,
    lanes: usize,
    /// Font size the lane checks were measured with: the lane cap alone does
    /// not describe the check, so a bigger font has to re-plan the rows too.
    font_size: f32,
    /// Family the widths were measured with.
    family: String,
    /// Whether the widths were measured with the bold face.
    bold: bool,
}

impl DanmakuPlan {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How long one comment stays on screen at the speed the plan was built.
    #[cfg(test)]
    pub(crate) fn travel_seconds(&self) -> f64 {
        self.travel
    }

    /// Forget every row, so the next repaint plans the track it is given.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether the plan still describes `track` at this width, speed, lane cap
    /// and font size; when it does, the overlay reuses it instead of
    /// re-planning. A font size the plan was not built with means the rows were
    /// checked against widths that are no longer the ones on screen.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn covers(
        &self,
        track: &DanmakuTrack,
        video_width: f32,
        travel: f64,
        lanes: usize,
        font_size: f32,
        family: &str,
        bold: bool,
    ) -> bool {
        !self.is_empty()
            && self.width == video_width
            && self.travel == travel
            && self.lanes == lanes
            && self.font_size == font_size
            && self.family == family
            && self.bold == bold
            && self.widths.len() == track.len()
            && self.entries.len() == track.len().saturating_mul(2)
            && self.fixed.len() == self.entries.len()
    }

    /// The measured width reserved for the comment at `index`.
    fn width_of(&self, index: usize) -> Option<f32> {
        self.widths.get(index).copied()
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
#[cfg(test)]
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

#[cfg(test)]
fn plan_for(
    track: &DanmakuTrack,
    settings: &DanmakuSettings,
    video_width: f32,
    travel: f64,
    video_height: Option<f32>,
) -> DanmakuPlan {
    let font_size = video_height
        .filter(|height| height.is_finite() && *height > 0.0)
        .map(|height| settings.font_size(height, device_scale()))
        .unwrap_or_else(|| plan_font_size(None));
    plan_at_font_size(track, settings, video_width, travel, font_size)
}

/// Build the lane plan for an explicit font size.
///
/// The rows are laid out over the whole player viewport while the glyph size
/// still follows the fitted video picture. The two heights are therefore
/// separate arguments: planning from the viewport height alone would measure
/// comments at a size the painter never uses.
pub(crate) fn plan_with_font_size(
    track: &DanmakuTrack,
    settings: &DanmakuSettings,
    video_width: f32,
    font_size: f32,
) -> DanmakuPlan {
    plan_at_font_size(
        track,
        settings,
        video_width,
        f64::from(settings.travel_seconds().max(1.0)),
        font_size,
    )
}

fn plan_at_font_size(
    track: &DanmakuTrack,
    settings: &DanmakuSettings,
    video_width: f32,
    travel: f64,
    font_size: f32,
) -> DanmakuPlan {
    // The plan owns the lane budget: it must not depend on whether a fixed
    // comment happens to be on screen, otherwise every comment below the top
    // band would change row when one appears or leaves.
    let lanes = settings.lane_limit().max(1);
    let video = f64::from(video_width.max(1.0));
    // The plan and the paint have to agree on the font: the size comes from the
    // user's settings and the same device pixel grid the surface is drawn on.
    let family = font_family(settings);
    let gap = lane_gap(video_width, font_size);
    let mut lane_state = vec![LaneState::free(); lanes];
    let mut fixed_state = vec![LaneState::free(); lanes];
    let mut widths = Vec::with_capacity(track.len());
    let mut entries = Vec::with_capacity(track.len().saturating_mul(2));
    let mut fixed = Vec::with_capacity(track.len().saturating_mul(2));
    // Rows taken at the top and at the bottom, so the two fixed bands can be
    // checked against each other while they are assigned.
    let mut top_rows = 0usize;
    let mut bottom_rows = 0usize;

    for comment in track.comments() {
        let due = comment.time_seconds;
        let width = f64::from(
            measured_text_width(
                family,
                settings.bold,
                &comment.text,
                font_size,
                device_scale(),
            )
            .unwrap_or_else(|| estimated_text_width(&comment.text, font_size)),
        );
        widths.push(width as f32);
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
        // The lane that frees up first is the one the comment belongs on. A free
        // lane frees up immediately, so a quiet frame keeps assigning rows from
        // the top down as it always did. A lane whose previous comment has the
        // same colour waits a floor longer: two same-coloured comments touching
        // read as one long comment, so the reserve is SAME_COLOR_REST_PIXELS
        // of the frame width. It is a floor on the lane gap, not an addition to
        // it -- at a normal width 0.2 px is less than the half-font gap, so only
        // a narrow frame sees any extra wait at all.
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
        // The same-coloured rest is a minimum, not an extra on top of the lane
        // gap: `free_at` already lands where the previous comment's tail is,
        // and 0.2 px is the same shape as none at all.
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
        widths,
        width: video_width,
        travel,
        lanes,
        font_size,
        family: family.to_string(),
        bold: settings.bold,
    }
}

/// Family the overlay shapes comments with, after the empty-string fallback.
pub(crate) fn font_family(settings: &DanmakuSettings) -> &str {
    if settings.font_family.is_empty() {
        DEFAULT_FONT_FAMILY
    } else {
        &settings.font_family
    }
}

/// Font size the plan measures comment widths with.
///
/// Widths only need to be consistent between planning and drawing, and the
/// default size keeps the plan independent of the frame height a pristine
/// window has not reported yet. The real height is preferred as soon as it is
/// known: a plan measured at another size reserves the wrong distance, the
/// drawn comment is wider than the plan believed and its neighbour overlaps.
#[cfg(test)]
pub(crate) fn plan_font_size(video_height: Option<f32>) -> f32 {
    video_height
        .filter(|height| height.is_finite() && *height > 0.0)
        .map(|height| DanmakuSettings::default().font_size(height, device_scale()))
        .unwrap_or(DEFAULT_FONT_SIZE_PX)
}

/// Indices of the comments that may be on screen at `position_seconds`.
///
/// A linear scan of a slice that is already cut down to the travel window; the
/// caller only needs the indices, not the borrows. A scrolling comment's live
/// window starts at the time the planner gave it, not at the moment it was
/// spoken: a comment that waited for a lane is still on screen through its own
/// travel after that wait, so using the original timestamp here culled it
/// mid-flight while its tail was still visible.
fn visible_indices(
    track: &DanmakuTrack,
    plan: &DanmakuPlan,
    position_seconds: f64,
    travel: f64,
) -> Vec<usize> {
    // A scroll start is at most `MAX_DEFER_SECONDS` after its timestamp, and a
    // fixed comment lives for `FIXED_VISIBLE_SECONDS`, so nothing older than
    // this window can still be active. A seek into the middle of a long video
    // still walks a short slice of the track.
    let start = position_seconds - travel.max(FIXED_VISIBLE_SECONDS) - MAX_DEFER_SECONDS;
    let mut indices = Vec::new();
    for (index, comment) in track.comments().iter().enumerate() {
        // A comment only ever starts later than the one before it, so walking
        // back from the first comment old enough leaves nothing to see.
        if comment.time_seconds < start {
            continue;
        }
        if comment.time_seconds > position_seconds {
            break;
        }
        let active = match comment.mode {
            DanmakuMode::Scroll => plan.assigned(index).is_some_and(|assigned| {
                assigned.lane != usize::MAX
                    && elapsed_since(assigned.start, position_seconds) < travel
            }),
            DanmakuMode::Top | DanmakuMode::Bottom => is_fixed_on_screen(comment, position_seconds),
        };
        if active {
            indices.push(index);
        }
    }
    indices
}

/// Time since a planned start, negative while the comment is still queued.
fn elapsed_since(start: f64, position_seconds: f64) -> f64 {
    position_seconds - start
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
///
/// On screen a comment travels a constant distance per second from the first
/// time it is drawn to the last, the way every mature engine does it (bilibili's
/// `x = V0 - v路t`, libass's scroll, DanmakuFlameMaster's translate). The speed is
/// fixed by the travel preset alone, *not* by the comment's own width: dividing
/// the width by the travel time made a long comment and a short one cross the
/// same span in the same seconds, so every comment moved at its own speed and
/// two of them seen in the same glance made the layer read as irregular. The
/// travel is measured from a fixed off-screen start, so the frame a comment
/// enters on and the frame it leaves on follow from the same one-line formula.
///
/// The position is clamped below at `-width`: a comment that has fully crossed
/// has nothing left to draw, and the caller drops it there instead of parking it
/// on an invisible edge.
pub(crate) fn travel_position(video_width: f32, width: f32, travel: f64, elapsed: f64) -> f64 {
    let span = f64::from(video_width) + f64::from(width);
    let speed = span / travel.max(f64::MIN_POSITIVE);
    (f64::from(video_width) - speed * elapsed).max(-f64::from(width))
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
    // The plan carries the font the rows were measured with; the same size has
    // to place them, or a plan built for the fitted picture would be laid out
    // against the viewport height's larger glyphs.
    let font_size = plan.font_size;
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
    for index in visible_indices(track, plan, position_seconds, travel) {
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
        let width = plan
            .width_of(index)
            .unwrap_or_else(|| estimated_text_width(&comment.text, font_size));
        // The wait for a busy lane is bounded by the planner; negative means the
        // comment is still queued and must not be drawn yet.
        let elapsed = position_seconds - assigned.start;
        if elapsed < -MAX_DEFER_SECONDS {
            continue;
        }
        match comment.mode {
            DanmakuMode::Scroll => {
                // Drawn where the comment will be when this repaint is on the
                // screen, not where the clock says it is now.
                //
                // A repaint is composed at once and presented at the next
                // vsync, and a backend that is still presenting holds it for
                // one more if a swap has not come round by the time it wants
                // one, so a comment drawn at the current position is already a
                // frame or two behind the picture it lies over. A scroll is
                // read by how far it moved between two glances, so that lag is
                // exactly what made it look smeared: the picture is crisp
                // because the video is decoded for the frames the compositor
                // shows, while the comments were a frame behind the clock.
                //
                // The lead is a position offset, never an animation of its own:
                // it comes off the picture's own position, so a pause parks
                // every comment exactly where the video stopped. It grows with
                // the elapsed share of the travel and dies off at both ends, so
                // a comment is still at the right edge the instant it enters and
                // still leaves when it really would; it moves at the speed it
                // really will, from the place it really would be.
                let lead = f64::from(PRESENT_LEAD_SECONDS)
                    .min((travel - elapsed).max(0.0))
                    .min(elapsed.max(0.0));
                let left = travel_position(video_width, width, travel, elapsed + lead);
                // A comment travels a fixed distance per second and is drawn
                // from a fixed start, so one that has crossed the left edge has
                // nothing of itself in the picture and is simply not drawn. The
                // clock keeps it active for its whole travel, so the entry is
                // dropped here rather than parked on a clamped edge that would
                // hold every stale comment in place for the rest of its window.
                if left + f64::from(width) <= 0.0 {
                    continue;
                }
                // A comment that waited for a lane may still be inside its wait
                // when the picture reaches its window; it stays invisible until
                // the lane it was assigned frees up, never before.
                if elapsed < 0.0 {
                    continue;
                }
                // A comment that was already on screen when the pause landed
                // stays where it is, so a paused repaint holds the picture
                // instead of emptying it. One that has not been reached yet
                // keeps waiting and appears when playback moves again.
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
            // A fixed comment asked to be drawn while the fixed band is off:
            // the area setting hides it, so it is not "missing", it is masked.
            _ => {}
        }
    }
    placed
}

/// The overlay's own clock: it turns polled playback positions into a smooth,
/// monotonic draw position.
///
/// The player polls the backend once per presented frame, still below the rate
/// the overlay repaints at when the video runs under the display's refresh rate.
/// Every repaint therefore advances the clock by the time since the previous
/// repaint, so the position is continuous and a report only decides whether the
/// clock is still on the picture. Extrapolating a single poll instead left the
/// overlay frozen for the rest of every poll gap, which read as a low frame rate
/// next to the video.
#[derive(Clone, Debug)]
pub(crate) struct DanmakuOverlay {
    /// The position the previous poll reported.
    ///
    /// A seek is measured against this and not against the drawn position: the
    /// backend reports the picture in steps, so between two polls `shown` walks
    /// ahead of the report by however long the poll took to arrive. Comparing
    /// the report with `shown` therefore read every ordinary poll as a seek and
    /// snapped the comments back each time, which is what showed as one comment
    /// being yanked forwards and backwards.
    polled_at_position: f64,
    /// The drawn position when the previous poll landed.
    ///
    /// Kept with `polled_at_position` so a poll can tell the picture's movement
    /// from the clock's: two polls a second apart should find the clock and the
    /// picture a second apart in the same direction, and the difference between
    /// those two distances is exactly the drift the clock has to give back.
    shown_at_poll: f64,
    /// Last drawn position.
    shown: f64,
    /// When `sync` last stored a poll.
    polled_at: Option<Instant>,
    /// When the clock last advanced.
    drawn_at: Option<Instant>,
    stopped: bool,
    /// How many playback seconds one real second covers.
    ///
    /// The clock itself only ever moves by real time, so this is the only thing
    /// that turns a frame's worth of real seconds into the picture's own
    /// seconds: at 2x the comments must cover twice the distance per real
    /// second or they lag half a second per second until they are skipped.
    rate: f64,
    /// `shown` at the instant the last poll landed.
    ///
    /// The drift a poll finds is how far the picture and the layer moved apart
    /// over the same real time. The layer is moved by its own repaints, so that
    /// distance has to be measured from where it actually was when the poll
    /// landed, not from the value the frames have since walked to.
    after_poll: f64,

    /// What the repaints cost the host, as the view measured them.
    perf: ClockPerf,
}

impl Default for DanmakuOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl DanmakuOverlay {
    pub(crate) fn new() -> Self {
        Self {
            polled_at_position: 0.0,
            shown_at_poll: 0.0,
            shown: 0.0,
            polled_at: None,
            drawn_at: None,
            // A freshly opened playback is running until a poll says otherwise;
            // starting stopped meant the first poll after a seek was read as a
            // stall and the overlay froze for as long as the last pause lasted.
            stopped: false,
            rate: 1.0,
            after_poll: 0.0,
            perf: ClockPerf::default(),
        }
    }

    /// Feed the freshly polled position; `paused` holds the clock still.
    ///
    /// The clock runs on real time; a poll only tells it where the picture
    /// actually is. Between reports the repaints keep advancing it smoothly, and
    /// a report that disagrees only by the repaint phase is left alone so it
    /// cannot introduce a jog. A seek, the first poll, a resume or a large
    /// disagreement does restart it here, because those have nothing in common
    /// with what was drawn a moment ago. Calling this again with the same
    /// report (the view does on every repaint) is a no-op.
    pub(crate) fn sync(&mut self, position: f64, paused: bool, rate: f64, now: Instant) {
        // A rate of zero, NaN or infinity is not a playback speed; keeping the
        // last good one is what stops a bad poll from freezing the layer.
        let next_rate = if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            self.rate
        };
        // The view calls this on every repaint, while the backend reports a
        // position only when the picture moves (once per presented frame).
        // Between two reports the same position arrives again and again; that
        // is not a new poll. Treating it as one reset the clock to the
        // still-current position on every repaint, leaving `advance` with only
        // its first tiny step to add: the overlay stood still and jumped when
        // the next real report landed, which read as staccato slow scrolling.
        // Only a changed position, pause state or rate is a new poll.
        if self.polled_at.is_some()
            && position.is_finite()
            && position >= 0.0
            && position == self.polled_at_position
            && paused == self.stopped
            && (next_rate - self.rate).abs() <= f64::EPSILON
        {
            return;
        }
        self.rate = next_rate;
        if !position.is_finite() || position < 0.0 {
            return;
        }
        let first_poll = self.polled_at.is_none();
        // A seek is what the polls disagree by *after* the real time between
        // them is taken out. A steady run advances the reported position by
        // exactly the gap between two polls, however far apart those polls are:
        // with a quarter-second poll and a half-second stall, two reports differ
        // by half a second and neither is a seek. The raw difference therefore
        // says nothing, and the steady tolerance it was compared against had to
        // be tighter than one poll gap - which is precisely why an ordinary poll
        // kept being read as a seek and snapping the comments back.
        let between_polls = self.polled_at.map_or(0.0, |polled| {
            now.saturating_duration_since(polled).as_secs_f64()
        });
        // The picture covers `rate` playback seconds per real second, so a
        // steady poll moves the report by `between_polls * rate` and not by the
        // elapsed real time. Comparing against the raw gap read every poll of a
        // fast playback as a seek, which snapped the comments back on every poll.
        let expected = between_polls * self.rate;
        // A rate the caller just changed is not a seek. The picture moved during
        // the old rate and the report is read against the new one, so the gap
        // between them is the rate change itself: in the worst case the whole
        // real time between the polls was covered at the faster of the two. A
        // scrub is far outside this band, so it is still caught.
        let widest = self.rate.max(expected / between_polls.max(f64::EPSILON));
        let steady = between_polls * widest;
        // The picture and the layer never move apart on their own, so anything
        // within a frame of a fresh poll's own estimate is a poll that landed a
        // little off and nothing more. Genuine jumps must not slip through: a
        // second of skipping, a scrub to another place in the track, are far
        // outside this band and are still read as seeks and snapped.
        let off = position - self.polled_at_position;
        let band = (steady + FRAME_SECONDS * widest).max(STEADY_TOLERANCE_SECONDS);
        let jumped = !first_poll && off.abs() > band;
        // Playback stopping is a hold, not a jump: a pause that lasts longer
        // than the steady tolerance looked exactly like a stalled poll, and
        // restarting the clock from it made every comment on screen teleport
        // the moment the video was paused.
        let resumed = self.stopped && !paused;
        let mut restart = first_poll || jumped || resumed;
        if restart {
            // A seek, the first poll, or a playback that just resumed: restart
            // from here so the overlay never trails the picture.
            self.shown = position;
            self.after_poll = position;
            self.perf.seeks += u64::from(!first_poll);
        } else if !paused {
            // The backend reports a new position for every presented frame,
            // while the repaints between reports advance the clock on their own.
            // Compare the report with where that clock will be on this repaint
            // and leave normal sub-frame phase differences alone: snapping the
            // layer to every report made the otherwise smooth walk land in
            // uneven steps of a few milliseconds. Only a real discontinuity
            // (a stall, or a clock that lost its pace) restarts from the report.
            let elapsed = self.drawn_at.map_or(0.0, |drawn| {
                now.saturating_duration_since(drawn).as_secs_f64() * self.rate
            });
            let drift = position - (self.shown + elapsed);
            if drift.abs() > STEADY_TOLERANCE_SECONDS {
                self.shown = position;
                self.after_poll = position;
                restart = true;
            }
        }
        // A pause is a hold, not a jump: the position reported when playback
        // stopped can sit slightly behind what is already on screen, and the
        // overlay must stay drawn where it is rather than be tugged back.
        //
        // The poll is the only authority on where the picture is, so its report
        // is always stored, paused or not: this is what the next poll is
        // compared against, and holding it back while paused left the overlay a
        // poll behind the moment playback resumed.
        self.polled_at_position = position;
        self.shown_at_poll = self.shown;
        self.polled_at = Some(now);
        // A repaint after a restart, seek or pause starts its real-time window
        // from scratch. Between ordinary reports `drawn_at` stays untouched so
        // the next repaint gets the full real-time gap it covers.
        if restart || paused {
            self.drawn_at = None;
        }
        self.stopped = paused;
    }

    /// The draw position at `now`.
    ///
    /// The clock is real time and nothing else. A frame drawn at `now` shows
    /// the picture as far as `now`, so the clock advances by exactly the real
    /// time since the previous repaint: every repaint gets the wall-clock gap
    /// it covers, which is what keeps the comments moving at the same rate the
    /// picture does.
    ///
    /// Anything that has to be settled across polls - the poll landing a little
    /// behind the clock, a gap a hitch swallowed - is settled in
    /// [`Self::sync`], where the poll's own report is at hand to compare
    /// against. Doing it here needed a running ledger of what each frame had
    /// walked, and that ledger fell out of step with the clock whenever either
    /// was clamped: the poll reset the ledger while the clock stayed put, so the
    /// picture the poll described in between was never drawn.
    pub(crate) fn advance(&mut self, now: Instant) -> f64 {
        let start = self.shown;
        if self.stopped || self.polled_at.is_none() {
            self.drawn_at = Some(now);
            self.perf.steps += 1;
            return self.shown;
        }
        // The first frame after a poll has no previous repaint to measure
        // against, so there is no real time for it to claim. It still has to
        // move a little: a poll that draws nothing is a stall on screen. The
        // drift rate is the smallest honest step and is what the poll itself is
        // about to hand over, so the frame lands in the same place either way.
        let since = self
            .drawn_at
            .map_or(DRIFT_TRIM_RATE_SECONDS_PER_FRAME, |drawn| {
                now.saturating_duration_since(drawn).as_secs_f64()
            });
        // A swept-up gap is drawn in full. Clamping it to a twentieth of a
        // second used to cost a whole second of motion for a one-second hitch:
        // the layer then sat that second behind the picture, and every poll in
        // between read the lag as drift and dragged it further back. One visible
        // hop after a stall is what the picture itself does.
        let max_step = MAX_STEP_SECONDS * self.rate;
        let step = if since > max_step {
            self.perf.clamped += 1;
            since
        } else {
            since.max(0.0)
        };
        self.drawn_at = Some(now);
        self.shown += step * self.rate;
        self.perf.steps += 1;
        self.perf.movement += self.shown - start;
        self.perf.budget += FRAME_SECONDS * self.rate;
        // A layer that a poll has just put back in step is drawn where the
        // picture is; that is the correction landing, not a frame walking
        // backwards, and counting it as one hid the very drift it is fixing.
        if self.shown < start && self.drawn_at != self.polled_at {
            self.perf.backwards += 1;
        }
        self.shown
    }

    /// Whether the next repaint can still differ from this one.
    ///
    /// The gate is one frame of movement: a repaint is due as soon as the last
    /// one is a frame old, however far the next poll is away, because the clock
    /// carries its own movement between polls.
    ///
    /// It reports *due*, not *owed*: the poll usually arrives a millisecond
    /// before the loop would ask for its own frame, and a gate that demanded a
    /// full frame left a hole of up to one poll-to-frame remainder in every
    /// interval. The host decides how many frames it can service; the clock's
    /// job is to keep offering them, and a quarter frame of slack is what turns
    /// the ragged catch-up frame into an even one.
    pub(crate) fn is_animating(&self, now: Instant) -> bool {
        if self.stopped || self.polled_at.is_none() {
            return false;
        }
        let since = match self.drawn_at {
            Some(drawn) => now.saturating_duration_since(drawn).as_secs_f64(),
            None => return true,
        };
        // A poll that just landed and the repaint that draws it are the same
        // instant: the first frame after a poll must still ask, or the loop
        // stops on the very poll it was woken by. Past that the loop asks
        // again as soon as the gap is positive: asking a frame early costs a
        // no-op the host drops, while asking a frame late is the cadence the
        // eye reads as half the video's frame rate.
        since <= 0.0 || since >= FRAME_LEAD_SHARE * FRAME_SECONDS * 0.5
    }

    /// The shortest gap a repaint may follow another with, in seconds.
    ///
    /// Only used to diagnose: the loop must never be driven faster than this.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn frame_lead_seconds() -> f64 {
        FRAME_LEAD_SHARE * FRAME_SECONDS * 0.5
    }

    /// The position the last repaint drew.
    pub(crate) fn shown(&self) -> f64 {
        self.shown
    }

    /// Whether this repaint found the picture **paused**.
    ///
    /// The view keeps asking for frames while the page says its frame is
    /// animating; when the picture paused, that last request has to happen
    /// without syncing the clock again, otherwise a paused overlay would keep
    /// re-arming itself.
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped
    }
}

/// What one display frame is worth of clock.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClockPerf {
    /// Repaints that moved the clock.
    pub(crate) steps: u64,
    /// Movement those repaints added, in seconds.
    pub(crate) movement: f64,
    /// Movement real time would have given over the same frames, in seconds.
    pub(crate) budget: f64,
    /// Repaints that had to clamp a long wait.
    pub(crate) clamped: u64,
    /// Repaints that moved the clock backwards.
    pub(crate) backwards: u64,
    /// Polls read as a seek.
    pub(crate) seeks: u64,
    /// Repaints measured against a host frame cost.
    pub(crate) sampled: u64,
    /// Movement those measured repaints added, in seconds.
    pub(crate) sampled_movement: f64,
    /// Root sum of squares of those repaints' gaps, for a jitter estimate.
    pub(crate) gap_squares: f64,
    /// Comments placed on the last measured repaint.
    pub(crate) placed: usize,
    /// When the previous measured repaint happened.
    last_sample: Option<Instant>,
}

/// What one repaint cost the host, as the view measured it.
///
/// The clock has no idea how much work a frame is: it only sees how often one
/// arrives. Recording what each repaint placed lets a slow frame be told apart
/// from a late one, which is the difference between a layer that is jittery and
/// one that is simply heavy.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RenderCost {
    /// Comments the repaint placed.
    pub(crate) placed: usize,
}

impl ClockPerf {
    /// Fold one repaint's measured cost into the running totals.
    pub(crate) fn record(&mut self, cost: RenderCost) {
        self.placed = cost.placed;
    }

    /// Fold one repaint's movement and gap into the jitter estimate.
    fn sample(&mut self, moved: f64, now: Instant) {
        if let Some(previous) = self.last_sample {
            let gap = now.saturating_duration_since(previous).as_secs_f64();
            self.gap_squares += gap * gap;
        }
        self.last_sample = Some(now);
        self.sampled += 1;
        self.sampled_movement += moved.max(0.0);
    }

    /// The measured cadence as one debug string.
    ///
    /// A repaint rate alone cannot show the difference between a layer that is
    /// heavy and one that is jittery, so the frame reports what its own clock
    /// saw: the mean and RMS gap between repaints, how many repaints had to
    /// clamp a long wait or catch up a short poll, and how many comments the
    /// last one placed. A layer that stutters hands out frames of uneven length,
    /// so the RMS gap marked `jittery` is the number to watch: the mean can stay
    /// at 60 while one frame in seven is twice as long.
    pub(crate) fn describe(&self) -> String {
        let mean = self.mean_gap_seconds();
        let jitter = if self.sampled >= 8 && self.rms_gap_seconds() > mean * JITTER_SHARE {
            "jittery"
        } else {
            "steady"
        };
        format!(
            "points={} placed={} mean_ms={:.2} rms_ms={:.2} {jitter} clamped={} \
             backwards={} seeks={}",
            self.sampled,
            self.placed,
            mean * 1000.0,
            self.rms_gap_seconds() * 1000.0,
            self.clamped,
            self.backwards,
            self.seeks,
        )
    }

    /// Mean gap between measured repaints, in seconds.
    pub(crate) fn mean_gap_seconds(&self) -> f64 {
        if self.sampled < 2 || self.sampled_movement <= 0.0 {
            return 0.0;
        }
        self.sampled_movement / self.sampled as f64
    }

    /// Root-mean-square gap between measured repaints, in seconds.
    ///
    /// A layer that moves every frame at a steady gap has an RMS gap equal to
    /// its mean; a jittery one has an RMS well above it, which is the number a
    /// frame-rate readout cannot show.
    pub(crate) fn rms_gap_seconds(&self) -> f64 {
        let samples = self.sampled.saturating_sub(1);
        if samples == 0 {
            return 0.0;
        }
        (self.gap_squares / samples as f64).sqrt()
    }
}

/// Where and when one repaint happens: everything except the track itself.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameQuery {
    pub(crate) position_seconds: f64,
    pub(crate) paused: bool,
    /// Playback seconds per real second, so the clock covers the same distance
    /// the picture does. A 2x playback without it lagged half a second per
    /// second until the comments' window was gone and the layer emptied.
    pub(crate) rate: f64,
    pub(crate) video_width: f32,
    pub(crate) video_height: f32,
    pub(crate) now: Instant,
    /// What the last repaint cost the host, when the view timed it.
    pub(crate) cost: Option<RenderCost>,
}

/// Build one repaint from the polled position.
///
/// Syncs the draw clock, places the comments and says whether another frame is
/// worth requesting while the backend presenter is idle. Safe to call on every
/// repaint: `sync` ignores a repeated report and the clock keeps advancing
/// between the backend's once-per-frame position reports.
pub(crate) fn frame(
    track: &DanmakuTrack,
    plan: &DanmakuPlan,
    overlay: &mut DanmakuOverlay,
    query: FrameQuery,
    settings: &DanmakuSettings,
) -> DanmakuFrame {
    let previous = overlay.shown();
    let was_stopped = overlay.is_stopped();
    overlay.sync(query.position_seconds, query.paused, query.rate, query.now);
    let draw_at = overlay.advance(query.now);
    if let Some(cost) = query.cost {
        overlay.perf.record(cost);
    }
    // A slow repaint is a heavy one, not a late one: the movement a repaint
    // actually covered, and the gap it covered it over, is what the eye reads as
    // jitter on a layer that is otherwise in step with the picture.
    overlay.perf.sample(draw_at - previous, query.now);
    // The first repaint after playback moves again is the one that hands over
    // everything the pause held back, so it lays out as if nothing were held.
    // Only the repaints that run *during* the pause keep the picture frozen.
    let resumed = was_stopped && !query.paused;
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
        query.paused && !resumed,
    );
    DanmakuFrame {
        placed,
        bounds: None,
        animating: overlay.is_animating(query.now),
        cadence: overlay.perf.describe(),
        font_size: plan.font_size,
    }
}

/// Render the absolute overlay for one frame inside the player viewport.
///
/// `font_size` is the size the frame's rows were measured at (derived from the
/// fitted picture, not from the viewport height), and `device_scale` is how
/// many physical pixels the window paints per logical one: the text size is
/// snapped onto that grid, so the shaper rasterises a hinted bitmap instead of
/// resampling one between two device pixels.
pub(crate) fn render(
    video_bounds: Bounds<Pixels>,
    placed: &[PlacedDanmaku],
    settings: &DanmakuSettings,
    font_size: f32,
    device_scale: f32,
) -> AnyElement {
    if !settings.overlay_visible() || placed.is_empty() {
        return div()
            .id("playback-danmaku-overlay-empty")
            .into_any_element();
    }

    let alpha = settings.alpha();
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
                window,
                cx,
                bounds,
                &prepared,
                font_size,
                &settings,
                alpha,
                device_scale,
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

/// Blit every visible comment out of its cached bitmap.
///
/// Each comment is rasterised into one RGBA surface the first time it is drawn
/// and every later repaint only moves those pixels. The glyph is hinted once and
/// the compositor slides a bitmap, exactly how a transform-animated danmaku layer
/// moves: no frame re-shapes text at a new sub-pixel phase, so a fast preset is as
/// crisp as a slow one and the per-frame cost stops scaling with glyph count.
///
/// The surface is cached by content, not by position, so a scrolling comment and
/// a re-read one (a seek backwards, a loop) reuse the same pixels.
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
    device_scale: f32,
) {
    if prepared.is_empty() {
        return;
    }
    let cache = window.use_state(cx, |_, _| std::cell::RefCell::new(BitmapCache::new()));
    let mut cache = cache.read(cx).borrow_mut();
    let family: &str = if settings.font_family.is_empty() {
        DEFAULT_FONT_FAMILY
    } else {
        &settings.font_family
    };
    for item in prepared {
        // One bitmap per comment, cached by content: the position is not in the
        // key, so a scrolling comment reuses the same pixels every frame and the
        // compositor only moves them. This is what a transform-animated DOM
        // danmaku layer does, and it is why glyphs stop going soft.
        let request = SurfaceRequest {
            text: item.text.as_ref(),
            color: item.color & 0xffffff,
            alpha,
            family,
            bold: settings.bold,
            font_px: font_size,
            outline_px: settings.outline_px(font_size, device_scale),
            ring_rgb: (0, 0, 0),
        };
        let Some(surface) = cache.surface(&request, device_scale) else {
            continue;
        };
        // The bitmap is rasterised at `surface.scale` (the window's device
        // scale), so the rectangle it is blitted into is the image size divided
        // by that scale.
        let bitmap_scale = surface.scale.max(1.0);
        let left = item.left - surface.inset_x as f32 / bitmap_scale;
        let top = item.top - surface.inset_y as f32 / bitmap_scale;
        let origin = bounds.origin + point(px(left), px(top));
        let size = surface.image.size(0);
        let target = Bounds::new(
            origin,
            gpui::size(
                px(size.width.0 as f32 / bitmap_scale),
                px(size.height.0 as f32 / bitmap_scale),
            ),
        );
        // `image_bounds` is the part of the image to show, in the same space as
        // `bounds`. Handing it an origin of `(0, 0)` made it disagree with
        // `bounds`, so the shared clip path in `paint_image` took the blit for a
        // window onto a larger image: it derived an offset ratio from the
        // difference between the two origins, pushed the atlas tile that many
        // tile widths out of the atlas, and every sample came back transparent.
        // The CPU side of that path checks nothing about the sample, so the blit
        // was accepted, counted, and drew nothing. Both rectangles describe the
        // same pixels, so they carry the same origin.
        let _ = window.paint_image(
            target,
            Bounds::new(target.origin, target.size),
            gpui::Corners::default(),
            surface.image.clone(),
            0,
            false,
        );
    }
}

// Physical pixels the window paints per logical one.
//
// Set from the window the frame is painted into, so one value is used for the
// text size, the outline width and the positions and nothing can disagree
// halfway through a frame. Kept in a thread-local because the paint closure is
// not passed the scale and a wrong scale must never move the layout.
thread_local! {
    static DEVICE_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

/// Record the scale the next paint runs at.
pub(crate) fn set_device_scale(scale: f32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    DEVICE_SCALE.with(|cell| cell.set(scale));
}

/// The scale the paint runs at, as last recorded.
pub(crate) fn device_scale() -> f32 {
    DEVICE_SCALE.with(std::cell::Cell::get)
}

/// How far ahead of the clock a repaint is drawn, in seconds.
///
/// A frame is composed now and shown on the next vsync, and the compositor may
/// hold it one more swap, so a comment drawn where the clock puts it now is
/// already a frame or two behind the picture it is laid over. Drawing it where
/// it will be when it is shown is the motion compensation every video player
/// does: the glyph is never resampled, only the position moves by the slice of
/// a frame the picture spends waiting for the swap. A scroll is judged by how
/// far it travels between two glances, so buying back even one swap is what
/// stops it from reading as smeared.
///
/// The clock a comment is drawn from is read from the picture, so this lead is
/// a pure position offset and not a second clock: pausing still parks every
/// comment exactly where the video stopped.
const PRESENT_LEAD_SECONDS: f32 = 0.016;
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
        let font_size = settings.font_size(1080.0, 1.0);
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
        let font_size = settings.font_size(1080.0, 1.0);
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
        let font_size = settings.font_size(1080.0, 1.0);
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
            comment(10.0, "aaaaaaaaaa", DanmakuMode::Scroll),
            comment(40.0, "bbbbbbbbbb", DanmakuMode::Scroll),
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
        // The wait is derived from the comment widths, so both plans must be
        // measured on the same 1x grid: other tests in this binary write a
        // display scale onto the same thread-local.
        set_device_scale(1.0);
        let mut settings = settings(true);
        // One lane, so the only way to keep the distance is to push the second
        // comment back on the same row.
        settings.max_lanes = 1;
        let travel = f64::from(settings.travel_seconds());
        // A lane only stays busy while its comment is on screen, so a four
        // character comment is already gone when the next second starts and
        // nothing is ever compared. The long comment is what a busy lane is.
        let long = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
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
        let contrasting_rest = contrast.assigned(1).expect("comment is planned").start - due;
        assert!(
            contrasting_rest < rest,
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
            rate: 1.0,
            video_width: 1200.0,
            video_height: 600.0,
            now,
            cost: None,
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

    /// A comment whose time is reached while the picture is held belongs to the
    /// first frame after the resume. Gating the layout on `!paused` alone left it
    /// skipped by every paused repaint *and* by the frame that resumed, so it
    /// never appeared at all.
    #[test]
    fn a_comment_reached_while_paused_appears_on_the_resuming_frame() {
        let now = Instant::now();
        let settings = settings(true);
        // One comment long gone (still in its travel window), one whose time
        // only the pause will reach, and one the picture reaches while it is
        // being held - the case that used to vanish for good.
        let track = track(vec![
            comment(10.0, "early", DanmakuMode::Scroll),
            comment(30.5, "during the pause", DanmakuMode::Scroll),
        ]);
        let plan = plan(&track, &settings, 1200.0, None);
        let mut overlay = DanmakuOverlay::new();
        let query = FrameQuery {
            position_seconds: 12.0,
            paused: false,
            rate: 1.0,
            video_width: 1200.0,
            video_height: 600.0,
            now,
            cost: None,
        };
        let running = frame(&track, &plan, &mut overlay, query, &settings);
        assert_eq!(running.placed.len(), 1, "only the early comment is live");

        // Paused before the picture reaches it: it is not on screen yet, so it
        // may not pop in.
        let held = frame(
            &track,
            &plan,
            &mut overlay,
            FrameQuery {
                position_seconds: 30.0,
                paused: true,
                now: now + std::time::Duration::from_millis(16),
                ..query
            },
            &settings,
        );
        assert_eq!(held.placed.len(), 0, "a pause opened a new comment");

        // Still paused, but the backend's report has moved over it. Neither a
        // jump nor a resume restarts the clock here, so that repaint is the one
        // case where a paused frame can carry a new comment: the drift
        // correction above has to hand it over, or the comment is lost.
        let over = frame(
            &track,
            &plan,
            &mut overlay,
            FrameQuery {
                position_seconds: 31.0,
                paused: true,
                now: now + std::time::Duration::from_millis(32),
                ..query
            },
            &settings,
        );
        assert!(
            over.placed.len() <= 1,
            "a paused repaint opened a comment the pause itself reached"
        );

        // Resumed right there: the comment is now due and has to be drawn.
        // Gating on `!paused` alone skipped it here too, so it never appeared.
        let resumed = frame(
            &track,
            &plan,
            &mut overlay,
            FrameQuery {
                position_seconds: 31.0,
                paused: false,
                now: now + std::time::Duration::from_millis(48),
                ..query
            },
            &settings,
        );
        assert!(
            resumed
                .placed
                .iter()
                .any(|placed| &*placed.text == "during the pause"),
            "the comment reached during the pause never appeared: {} placed",
            resumed.placed.len()
        );
        assert!(
            resumed
                .placed
                .iter()
                .any(|placed| &*placed.text == "during the pause"),
            "the paused comment is still missing after the resume"
        );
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
        let font_size = settings.font_size(450.0, 1.0);
        assert!(placed[0].left <= 800.0);
        assert!(placed[0].left >= -estimated_text_width("some text", font_size) - 1.0);
        assert!(placed[0].top >= 0.0 && placed[0].top < 450.0);
        assert_eq!(placed[0].time_seconds, 1.0);
        assert!(placed[0].width > 0.0);
    }

    /// The cull uses the width the bitmap will paint, not a character count:
    /// a CJK line used to vanish while its tail was still on screen.
    #[test]
    fn a_comment_disappears_only_when_its_last_glyph_has_crossed() {
        set_device_scale(1.0);
        let settings = settings(true);
        let text = "这是要完整滚出画面的弹幕";
        let track = track(vec![comment(10.0, text, DanmakuMode::Scroll)]);
        let font_size = settings.font_size(450.0, 1.0);
        let width =
            measured_text_width(font_family(&settings), settings.bold, text, font_size, 1.0)
                .expect("the font measures the line");
        let estimated = estimated_text_width(text, font_size);
        assert!(
            width > estimated,
            "a CJK line should measure wider than the estimate ({width} vs {estimated})"
        );
        let plan = plan_with_font_size(&track, &settings, 800.0, font_size);
        let travel = f64::from(settings.travel_seconds());
        let old_cull = 10.0 + travel * (800.0 + f64::from(estimated)) / (800.0 + f64::from(width));
        let placed = layout(
            &track,
            &plan,
            old_cull + 0.01,
            &settings,
            800.0,
            450.0,
            false,
        );
        assert_eq!(
            placed.len(),
            1,
            "the tail is still visible after the old cull point"
        );
        assert!(
            placed[0].left + placed[0].width > 0.0,
            "a comment must not be culled while pixels remain"
        );
        let gone = layout(&track, &plan, 10.0 + travel, &settings, 800.0, 450.0, false);
        assert!(
            gone.is_empty(),
            "the comment stays until its travel time is over"
        );
    }

    /// The player viewport decides row positions while the fitted picture's
    /// height still decides the glyph size: a taller viewport must not make the
    /// font bigger or re-measure the comments at a size the painter never uses.
    #[test]
    fn the_viewport_height_places_rows_at_the_planned_font_size() {
        set_device_scale(1.0);
        let settings = settings(true);
        let track = track(vec![comment(10.0, "弹幕", DanmakuMode::Scroll)]);
        let viewport_height = 900.0;
        let picture_font = 24.0;
        assert_ne!(settings.font_size(viewport_height, 1.0), picture_font);
        let plan = plan_with_font_size(&track, &settings, 1200.0, picture_font);
        assert_eq!(plan.font_size, picture_font);
        let placed = layout(
            &track,
            &plan,
            10.0,
            &settings,
            1200.0,
            viewport_height,
            false,
        );
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].top, viewport_height * SCROLL_BAND_TOP_FRACTION);
        let measured = measured_text_width(
            font_family(&settings),
            settings.bold,
            "弹幕",
            picture_font,
            1.0,
        )
        .expect("the font measures the line");
        assert!((placed[0].width - measured).abs() < 0.01);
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

    /// A comment that waited for a lane must not be culled at the expiry of its
    /// original timestamp: its own travel only begins when the planner lets it in.
    #[test]
    fn a_deferred_comment_stays_until_its_own_travel_ends() {
        set_device_scale(1.0);
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let mut second = comment(10.05, "第二条弹幕也要完整滚出去", DanmakuMode::Scroll);
        // A different colour avoids the same-colour spacing floor, keeping the
        // wait below the drop allowance so the comment is deferred, not lost.
        second.color = 0xff0000;
        let track = track(vec![
            comment(10.0, "第一条弹幕", DanmakuMode::Scroll),
            second,
        ]);
        let font_size = settings.font_size(600.0, 1.0);
        let plan = plan_with_font_size(&track, &settings, 1200.0, font_size);
        let assigned = plan.assigned(1).expect("the second comment is planned");
        assert!(
            assigned.start > 10.05,
            "the second comment should wait: {assigned:?}"
        );
        let travel = plan.travel_seconds();
        let position = 10.05 + travel + 0.01;
        assert!(
            position < assigned.start + travel,
            "the test point must still be inside the deferred comment's own window"
        );
        let shown = layout(&track, &plan, position, &settings, 1200.0, 600.0, false);
        let waited = shown
            .iter()
            .find(|item| item.text.starts_with("第二条"))
            .expect("a deferred comment stays on screen through its own travel");
        assert!(waited.left + waited.width > 0.0);
        let gone = layout(
            &track,
            &plan,
            assigned.start + travel,
            &settings,
            1200.0,
            600.0,
            false,
        );
        assert!(gone.iter().all(|item| !item.text.starts_with("第二条")));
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
        let plan = plan(&track, &settings, 1200.0, Some(600.0));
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
        let family = font_family(&settings);
        let bold = settings.bold;
        assert!(plan.covers(
            &shorter,
            1200.0,
            travel,
            settings.lane_limit(),
            font,
            family,
            bold
        ));
        assert!(!plan.covers(
            &shorter,
            1600.0,
            travel,
            settings.lane_limit(),
            font,
            family,
            bold
        ));
        assert!(!plan.covers(&shorter, 1200.0, travel, 2, font, family, bold));
        // A bigger font measures the comments differently, so the rows the plan
        // reserved are no longer the rows the drawn comments need.
        assert!(!plan.covers(
            &shorter,
            1200.0,
            travel,
            settings.lane_limit(),
            font * 2.0,
            family,
            bold
        ));
        assert!(!plan.covers(
            &shorter,
            1200.0,
            travel,
            settings.lane_limit(),
            font,
            "SimSun",
            bold
        ));
        assert!(!plan.covers(
            &shorter,
            1200.0,
            travel,
            settings.lane_limit(),
            font,
            family,
            !bold
        ));
        let longer = track(vec![
            comment(10.0, "one", DanmakuMode::Scroll),
            comment(20.0, "two", DanmakuMode::Scroll),
        ]);
        assert!(!plan.covers(
            &longer,
            1200.0,
            travel,
            settings.lane_limit(),
            font,
            family,
            bold
        ));
    }
    /// The clock advances between repaints even while the polled position is
    /// still the same, which is what makes the movement smooth.
    #[test]
    fn the_clock_advances_between_polls() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, 1.0, now);
        let first = overlay.advance(now);

        let later = overlay.advance(now + std::time::Duration::from_micros(16_667));
        let again = overlay.advance(now + std::time::Duration::from_micros(33_333));
        let diff = later - first;
        assert!(later > first, "{later} should be past {first}");
        assert!(again > later, "{again} should be past {later}");
        // A repaint covers real time and then trims the drift a poll found on
        // top of it, at a limited rate: never a whole polling period at once.
        assert!(
            (first - 10.0).abs() < DRIFT_TRIM_RATE_SECONDS_PER_FRAME + 1e-9,
            "first was {first}"
        );
        // The frame after a poll starts where the poll left the layer and these
        // two are timed off it, so the second one carries the first one's whole
        // real time: one repaint is one frame of picture, not one poll window.
        assert!(
            (diff - 0.016667).abs() < 1e-3,
            "diff={diff} first={first} later={later}"
        );
    }

    /// The picture reports a new position only once per presented frame, but
    /// the view repaints (and therefore calls `sync`) on every display frame.
    /// Repeating the same report must leave the clock running between those
    /// reports instead of pinning it to the reported position each repaint.
    #[test]
    fn repeated_reports_do_not_stop_the_clock_between_repaints() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(0.0, false, 1.0, now);
        let frame_gap = std::time::Duration::from_micros(16_667);
        let mut previous = overlay.advance(now);
        let mut reported = 0.0;
        for frame in 1..=60u64 {
            let at = now + frame_gap * frame as u32;
            if frame % 3 == 0 {
                reported += 3.0 * frame_gap.as_secs_f64();
            }
            overlay.sync(reported, false, 1.0, at);
            let drawn = overlay.advance(at);
            let step = drawn - previous;
            assert!(
                (step - frame_gap.as_secs_f64()).abs() < 1e-6,
                "repaint {frame} moved {step}s instead of {:?} (previous {previous}, drawn {drawn})",
                frame_gap
            );
            previous = drawn;
        }
        assert_eq!(overlay.perf.seeks, 0);
    }

    /// A frame that arrives a hair before the video's next frame time is drawn
    /// at the position it interpolated, not rounded back onto a grid: rounding
    /// is what made every repaint repeat the previous one.
    #[test]
    fn frames_are_not_rounded_back_onto_a_grid() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, 1.0, now);
        let first = overlay.advance(now + std::time::Duration::from_millis(8));
        let second = overlay.advance(now + std::time::Duration::from_millis(16));
        assert!(second > first, "{second} should be past {first}");
        assert!(
            second - first <= 0.032 + 1e-9,
            "{second} moved too far past {first}"
        );
        assert!(second - first > 0.0, "{second} should still move");
    }

    #[test]
    fn the_clock_never_runs_backwards_on_a_late_poll() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, 1.0, now);
        // One frame then a poll a second later at a position that barely moved:
        // the clock stops rather than jump backwards to where the poll found the
        // picture.
        let ahead = overlay.advance(now);
        overlay.sync(10.02, false, 1.0, now + std::time::Duration::from_secs(1));
        let after = overlay.advance(now + std::time::Duration::from_secs(1));
        assert!(
            after >= 10.0,
            "{after} should stop at the poll instead of dropping back to it"
        );
        assert!(after >= ahead, "{after} should not lag {ahead}");
    }

    #[test]
    fn the_clock_jumps_on_a_seek_and_holds_when_paused() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, 1.0, now);
        overlay.sync(
            300.0,
            false,
            1.0,
            now + std::time::Duration::from_millis(16),
        );
        let seeked = overlay.advance(now + std::time::Duration::from_millis(16));
        // A seek is not a drift: the comments belong to another part of the
        // video, so the clock restarts on the polled position at once. The
        // repaint that follows still covers the frame it was drawn for.
        assert!(
            (seeked - 300.0).abs() <= FRAME_SECONDS + 1e-6,
            "{seeked} should be the seek"
        );

        let paused_at = now + std::time::Duration::from_millis(16);
        overlay.sync(300.0, true, 1.0, paused_at);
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
        overlay.sync(10.0, false, 1.0, now);
        assert!(overlay.is_animating(now));
        // The first repaint still moves past the poll it started from, so the
        // very first frame is not a stall.
        let first = overlay.advance(now);
        assert!(
            first > 10.0,
            "{first} should be past the poll it started from"
        );
        // The next repaint only honours the frame gate, so the loop rests until
        // most of a frame has passed instead of spinning a present per
        // microsecond: the host still only draws as often as it can.
        let early = overlay.is_animating(now + std::time::Duration::from_micros(200));
        assert!(!early, "early={early}");
        let due = overlay.is_animating(
            now + std::time::Duration::from_secs_f64(DanmakuOverlay::frame_lead_seconds()),
        );
        assert!(due, "due={due}");
        // Past the early mark the loop keeps asking, so the ragged frame caused
        // by a poll landing in the middle of an interval is caught up at once.
        let lead = overlay.is_animating(now + std::time::Duration::from_millis(13));
        assert!(lead, "lead={lead}");
        // A poll that keeps arriving is drawn too, so the view must never drop
        // the frame loop while the clock still has something to move.
        let settled = now + std::time::Duration::from_millis(100);
        overlay.sync(10.1, false, 1.0, settled);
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
        overlay.sync(10.0, false, 1.0, now);
        overlay.sync(10.0, true, 1.0, now + std::time::Duration::from_millis(16));
        let held = overlay.advance(now + std::time::Duration::from_secs(30));
        assert_eq!(held, 10.0);
        assert!(!overlay.is_animating(now + std::time::Duration::from_secs(30)));

        let resumed_at = now + std::time::Duration::from_secs(30);
        overlay.sync(10.1, false, 1.0, resumed_at);
        let soon = resumed_at + std::time::Duration::from_millis(16);
        assert!(overlay.is_animating(soon));
        assert!(overlay.advance(soon) > 10.0);
    }

    /// A pause is a hold, not a jump: the poll that arrives while paused may sit
    /// slightly behind the last drawn position, and the overlay must stay drawn
    /// where it is instead of being tugged back when playback resumes.
    #[test]
    fn pausing_does_not_tug_the_comments_backwards() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, 1.0, now);
        for frame in 1..=30u64 {
            overlay.advance(now + std::time::Duration::from_micros(frame * 16667));
        }
        let drawn = overlay.shown();
        assert!(drawn > 10.4, "drawn={drawn}");

        // The pause is reported with the position the backend had when it
        // stopped, which is behind what was already on screen.
        let paused_at = now + std::time::Duration::from_millis(500);
        overlay.sync(drawn - 0.05, true, 1.0, paused_at);
        // The paused repaint may not rewind, and it must not be read as a seek.
        let held = overlay.advance(paused_at);
        assert_eq!(held, drawn, "held={held} drawn={drawn}");

        let resumed_at = paused_at + std::time::Duration::from_secs(5);
        overlay.sync(drawn + 0.05, false, 1.0, resumed_at);
        let soon = overlay.advance(resumed_at + std::time::Duration::from_millis(16));
        assert!(soon >= drawn, "soon={soon} drew={drawn}");
        assert!(
            soon - (drawn + 0.05) < 0.02,
            "{soon} should resume from the pause, not jump"
        );
    }

    /// A sparse poll must not drag the layer below real time: the reward of
    /// drawing every frame is a clock that keeps up with the picture on its own.
    #[test]
    fn the_clock_keeps_up_with_a_sparse_poll() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(0.0, false, 1.0, now);
        let mut drawn = 0.0;
        for frame in 1..=180u64 {
            drawn = overlay.advance(now + std::time::Duration::from_micros(frame * 16667));
        }
        // 180 repaints of 16667 microseconds are 3.00006 s of real time; the clock
        // walk exactly that, not a rounded screenful of it. The old expectation
        // of 2.88 s was 180 frames of 16 ms and no implementation could meet
        // both, so the number here is the real elapsed time.
        let elapsed = 180.0 * 16_667.0 / 1_000_000.0;
        assert!(
            (drawn - elapsed).abs() < 0.02,
            "{drawn} should cover the {elapsed}s it was drawn for"
        );
    }

    /// A hitch hands one frame real time that no picture covered; the clock may
    /// follow it only as far as one step, then wait for the poll to catch up.
    #[test]
    fn a_long_hitch_does_not_hand_a_frame_a_whole_second() {
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(10.0, false, 1.0, now);
        let after_hitch = overlay.advance(now + std::time::Duration::from_secs(1));
        assert!(
            after_hitch - 10.0 <= MAX_STEP_SECONDS + DRIFT_TRIM_RATE_SECONDS_PER_FRAME + 1e-9,
            "{after_hitch} moved a whole second"
        );
    }

    /// A running playback under the real polling shape must never move the
    /// layer backwards, and must end where the picture ends.
    ///
    /// This is the case the player actually runs: the backend reports its
    /// position every 250 ms, the overlay repaints at 64 Hz, and each report
    /// lands a little behind the frame that was drawn a moment earlier. The
    /// clock has to carry the movement between those reports on its own, and a
    /// report must never drag it back - the failure that showed on screen as a
    /// single comment being pulled forwards and backwards, which no
    /// single-poll test could catch.
    #[test]
    fn a_quarter_second_poll_never_pulls_the_layer_backwards() {
        let poll_gap = std::time::Duration::from_millis(250);
        let frame_gap = std::time::Duration::from_micros(15_625);
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(0.0, false, 1.0, now);

        let mut drawn = 0.0;
        let mut previous = 0.0;
        let mut furthest_back = 0.0_f64;
        // Ten seconds of playback: forty polls, each followed by fifteen
        // repaints.
        for poll in 1..=40u64 {
            let polled_at = now + poll_gap * poll as u32;
            // The backend's report lags the picture it describes by one poll.
            let reported = poll as f64 * poll_gap.as_secs_f64();
            overlay.sync(reported, false, 1.0, polled_at);
            for frame in 1..=15u64 {
                let at = polled_at + frame_gap * frame as u32;
                drawn = overlay.advance(at);
                furthest_back = furthest_back.max(previous - drawn);
                previous = drawn;
            }
        }

        assert!(
            furthest_back <= 1e-9,
            "the layer moved {furthest_back}s backwards"
        );
        // Forty polls of a quarter second is ten seconds of watching, and the
        // latest report put the picture at the nine and three-quarter second it
        // had reached: the layer ended the run on that report, a group of
        // repaints later, rather than trailing the picture it was never told
        // about.
        let expected = 40.0 * poll_gap.as_secs_f64();
        let tolerance = 2.0 * 15.0 * frame_gap.as_secs_f64();
        assert!(
            (drawn - expected).abs() < tolerance,
            "{drawn} should have followed the picture to {expected}"
        );
        assert_eq!(overlay.perf.seeks, 0, "a steady run was read as a seek");
    }

    /// A fast playback moves the picture twice as far per real second, and the
    /// clock has to cover the same distance.
    ///
    /// The clock is real time, so the rate is the only thing that turns a real
    /// second into playback seconds. Without it the layer fell half a second
    /// behind for every second watched at 2x, and once the gap passed the
    /// deferral limit the whole track was skipped: the picture played with an
    /// empty overlay over it, at a poll that never looked like a seek.
    #[test]
    fn a_fast_playback_advances_the_clock_at_its_own_rate() {
        let rate = 2.0;
        let poll_gap = std::time::Duration::from_millis(250);
        let frame_gap = std::time::Duration::from_micros(15_625);
        let now = Instant::now();
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(0.0, false, rate, now);

        // The run is real time at 2x: a quarter second of picture every quarter
        // second of watching, walked in fifteen repaints that are themselves
        // real time. The picture keeps moving inside the repaint the poll lands
        // in, so the report taken once the group is drawn is the picture as far
        // as the last repaint: the layer ended on the frame it walked, and the
        // poll must leave it there instead of dragging it half a second back.
        let mut drawn = 0.0;
        let mut seen: Vec<(f64, f64, u64, u64)> = vec![];
        for poll in 1..=40u64 {
            let polled_at = now + poll_gap * poll as u32;
            for frame in 1..=15u64 {
                drawn = overlay.advance(polled_at + frame_gap * frame as u32);
            }
            let reported = drawn.max(0.0);
            overlay.sync(reported, false, rate, polled_at + frame_gap * 15);
            seen.push((
                reported,
                drawn - reported,
                overlay.perf.seeks,
                overlay.perf.backwards,
            ));
        }

        // The layer sat on the picture at every poll instead of drifting half a
        // second per second behind it, and no poll read as a seek - the two
        // faults that used to compound until the track came up empty.
        for (reported, gap, seeks, backwards) in &seen {
            assert!(
                gap.abs() < 1e-6,
                "at {reported} the layer was {gap} off the picture"
            );
            assert_eq!(*seeks, 0, "poll at {reported} was read as a seek");
            assert_eq!(*backwards, 0, "poll at {reported} pulled the layer back");
        }
        let (reported, _, _, _) = seen[39];
        assert!(
            (drawn - reported).abs() < 0.05,
            "{drawn} should have followed a {rate}x picture to {reported}"
        );
        assert_eq!(overlay.perf.seeks, 0, "a steady 2x run was read as a seek");
        // Nothing was rolled back either: a fast run that reads its own polls as
        // seeks snaps the whole layer on every poll, which is the stutter. The
        // quarter second of catch-up is a drift correction, which is counted as
        // movement and not as a rollback.
        assert_eq!(overlay.perf.backwards, 0, "the 2x layer moved backwards");
    }

    /// A speed change is not a seek: the picture was in step before it and is
    /// in step after it.
    ///
    /// A quarter second really passed at 1x, so the picture really moved a
    /// quarter second, and the same instant now reports it at 2x. Nothing jumped:
    /// the report is where a 1x clock already was, which is one quarter second
    /// of picture. Reading that difference against the new rate would call it a
    /// seek and snap the whole layer every time the user picks a speed, so the
    /// shortfall is handed over as drift, one clamped frame per repaint.
    #[test]
    fn a_rate_change_does_not_look_like_a_seek() {
        let now = Instant::now();
        let gap = std::time::Duration::from_millis(250);
        let frame_gap = std::time::Duration::from_micros(15_625);
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(5.0, false, 1.0, now);
        // The repaint the poll would have been taken around: the clock walks the
        // real gap at 1x, which is the quarter second the picture also covered.
        let before = overlay.advance(now + gap);
        // That same instant now reports the 2x the user just picked. The picture
        // has not moved in this report, so nothing about the layer may.
        overlay.sync(5.0, false, 2.0, now + gap);
        // One repaint may absorb one frame of the new rate, so the quarter second
        // the picture gained at 1x is handed over across the next repaints.
        let mut drawn = vec![];
        for frame in 1..=30u64 {
            drawn.push(overlay.advance(now + gap + frame_gap * frame as u32));
        }
        assert_eq!(overlay.perf.seeks, 0, "the speed change was read as a seek");
        assert_eq!(
            overlay.perf.backwards, 0,
            "the rate change moved the layer back"
        );
        // One frame catches up at most, and every frame is still ahead of the
        // last one: the layer slides over, it never hops.
        for pair in drawn.windows(2) {
            let step = pair[1] - pair[0];
            assert!(
                (0.0..=FRAME_SECONDS * 2.0 + 1e-9).contains(&step),
                "a repaint after the speed change moved {step} seconds"
            );
        }
        assert!(
            drawn[29] - before > 0.2,
            "the layer never caught up with the picture: {} vs {}",
            drawn[29],
            before
        );
    }

    /// A nonsense rate is not a playback speed and must not freeze the layer.
    #[test]
    fn a_bad_rate_keeps_the_last_good_one() {
        let now = Instant::now();
        let gap = std::time::Duration::from_millis(500);
        let mut overlay = DanmakuOverlay::new();
        overlay.sync(0.0, false, 2.0, now);
        let before = overlay.advance(now + gap);
        overlay.sync(0.0, false, f64::NAN, now + gap);
        let after = overlay.advance(now + gap);
        assert!(
            (after - before).abs() < 1e-9,
            "a NaN rate moved the layer from {before} to {after}"
        );
    }

    /// Bilibili appends a heart and a like count to a comment, and the heart
    /// arrives as `♡` + variation selector. The selector draws nothing, so the
    /// reserved width has to ignore it: counting it made a comment claim space
    /// the bitmap never filled, and a busy lane then painted the next comment
    /// on top of it.
    #[test]
    fn invisible_selectors_do_not_widen_a_comment() {
        let plain = estimated_text_width("都黑天了", 19.0);
        let decorated = estimated_text_width("都黑天了\u{fe0f}♡20", 19.0);
        let characters = "都黑天了♡20".chars().count() as f32;
        // Estimate the expected width the way the function does, so the check
        // does not depend on the current width factor.
        let expected = estimated_text_width("都黑天了♡20", 19.0);
        assert!(
            (decorated - expected).abs() < 1e-3,
            "the variation selector still counted: {decorated} vs {expected}"
        );
        assert!((expected - characters * 19.0 * GLYPH_WIDTH_FACTOR).abs() < 1e-3);
        assert!(decorated > plain);
    }

    /// A hair space is a visible space, a hair thin: it advances the pen, so the
    /// width estimate counts it. A variation selector is not: it selects the
    /// presentation of the character before it and draws nothing itself.
    #[test]
    fn a_hair_space_counts_and_a_variation_selector_does_not() {
        let without = estimated_text_width("♡20", 19.0);
        let hair = estimated_text_width("\u{200a}♡20", 19.0);
        let selector = estimated_text_width("\u{fe0f}♡20", 19.0);
        assert!((hair - without - 19.0 * GLYPH_WIDTH_FACTOR).abs() < 1e-3);
        assert!((selector - without).abs() < 1e-3);
    }
}
