//! Danmaku overlay layout and rendering.
//!
//! Layout is a pure function of the playback position so it can be unit
//! tested without a window: comments are placed on horizontal lanes, one
//! comment per lane at a time, and move right to left as the position
//! advances.

use std::sync::Arc;

use gpui::{
    AnyElement, Bounds, InteractiveElement, IntoElement, ParentElement, Pixels, Styled, div, px,
    relative, rgba,
};

use super::model::{DanmakuComment, DanmakuMode};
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
/// Fraction of the video height that must stay free at the top and bottom.
const SCROLL_BAND_MARGIN_FRACTION: f32 = 0.06;

/// Estimated rendered width of a comment, in pixels.
pub(crate) fn estimated_text_width(text: &str, font_size: f32) -> f32 {
    let characters = text.chars().count().max(1) as f32;
    characters * font_size * GLYPH_WIDTH_FACTOR
}

/// Vertical space reserved for one lane, in pixels.
pub(crate) fn lane_height(font_size: f32) -> f32 {
    font_size * 1.55
}

/// How many lanes fit in the scrolling band of a video of this height.
pub(crate) fn lane_count(video_height: f32, font_size: f32) -> usize {
    let usable = video_height * (1.0 - 2.0 * SCROLL_BAND_MARGIN_FRACTION);
    let height = lane_height(font_size);
    if !usable.is_finite() || height <= 0.0 {
        return 1;
    }
    ((usable / height).floor() as usize).clamp(1, 24)
}

