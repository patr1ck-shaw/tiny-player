//! Temporary tracing for the danmaku overlay.
//!
//! The overlay is a canvas that paints into the scene, so a run that draws
//! nothing looks exactly like a run that masks every comment out: both leave an
//! empty picture and no message on screen. These counters are how the paint path
//! is told apart from the layout path while the overlay is being debugged.
//!
//! Every counter is a plain atomic and every hook is called once per repaint or
//! once per comment that failed, so the cost is a handful of relaxed increments.

use super::{DanmakuSettings, DanmakuTrack, overlay::DanmakuPlan};
use std::sync::atomic::{AtomicU64, Ordering};

static FRAMES: AtomicU64 = AtomicU64::new(0);
static EMPTY_ELEMENT: AtomicU64 = AtomicU64::new(0);
static PREPARED_EMPTY: AtomicU64 = AtomicU64::new(0);
static SURFACES_OK: AtomicU64 = AtomicU64::new(0);
static SURFACES_FAILED: AtomicU64 = AtomicU64::new(0);
static PAINTS_OK: AtomicU64 = AtomicU64::new(0);
static PAINTS_FAILED: AtomicU64 = AtomicU64::new(0);

static SURFACE_NONE: AtomicU64 = AtomicU64::new(0);
static GLYPH_NONE: AtomicU64 = AtomicU64::new(0);
static FONT_MISS: AtomicU64 = AtomicU64::new(0);
static MASKS_EMPTY: AtomicU64 = AtomicU64::new(0);

static LAYOUT_IDLE: AtomicU64 = AtomicU64::new(0);
static PLAN_IDLE: AtomicU64 = AtomicU64::new(0);
static GEOMETRY_IDLE: AtomicU64 = AtomicU64::new(0);

/// What the page measured for the video rectangle, once per frame.
///
/// The overlay draws into the fitted video bounds and nowhere else, so a null
/// viewport, a null source size or a fit that collapsed puts every comment
/// outside the picture without a single other symptom.
pub(crate) fn geometry(viewport: Option<(f32, f32)>, source: Option<(u32, u32)>) {
    if viewport.is_some_and(|(w, h)| w > 0.0 && h > 0.0)
        && source.is_some_and(|(w, h)| w > 0 && h > 0)
    {
        GEOMETRY_IDLE.store(0, Ordering::Relaxed);
        return;
    }
    let n = GEOMETRY_IDLE.fetch_add(1, Ordering::Relaxed);
    if n.is_multiple_of(60) {
        tracing::warn!(
            target: "tiny_player::danmaku",
            viewport_width = viewport.map(|(w, _)| w),
            viewport_height = viewport.map(|(_, h)| h),
            source_width = source.map(|(w, _)| w),
            source_height = source.map(|(_, h)| h),
            "danmaku has no video rectangle to draw into"
        );
    }
}

/// A lane plan was rebuilt for the loaded track.
///
/// Logged because a plan sized from the wrong height hands out no row at all,
/// and then every comment is dropped before anything is measured: the layer is
/// empty while the track is full, with nothing else to show for it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_built(
    comments: usize,
    rows: usize,
    video_width: f32,
    video_height: f32,
    travel: f64,
    lanes: usize,
    font_size: f32,
) {
    if rows > 0 {
        PLAN_IDLE.store(0, Ordering::Relaxed);
        return;
    }
    if comments == 0 {
        return;
    }
    let n = PLAN_IDLE.fetch_add(1, Ordering::Relaxed);
    if n.is_multiple_of(60) {
        tracing::warn!(
            target: "tiny_player::danmaku",
            comments,
            video_width,
            video_height,
            travel,
            lanes,
            font_size,
            "danmaku lane plan has no row"
        );
    }
}

/// One repaint told the overlay to lay out where the loaded track stands.
///
/// Recorded once per change of shape, not once per frame: a dense track over a
/// long video would otherwise write a line per repaint, and the only thing worth
/// reading is the moment the answer changed.
/// A built surface whose sampled pixels were all transparent.
pub(crate) fn surface_none() {
    SURFACE_NONE.fetch_add(1, Ordering::Relaxed);
}

/// The configured family has no face at all.
pub(crate) fn font_miss(family: &str) {
    FONT_MISS.fetch_add(1, Ordering::Relaxed);
    if FONT_MISS.load(Ordering::Relaxed) == 1 {
        tracing::warn!(
            target: "tiny_player::danmaku",
            family,
            "no font face for the danmaku family"
        );
    }
}

