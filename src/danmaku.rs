//! Danmaku (bullet comment) support for the playback page.
//!
//! The overlay is fed by a `danmu_api` compatible service: [`client`] matches
//! the playing title to an episode and downloads its comments, [`model`] keeps
//! them ready for time lookup, [`overlay`] lays them out, and [`settings`]
//! persists the user preferences.

pub(crate) mod client;
pub(crate) mod model;
pub(crate) mod overlay;
pub(crate) mod settings;

pub(crate) use model::{DanmakuMatch, DanmakuTrack};
pub(crate) use settings::{
    DanmakuArea, DanmakuFontScale, DanmakuOpacity, DanmakuSettings, DanmakuSpeed,
};

use gpui::{App, Global};

use std::time::Instant;

use overlay::DrawHistory;

impl Global for DanmakuSettings {}

impl DanmakuSettings {
    pub(crate) fn get(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_default()
    }

    /// Store normalized preferences, returning whether anything changed.
    pub(crate) fn store(&self, cx: &mut App) -> bool {
        let settings = self.clone().normalized();
        if cx.try_global::<Self>() == Some(&settings) {
            return false;
        }
        cx.set_global(settings);
        true
    }

    pub(crate) fn apply(self, cx: &mut App) {
        if self.store(cx) {
            cx.refresh_windows();
        }
    }
}

/// Loading state of the danmaku for the current playback.
#[derive(Clone, Debug, Default)]
pub(crate) struct DanmakuState {
    track: Option<DanmakuTrack>,
    error: Option<String>,
    loading: bool,
    /// Every episode the service matched, so the user can switch between them.
    matches: Vec<DanmakuMatch>,
    /// Episode currently on screen, if any.
    selected: Option<i64>,
    /// Lane plan of the last painted frame, so a running episode only has to
    /// place the comments that arrived since.
    history: Option<DrawHistory>,
    /// The last position the backend reported, with the wall time it landed:
    /// the overlay advances from this instead of from a 4 Hz position feed.
    anchor: Option<PositionAnchor>,
}

/// A backend position reading and the instant it arrived.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PositionAnchor {
    position: f64,
    reported_at: Instant,
}

impl PositionAnchor {
    pub(crate) fn now(position: f64) -> Self {
        Self {
            position,
            reported_at: Instant::now(),
        }
    }

    pub(crate) fn position(&self) -> f64 {
        self.position
    }

    pub(crate) fn reported_at(&self) -> Instant {
        self.reported_at
    }
}

impl DanmakuState {
    pub(crate) fn track(&self) -> Option<&DanmakuTrack> {
        self.track.as_ref()
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.loading
    }

    pub(crate) fn matches(&self) -> &[DanmakuMatch] {
        &self.matches
    }

    pub(crate) fn selected(&self) -> Option<i64> {
        self.selected
    }

    pub(crate) fn clear(&mut self) {
        self.track = None;
        self.error = None;
        self.loading = false;
        self.matches.clear();
        self.selected = None;
        self.history = None;
        self.anchor = None;
    }

    pub(crate) fn begin_loading(&mut self) {
        self.track = None;
        self.error = None;
        self.loading = true;
        self.matches.clear();
        self.selected = None;
        self.history = None;
        self.anchor = None;
    }

    /// Put the candidate list back after a transition that cleared it, so a
    /// pick can be retried without re-running the search.
    pub(crate) fn restore_matches(&mut self, matches: Vec<DanmakuMatch>, selected: Option<i64>) {
        self.matches = matches;
        self.selected = selected;
    }

    /// Re-attach the first candidate after the overlay was hidden and shown
    /// again: the track is gone, but the matches still describe the title.
    pub(crate) fn first_candidate(&self) -> Option<i64> {
        self.selected
            .filter(|id| self.matches.iter().any(|entry| entry.episode_id == *id))
            .or_else(|| self.matches.first().map(|entry| entry.episode_id))
    }

    pub(crate) fn loaded(&mut self, track: DanmakuTrack) {
        self.track = Some(track);
        self.error = None;
        self.loading = false;
    }

    /// A manual pick: the candidate list survives so the user can switch again.
    pub(crate) fn loaded_selection(
        &mut self,
        matches: Vec<DanmakuMatch>,
        selected: i64,
        track: DanmakuTrack,
    ) {
        self.track = Some(track);
        self.error = None;
        self.loading = false;
        self.matches = matches;
        self.selected = Some(selected);
    }

    pub(crate) fn matches_loaded(&mut self, matches: Vec<DanmakuMatch>, selected: Option<i64>) {
        self.selected = selected.or_else(|| matches.first().map(|entry| entry.episode_id));
        self.matches = matches;
    }

    pub(crate) fn failed(&mut self, error: String) {
        self.track = None;
        self.error = Some(error);
        self.loading = false;
        self.matches.clear();
        self.selected = None;
    }

    /// Failure that keeps the candidate list usable for a retry.
    pub(crate) fn set_error(&mut self, error: String) {
        self.track = None;
        self.error = Some(error);
        self.loading = false;
        self.history = None;
        self.anchor = None;
    }

    /// The lane plan of the previously painted frame, handed back to the
    /// layout so a continuous playback does not replay the whole window.
    pub(crate) fn draw_history(&self) -> Option<DrawHistory> {
        self.history
    }

    pub(crate) fn set_draw_history(&mut self, history: Option<DrawHistory>) {
        self.history = history;
    }

    /// The last position the backend reported, for smooth sub-tick playback.
    pub(crate) fn anchor(&self) -> Option<PositionAnchor> {
        self.anchor
    }

    /// Record a backend position reading (and forget the lane plan, because a
    /// discontinuity makes the previous plan meaningless).
    pub(crate) fn record_position(&mut self, position: f64) {
        self.history = None;
        self.anchor = Some(PositionAnchor {
            position,
            reported_at: Instant::now(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_transitions_clear_stale_data() {
        let mut state = DanmakuState::default();
        state.begin_loading();
        assert!(state.is_loading() && state.track().is_none());
        state.loaded(DanmakuTrack::default());
        assert!(!state.is_loading() && state.track().is_some());
        state.failed("boom".into());
        assert_eq!(state.error(), Some("boom"));
        state.clear();
        assert!(state.error().is_none() && state.track().is_none());
    }

    #[test]
    fn manual_selection_keeps_the_candidate_list() {
        let mut state = DanmakuState::default();
        let matches = vec![
            DanmakuMatch {
                episode_id: 3,
                title: "A - 1".into(),
            },
            DanmakuMatch {
                episode_id: 4,
                title: "A - 2".into(),
            },
        ];
        state.matches_loaded(matches.clone(), None);
        assert_eq!(state.selected(), Some(3));
        state.loaded_selection(matches, 4, DanmakuTrack::default());
        assert_eq!(state.matches().len(), 2);
        assert_eq!(state.selected(), Some(4));
        state.loaded(DanmakuTrack::default());
        assert_eq!(state.matches().len(), 2);
    }
}
