//! Temporary tracing for the danmaku overlay.
//!
//! The overlay is a canvas that paints into the scene, so a run that draws
//! nothing looks exactly like a run that masks every comment out: both leave an
//! empty picture and no message on screen. These counters are how the paint path
//! is told apart from the layout path while the overlay is being debugged.
//!
//! Every counter is a plain atomic and every hook is called once per repaint or
//! once per comment that failed, so the cost is a handful of relaxed increments.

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
    if n % 60 == 0 {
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
        "danmaku overlay counters"
    );
}

/// Print the counters now, whatever the frame count.
pub(crate) fn dump() {
    report();
}