/// A glyph mask that came back empty or wholly zero after rasterising.
pub(crate) fn glyph_none() {
    GLYPH_NONE.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn mask_empty() {
    MASKS_EMPTY.fetch_add(1, Ordering::Relaxed);
}

/// One repaint asked for the overlay element: `placed` comments were prepared,
/// and whether the overlay was visible at all.
pub(crate) fn frame(placed: usize, visible: bool) {
    let n = FRAMES.fetch_add(1, Ordering::Relaxed);
    if !visible || placed == 0 {
        EMPTY_ELEMENT.fetch_add(1, Ordering::Relaxed);
    }
    if n.is_multiple_of(60) {
        report();
    }
}

/// The paint closure ran but found nothing prepared.
pub(crate) fn prepared_empty_guard<T>(prepared: &[T]) {
    if prepared.is_empty() {
        PREPARED_EMPTY.fetch_add(1, Ordering::Relaxed);
    }
}

/// One comment's bitmap was found or built.
pub(crate) fn surface_ok() {
    SURFACES_OK.fetch_add(1, Ordering::Relaxed);
}

/// One comment's bitmap failed to build, and the comment was skipped.
pub(crate) fn surface_failed(text: &str, font_px: f32, outline_px: f32, device_scale: f32) {
    let n = SURFACES_FAILED.fetch_add(1, Ordering::Relaxed);
    if n < 4096 {
        tracing::warn!(
            target: "tiny_player::danmaku",
            text,
            font_px,
            outline_px,
            device_scale,
            "comment bitmap could not be rasterised"
        );
    }
}

/// One blit into the scene was accepted or rejected.
pub(crate) fn paint_ok() {
    PAINTS_OK.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn paint_failed() {
    let n = PAINTS_FAILED.fetch_add(1, Ordering::Relaxed);
    if n < 4096 {
        tracing::warn!(target: "tiny_player::danmaku", "scene rejected a danmaku blit");
    }
}

/// Write the counters once, so a run that drew nothing says where it stopped.
fn report() {
    tracing::info!(
        target: "tiny_player::danmaku",
        frames = FRAMES.load(Ordering::Relaxed),
        empty_element = EMPTY_ELEMENT.load(Ordering::Relaxed),
        prepared_empty = PREPARED_EMPTY.load(Ordering::Relaxed),
        surfaces_ok = SURFACES_OK.load(Ordering::Relaxed),
        surfaces_failed = SURFACES_FAILED.load(Ordering::Relaxed),
        paints_ok = PAINTS_OK.load(Ordering::Relaxed),
        paints_failed = PAINTS_FAILED.load(Ordering::Relaxed),
        surface_none = SURFACE_NONE.load(Ordering::Relaxed),
        glyph_none = GLYPH_NONE.load(Ordering::Relaxed),
        font_miss = FONT_MISS.load(Ordering::Relaxed),
        mask_empty = MASKS_EMPTY.load(Ordering::Relaxed),
        layout_idle = LAYOUT_IDLE.load(Ordering::Relaxed),
        plan_idle = PLAN_IDLE.load(Ordering::Relaxed),
        geometry_idle = GEOMETRY_IDLE.load(Ordering::Relaxed),
        "danmaku overlay counters"
    );
}

/// Why this repaint put nothing on screen, or `None` when it did.
///
/// The chain from "the service handed back comments" to "a glyph lands in the
/// picture" used to fail silently, so a loaded track with an empty layer looked
/// exactly like a track that never loaded. This names the first gate that
/// stopped the comments, in the order the repaint actually applies them.
pub(crate) fn empty_reason(
    track: &DanmakuTrack,
    plan: &DanmakuPlan,
    placed: usize,
    position: f64,
    settings: &DanmakuSettings,
) -> Option<String> {
    if !settings.overlay_visible() {
        return Some("overlay hidden".to_string());
    }
    if track.comments().is_empty() {
        return Some("track has no comment".to_string());
    }
    if plan.lane_rows() == 0 {
        return Some(format!(
            "lane plan reserved no row for {} comments",
            track.comments().len()
        ));
    }
    if placed > 0 {
        return None;
    }
    // The window the plan scrolls by: a comment is on screen from its moment
    // until it has crossed the picture, so nothing inside it means the plan has
    // nothing to hand out at this position rather than a paint failure.
    let travel = plan.travel_seconds();
    let window = track
        .comments()
        .iter()
        .filter(|comment| comment.is_active(position, travel))
        .count();
    if window == 0 {
        return Some(format!(
            "no comment in the {travel:.1}s window at {position:.2}s of {}",
            track.comments().len()
        ));
    }
    Some(format!(
        "layout placed nothing: {window} in window at {position:.2}s"
    ))
}
