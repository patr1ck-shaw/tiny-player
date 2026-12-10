//! Danmaku overlay layout and rendering.
//!
//! Layout is a pure function of the playback position so it can be unit
//! tested without a window: comments are placed on horizontal lanes, one
//! comment per lane at a time, and move right to left as the position
//! advances.

use std::sync::Arc;

use gpui::{
    AnyElement, Bounds, InteractiveElement, IntoElement, ParentElement, Pixels, Styled, TextShadow,
    div, point, px, relative, rgba,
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

/// How many lanes fit in the scrolling band of a video of this height.
pub(crate) fn lane_count(video_height: f32, font_size: f32) -> usize {
    lane_count_within(video_height, font_size, 0.0, 0.0)
}

/// Lanes that fit between `top` and `video_height - bottom` pixels.
pub(crate) fn lane_count_within(
    video_height: f32,
    font_size: f32,
    top: f32,
    bottom: f32,
) -> usize {
    let usable = video_height - top - bottom;
    let height = lane_height(font_size);
    if usable.is_finite() && usable >= height && height > 0.0 {
        return ((usable / height).floor() as usize).clamp(1, 24);
    }
    // Too short for even one row: still reserve a single lane so a tiny embed
    // window keeps showing comments instead of losing them.
    1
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
    let top_band_lanes = if has_fixed_top {
        lane_count_within(video_height, font_size, 0.0, video_height - band_top)
    } else {
        lane_count_within(video_height, font_size, 0.0, 0.0)
    }
        .min(settings.lane_limit());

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
        if elapsed < 0.0 {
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
                // Fixed comments hug the very top of the picture; they are not
                // pushed down to the scrolling band, which is what used to leave
                // the first rows of the frame empty. They also leave once their
                // fixed window is over instead of lingering for a full travel.
                if elapsed >= FIXED_VISIBLE_SECONDS {
                    continue;
                }
                let top = height * fixed_top as f32;
                if fixed_top + 1 < top_band_lanes {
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
                // Same fixed window as the top band: a bottom comment lives for
                // a few seconds and then frees its row for the next one.
                if elapsed >= FIXED_VISIBLE_SECONDS {
                    continue;
                }
                let top = video_height - bottom_margin - height * (fixed_bottom + 1) as f32;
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
    // A single text run per comment: the dark ring is a shadow on that same run
    // instead of a second, offset text layer, so a busy frame shapes and lays
    // out half as much text as before. `children` also appends the rows in place
    // rather than reallocating the container once per comment.
    overlay = overlay.children(placed.iter().map(|item| {
        let color = item.color & 0xffffff;
        let text_color = rgba((color << 8) | u32::from(alpha));
        div()
            .absolute()
            .left(px(item.left))
            .top(px(item.top))
            .text_size(px(font_size))
            .line_height(relative(1.0))
            // One text run per comment: the dark ring is faked by a cheap
            // shadow on the same run instead of a second, offset text run, so a
            // busy frame lays out and shapes half as much text.
            .text_shadow(TextShadow {
                offset: point(px(outline), px(outline)),
                blur_radius: px(0.0),
                color: rgba(u32::from(alpha) << 24),
            })
            .text_color(text_color)
            .child(item.text.to_string())
    }));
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
        let placed = layout(&[&stale, &scroll], 10.0 + 30.0, &settings, 1920.0, 1080.0);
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
        let second = comment(10.01, "bbbb", DanmakuMode::Scroll);
        // The lane is busy, so the second comment is delayed onto the same lane
        // and trails the first one instead of overlapping it.
        let placed = layout(&[&first, &second], 10.05, &settings, 1200.0, 600.0);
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
    fn comments_older_than_the_window_scroll_off_the_left_edge() {
        let settings = settings(true);
        let stale = comment(10.0, "old", DanmakuMode::Scroll);
        let placed = layout(
            &[&stale],
            10.0 + f64::from(settings.travel_seconds()) + 2.0,
            &settings,
            800.0,
            450.0,
        );
        // A past-due comment is still placed (lanes stay busy), but its left
        // edge is already past the left of the frame, so nothing is drawn.
        assert_eq!(placed.len(), 1);
        assert!(placed[0].left < 0.0);
    }
}
