//! Danmaku (bullet comment) support for the playback page.
//!
//! The overlay is fed by a `danmu_api` compatible service: [`client`] matches
//! the playing title to an episode and downloads its comments, [`model`] keeps
//! them ready for time lookup, [`overlay`] lays them out, and [`settings`]
//! persists the user preferences.

pub(crate) mod bitmap;
pub(crate) mod client;
pub(crate) mod model;
pub(crate) mod overlay;
/// Temporary overlay counters, removed once the paint path is trusted.
pub(crate) mod probe;
pub(crate) mod settings;

pub(crate) use model::{DanmakuMatch, DanmakuTrack};
pub(crate) use settings::{
    DanmakuArea, DanmakuFontScale, DanmakuOpacity, DanmakuSettings, DanmakuSpeed, FONT_FAMILIES,
    FontFamilyPreset,
};

use gpui::{App, Global};

impl Global for DanmakuSettings {}

/// Why the danmaku overlay paints nothing while a track is loaded.
///
/// Every condition between "the service handed back comments" and "a glyph
/// lands in the picture" used to fail silently, which made a loaded track with
/// an empty picture impossible to diagnose from the outside. The processor
/// records the first reason a frame was empty and logs it once per change, so a
/// report of an empty layer comes with the reason attached.
#[derive(Clone, Debug, Default)]
pub(crate) struct DanmakuProbe(Option<String>);

impl Global for DanmakuProbe {}

impl DanmakuProbe {
    pub(crate) fn set(cx: &mut App, reason: Option<String>) {
        let current = cx.try_global::<Self>().and_then(|probe| probe.0.clone());
        if current == reason {
            return;
        }
        if let Some(reason) = &reason {
            tracing::warn!(target: "tiny_player::danmaku", reason, "弹幕图层为空");
        }
        cx.set_global(Self(reason));
    }
}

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
    /// Neutral explanation shown where an error would go ("a search found
    /// candidates, pick one"), so a deliberate empty overlay is not mistaken
    /// for a failure.
    hint: Option<String>,
    loading: bool,
    /// Every episode the service matched, so the user can switch between them.
    matches: Vec<DanmakuMatch>,
    /// Episode currently on screen, if any.
    selected: Option<i64>,
    /// Lane plan for the current track, reused across repaints: planning walks
    /// the whole track, so doing it per frame is what made a dense stretch
    /// stutter. A repaint only borrows the page immutably, so the plan is filled
    /// through a cell.
    plan: std::cell::RefCell<overlay::DanmakuPlan>,
    /// Candidate list and pick that were on screen when the overlay was hidden.
    /// Hiding is a display choice, not a reason to fetch the same comments
    /// again, so showing it back restores this instead of re-matching.
    parked: Option<ParkedDanmaku>,
}

/// What the overlay was showing when it was hidden, kept so showing it again
/// does not need a network round trip.
#[derive(Clone, Debug)]
struct ParkedDanmaku {
    /// Episode id the hidden comments belonged to, so a pick for a different
    /// playback is never reused.
    episode_id: Option<i64>,
    /// The comments themselves, when the overlay had already painted some:
    /// `None` while a load was still in flight, so showing the overlay back
    /// restores the candidate list and waits for the answer.
    track: Option<DanmakuTrack>,
    matches: Vec<DanmakuMatch>,
    selected: Option<i64>,
}

impl DanmakuState {
    /// Run `draw` against the lane plan for the current track, computing it only
    /// when the track, the width, the speed, the lane cap or the font size
    /// changed.
    ///
    /// The plan is handed out as a `Ref` because a repaint only borrows the page
    /// immutably; it is filled inside the same cell so the borrow stays alive
    /// for exactly one frame.
    pub(crate) fn with_plan<R>(
        &self,
        video_width: f32,
        video_height: f32,
        settings: &DanmakuSettings,
        draw: impl FnOnce(&DanmakuTrack, &overlay::DanmakuPlan) -> R,
    ) -> Option<R> {
        let track = self.track.as_ref()?;
        let travel = f64::from(settings.travel_seconds().max(1.0));
        let lanes = settings.lane_limit().max(1);
        let font_size = overlay::plan_font_size(Some(video_height));
        let mut plan = self.plan.borrow_mut();
        if !plan.covers(track, video_width, travel, lanes, font_size) {
            *plan = overlay::plan(track, settings, video_width, Some(video_height));
            probe::plan_built(
                track.len(),
                plan.lane_rows(),
                video_width,
                video_height,
                travel,
                lanes,
                font_size,
            );
        }
        Some(draw(track, &plan))
    }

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