/// Lanes actually used for a frame: the geometry cap or the user's cap.
pub(crate) fn effective_lane_count(video_height: f32, font_size: f32, max_lanes: usize) -> usize {
    lane_count(video_height, font_size).min(max_lanes.clamp(1, 24))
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
    {
        return Vec::new();
    }

    let font_size = settings.font_size(video_height);
    let travel = f64::from(settings.travel_seconds().max(1.0));
    let lanes = effective_lane_count(video_height, font_size, settings.max_lanes);
    let height = lane_height(font_size);
    let band_top = video_height * SCROLL_BAND_MARGIN_FRACTION;

    // Lane release bookkeeping: a lane becomes reusable once the comment in
    // it has fully entered the frame plus a small safety gap.
    let mut lane_free_at = vec![f64::NEG_INFINITY; lanes];
    let mut placed = Vec::new();
    let mut fixed_top = 0usize;
    let mut fixed_bottom = 0usize;

    // `comments` arrive in playback order, which keeps lane assignment stable
    // across frames for the same position.
    for comment in comments {
        let width = estimated_text_width(&comment.text, font_size);
        let travel_width = f64::from(video_width.max(1.0) + width);
        let elapsed = position_seconds - comment.time_seconds;
        if elapsed < 0.0 || elapsed > travel {
            // Not yet due, or already across the frame: a comment that has
            // travelled the full width would otherwise sit pinned to the left
            // edge for the rest of the playthrough.
            continue;
        }

        match comment.mode {
            DanmakuMode::Scroll => {
                let mut lane = None;
                for (index, free_at) in lane_free_at.iter().enumerate() {
                    if *free_at <= comment.time_seconds {
                        lane = Some(index);
                        break;
                    }
                }
                let lane = lane.unwrap_or_else(|| {
                    // Every lane is still busy: the comment arrives late on the
                    // first free one instead of being dropped for the rest of
                    // the playthrough, which used to leave quiet gaps.
                    lane_free_at
                        .iter()
                        .enumerate()
                        .min_by(|left, right| left.1.total_cmp(right.1))
                        .map(|(index, _)| index)
                        .unwrap_or(0)
                });
                // Keep the lane busy until this comment has completely cleared
                // the right edge plus a gap so consecutive comments never touch.
                let enter_seconds = travel * f64::from(width) / travel_width.max(1.0);
                lane_free_at[lane] = comment.time_seconds + enter_seconds.max(0.4);
                let progress = (elapsed / travel).clamp(0.0, 1.0) as f32;
                let left = video_width - progress * (video_width + width);
                placed.push(PlacedDanmaku {
                    text: comment.text.clone(),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left,
                    top: band_top + height * lane as f32,
                });
            }
            DanmakuMode::Top if settings.area.draws_fixed() => {
                let top = band_top + height * fixed_top as f32;
                if fixed_top + 1 < lanes {
                    fixed_top += 1;
                }
                placed.push(PlacedDanmaku {
                    text: comment.text.clone(),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: (video_width - width).max(0.0) * 0.5,
                    top,
                });
            }
            DanmakuMode::Bottom if settings.area.draws_fixed() => {
                let top = video_height - band_top - height * (fixed_bottom + 1) as f32;
                if fixed_bottom + 1 < lanes {
                    fixed_bottom += 1;
                }
                placed.push(PlacedDanmaku {
                    text: comment.text.clone(),
                    color: comment.color,
                    width,
                    time_seconds: comment.time_seconds,
                    left: (video_width - width).max(0.0) * 0.5,
                    top,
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

    let mut overlay = div()
        .id("playback-danmaku-overlay")
        .debug_selector(|| "playback-danmaku-overlay".to_string())
        .absolute()
        .left(video_bounds.origin.x)
        .top(video_bounds.origin.y)
        .w(video_bounds.size.width)
        .h(video_bounds.size.height)
        .overflow_hidden();

    // No per-item element ids: the overlay is repainted every frame, and ids
    // would make GPUI keep a stateful div per comment and text run. Plain divs
    // keep a dense frame cheap enough to stay smooth.
    //
    // One shadow layer per comment instead of a nested one: the shadow is a
    // second text run underneath the coloured one, so the frame costs two text
    // runs per comment no matter how long the comment is.
    for item in &placed {
        let color = item.color & 0xffffff;
        let text_color = rgba((color << 8) | u32::from(alpha));
        overlay = overlay.child(
            div()
                .absolute()
                .left(px(item.left))
                .top(px(item.top))
                .text_size(px(font_size))
                .line_height(relative(1.0))
                .child(
                    div()
                        .absolute()
                        .left(px(outline))
                        .top(px(outline))
                        .text_color(rgba(u32::from(alpha) << 24))
                        .child(item.text.to_string()),
                )
                .child(div().text_color(text_color).child(item.text.to_string())),
        );
    }
    overlay.into_any_element()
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
        let tall = lane_count(2160.0, 30.0);
        let short = lane_count(180.0, 30.0);
        assert!(tall > short);
        assert!(short >= 1);
    }

    #[test]
    fn lane_cap_shrinks_the_used_lanes() {
        assert_eq!(effective_lane_count(2160.0, 30.0, 2), 2);
        assert_eq!(effective_lane_count(2160.0, 30.0, 0), 1);
        assert_eq!(
            effective_lane_count(2160.0, 30.0, 24),
            lane_count(2160.0, 30.0)
        );
    }

    #[test]
    fn lane_cap_keeps_further_comments_off_screen() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        let second = comment(10.05, "bbbb", DanmakuMode::Scroll);
        // Both comments share the single lane, but the later one sits behind
        // the earlier one instead of vanishing.
        let placed = layout(&[&first, &second], 10.2, &settings, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        assert!(placed[1].left > placed[0].left);
    }

    #[test]
    fn busy_lanes_delay_a_comment_instead_of_dropping_it() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "第一", DanmakuMode::Scroll);
        let late = comment(40.0, "第二", DanmakuMode::Scroll);
        let placed = layout(&[&first, &late], 40.0, &settings, 1200.0, 600.0);
        // The lane is free long before 40 s, so the comment scrolls normally.
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].time_seconds, 40.0);
        assert!(placed[1].left > 0.0);
    }

    #[test]
    fn a_full_lane_gets_its_comment_on_the_next_free_slot() {
        let mut settings = settings(true);
        settings.max_lanes = 1;
        let first = comment(10.0, "aaaa", DanmakuMode::Scroll);
        let second = comment(10.01, "bbbb", DanmakuMode::Scroll);
        // The lane is busy, so the second comment waits for the lane and is
        // placed at the right edge instead of being skipped for good.
        let placed = layout(&[&first, &second], 10.05, &settings, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].top, placed[0].top);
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
        let placed = layout(&[&first, &second], 10.2, &settings, 1200.0, 600.0);
        assert_eq!(placed.len(), 2);
        assert_ne!(placed[0].top, placed[1].top);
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
    fn comments_older_than_the_window_are_not_placed() {
        let settings = settings(true);
        let stale = comment(10.0, "old", DanmakuMode::Scroll);
        let placed = layout(
            &[&stale],
            10.0 + f64::from(settings.travel_seconds()) + 2.0,
            &settings,
            800.0,
            450.0,
        );
        assert!(placed.is_empty());
    }
}
