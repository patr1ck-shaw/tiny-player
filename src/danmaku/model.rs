//! Danmaku payload model shared by the fetcher and the playback overlay.

use std::sync::Arc;

/// Scroll direction / placement of a single danmaku comment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DanmakuMode {
    /// Right to left across the video (the common case).
    #[default]
    Scroll,
    /// Fixed at the bottom of the video.
    Bottom,
    /// Fixed at the top of the video.
    Top,
}

impl DanmakuMode {
    /// dandanplay / Bilibili style `p` attribute mode field.
    pub(crate) fn from_wire(value: u8) -> Self {
        match value {
            4 => Self::Bottom,
            5 => Self::Top,
            _ => Self::Scroll,
        }
    }
}

/// A single comment positioned on the playback timeline.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DanmakuComment {
    /// Offset from the start of the video, in seconds.
    pub(crate) time_seconds: f64,
    pub(crate) text: Arc<str>,
    /// `0xRRGGBB` foreground colour.
    pub(crate) color: u32,
    pub(crate) mode: DanmakuMode,
}

impl DanmakuComment {
    /// Visible window is `[time, time + travel)`; used to cull by position.
    #[cfg(test)]
    pub(crate) fn is_active(&self, position_seconds: f64, travel_seconds: f64) -> bool {
        position_seconds >= self.time_seconds
            && position_seconds < self.time_seconds + travel_seconds
    }
}

/// One episode the danmaku service matched for the current title.
///
/// The player lists these so the user can override the automatic pick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DanmakuMatch {
    pub(crate) episode_id: i64,
    /// Human readable `anime - episode` label for the picker.
    pub(crate) title: String,
    /// Which upstream site this candidate's comments come from (`dandanplay`,
    /// `bilibili`, `tencent`, ...).
    ///
    /// A `danmu_api` install fans one title out over several sites, so a single
    /// search can return the same episode from more than one source. Without
    /// this field the picker showed one undifferentiated list and the user
    /// could not tell — or choose — which site a candidate belonged to.
    pub(crate) source: String,
}

impl DanmakuMatch {
    /// Source label for display, or the empty string when the service did not
    /// say which site the candidate came from.
    pub(crate) fn source_label(&self) -> &str {
        self.source.trim()
    }
}

/// All comments for one playback, sorted by time and ready for rendering.
#[derive(Clone, Debug, Default)]
pub(crate) struct DanmakuTrack {
    comments: Vec<DanmakuComment>,
    source_title: Option<String>,
    /// Episode id behind this track, so the picker can highlight it.
    episode_id: Option<i64>,
}

impl DanmakuTrack {
    pub(crate) fn new(mut comments: Vec<DanmakuComment>, source_title: Option<String>) -> Self {
        let served = comments.len();
        let mut blank = 0usize;
        let mut untimed = 0usize;
        comments.retain(|comment| {
            // Counted, not just dropped: the panel counts what survived, so a
            // track whose records are all empty or all undated used to read as
            // "loaded" while the layer stayed empty.
            if comment.text.trim().is_empty() {
                blank += 1;
                return false;
            }
            if !comment.time_seconds.is_finite() || comment.time_seconds < 0.0 {
                untimed += 1;
                return false;
            }
            true
        });
        if blank > 0 || untimed > 0 {
            tracing::warn!(
                target: "tiny_player::danmaku",
                served,
                kept = comments.len(),
                blank,
                untimed,
                "danmaku track dropped records that cannot be drawn"
            );
        }
        comments.sort_by(|left, right| left.time_seconds.total_cmp(&right.time_seconds));
        Self {
            comments,
            source_title,
            episode_id: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.comments.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.comments.len()
    }

    pub(crate) fn source_title(&self) -> Option<&str> {
        self.source_title.as_deref()
    }

    /// Every comment in track order, so the overlay can plan lanes once and
    /// then look them up by index on each repaint.
    pub(crate) fn comments(&self) -> &[DanmakuComment] {
        &self.comments
    }

    /// Record which episode this track came from.
    pub(crate) fn with_episode_id(mut self, episode_id: Option<i64>) -> Self {
        self.episode_id = episode_id;
        self
    }

    pub(crate) fn episode_id(&self) -> Option<i64> {
        self.episode_id
    }

    /// Comments that should be on screen for the given playback position.
    ///
    /// `travel_seconds` is how long one comment stays visible, so the window
    /// starts that much earlier than the playback position.
    #[cfg(test)]
    pub(crate) fn active(
        &self,
        position_seconds: f64,
        travel_seconds: f64,
    ) -> Vec<&DanmakuComment> {
        if !position_seconds.is_finite() || position_seconds < 0.0 {
            return Vec::new();
        }
        let start = position_seconds - travel_seconds.max(FIXED_VISIBLE_SECONDS);
        let first = self
            .comments
            .partition_point(|comment| comment.time_seconds < start);
        self.comments[first..]
            .iter()
            .take_while(|comment| comment.time_seconds <= position_seconds)
            // A fixed comment (top/bottom) is anchored at its moment, so it is
            // visible around that moment only; the travel window below is the
            // scrolling one, which is what made fixed comments linger.
            .filter(|comment| match comment.mode {
                DanmakuMode::Scroll => comment.is_active(position_seconds, travel_seconds),
                DanmakuMode::Top | DanmakuMode::Bottom => {
                    comment.is_active(position_seconds, FIXED_VISIBLE_SECONDS)
                }
            })
            .collect()
    }
}

/// How long a fixed (top/bottom) comment stays on screen.
pub(crate) const FIXED_VISIBLE_SECONDS: f64 = 4.0;

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(time_seconds: f64, text: &str) -> DanmakuComment {
        DanmakuComment {
            time_seconds,
            text: Arc::from(text),
            color: 0xffffff,
            mode: DanmakuMode::Scroll,
        }
    }

    #[test]
    fn track_sorts_and_drops_empty_comments() {
        let track = DanmakuTrack::new(
            vec![comment(5.0, "b"), comment(1.0, "  "), comment(2.0, "a")],
            None,
        );
        assert_eq!(track.len(), 2);
        assert!(!track.is_empty());
        assert_eq!(track.source_title(), None);
        assert_eq!(track.active(5.0, 8.0).len(), 2);
    }

    #[test]
    fn empty_track_reports_itself_empty() {
        let track = DanmakuTrack::new(Vec::new(), Some("某番剧 第 1 话".into()));
        assert!(track.is_empty());
        assert_eq!(track.len(), 0);
        assert_eq!(track.source_title(), Some("某番剧 第 1 话"));
    }

    #[test]
    fn active_window_uses_travel_time() {
        let track = DanmakuTrack::new(vec![comment(10.0, "a"), comment(20.0, "b")], None);
        assert!(track.active(9.0, 8.0).is_empty());
        assert_eq!(track.active(10.5, 8.0).len(), 1);
        assert!(track.active(30.0, 8.0).is_empty());
        assert_eq!(track.active(24.0, 8.0).len(), 1);
    }
}