    /// Take the current track and candidate list off screen, remembering them
    /// so [`DanmakuState::restore_parked`] can put them back. Nothing is
    /// fetched: a hidden overlay keeps the comments it already has.
    ///
    /// A load in flight is not a reason to forget the list it is refreshing:
    /// those candidates stay listed and are simply painted once the answer
    /// arrives, which is what a quick hide/show does during matching.
    pub(crate) fn park(&mut self) {
        let Some(track) = self.track.take() else {
            // No track to keep: the candidate list alone is still worth
            // parking, so showing the overlay back does not repeat the search.
            let matches = std::mem::take(&mut self.matches);
            let selected = self.selected.take();
            self.plan.borrow_mut().clear();
            self.error = None;
            self.hint = None;
            self.loading = false;
            if !matches.is_empty() {
                self.parked = Some(ParkedDanmaku {
                    episode_id: selected,
                    track: None,
                    matches,
                    selected,
                });
            } else {
                // A failure with nothing to show is the one thing that has to
                // stay on screen while the overlay is hidden.
                self.parked = None;
            }
            return;
        };
        self.parked = Some(ParkedDanmaku {
            episode_id: track.episode_id().or(self.selected),
            track: Some(track),
            matches: std::mem::take(&mut self.matches),
            selected: self.selected,
        });
        self.plan.borrow_mut().clear();
        self.error = None;
        self.hint = None;
        self.loading = false;
        self.selected = None;
    }

    /// Put a parked track back on screen, returning whether there was one.
    ///
    /// `episode_id` is the episode the current playback is about, when known:
    /// parked comments of another playback are dropped instead of painted over
    /// the wrong video. A parked candidate list comes back on its own, so a
    /// hide/show during matching does not repeat the request.
    pub(crate) fn restore_parked(&mut self, episode_id: Option<i64>) -> bool {
        let Some(parked) = self.parked.take() else {
            return false;
        };
        if episode_id.is_some() && parked.episode_id.is_some() && parked.episode_id != episode_id {
            return false;
        }
        self.track = parked.track;
        self.matches = parked.matches;
        self.selected = parked.selected;
        self.plan.borrow_mut().clear();
        self.error = None;
        self.hint = None;
        self.loading = false;
        self.track.is_some() || !self.matches.is_empty()
    }

    /// Whether a track is parked behind a hidden overlay.
    #[cfg(test)]
    pub(crate) fn has_parked(&self) -> bool {
        self.parked.is_some()
    }

    /// Forget the parked track: a new title, a new pick or a new search makes
    /// it stale.
    pub(crate) fn discard_parked(&mut self) {
        self.parked = None;
    }

    pub(crate) fn clear(&mut self) {
        self.track = None;
        // The plan describes the comments that were just swapped out.
        self.plan.borrow_mut().clear();
        self.error = None;
        self.hint = None;
        self.loading = false;
        self.matches.clear();
        self.selected = None;
        self.parked = None;
    }

    pub(crate) fn begin_loading(&mut self) {
        self.track = None;
        // The plan describes the comments that were just swapped out.
        self.plan.borrow_mut().clear();
        self.error = None;
        self.hint = None;
        self.loading = true;
        self.matches.clear();
        self.selected = None;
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
        // The plan describes the comments that were just swapped out.
        self.plan.borrow_mut().clear();
        self.error = None;
        self.hint = None;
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
        // The plan describes the comments that were just swapped out.
        self.plan.borrow_mut().clear();
        self.error = None;
        self.hint = None;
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
        // The plan describes the comments that were just swapped out.
        self.plan.borrow_mut().clear();
        self.error = Some(error);
        self.loading = false;
        self.matches.clear();
        self.selected = None;
    }

    /// Failure that keeps the candidate list usable for a retry.
    pub(crate) fn set_error(&mut self, error: String) {
        self.track = None;
        // The plan describes the comments that were just swapped out.
        self.plan.borrow_mut().clear();
        self.error = Some(error);
        self.loading = false;
        self.hint = None;
    }

    /// Say what the user should do next, without calling it a failure.
    pub(crate) fn set_hint(&mut self, hint: String) {
        self.error = None;
        self.hint = Some(hint);
    }

    pub(crate) fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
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
                source: String::new(),
            },
            DanmakuMatch {
                episode_id: 4,
                title: "A - 2".into(),
                source: String::new(),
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

    #[test]
    fn a_hint_is_not_an_error_and_both_clear_together() {
        let mut state = DanmakuState::default();
        state.set_hint("pick one".into());
        assert_eq!(state.hint(), Some("pick one"));
        assert!(state.error().is_none());

        // A real failure replaces the hint instead of leaving both on screen.
        state.set_hint("pick one".into());
        state.set_error("boom".into());
        assert_eq!(state.error(), Some("boom"));
        assert!(state.hint().is_none());

        // Loading, loading a track and clearing all drop the hint with it.
        state.set_hint("pick one".into());
        state.begin_loading();
        assert!(state.hint().is_none());
    }
}
