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
pub(crate) mod settings;

pub(crate) use model::{DanmakuMatch, DanmakuTrack};
pub(crate) use settings::{
    DanmakuArea, DanmakuFontScale, DanmakuOpacity, DanmakuSettings, DanmakuSpeed, FONT_FAMILIES,
    FontFamilyPreset,
};

use gpui::{App, Global};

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
    /// changed. `font_size` is the glyph size measured from the fitted picture,
    /// which the painter will draw with.
    ///
    /// The plan is handed out as a `Ref` because a repaint only borrows the page
    /// immutably; it is filled inside the same cell so the borrow stays alive
    /// for exactly one frame.
    pub(crate) fn with_plan<R>(
        &self,
        video_width: f32,
        font_size: f32,
        settings: &DanmakuSettings,
        draw: impl FnOnce(&DanmakuTrack, &overlay::DanmakuPlan) -> R,
    ) -> Option<R> {
        let track = self.track.as_ref()?;
        let travel = f64::from(settings.travel_seconds().max(1.0));
        let lanes = settings.lane_limit().max(1);
        let family = overlay::font_family(settings);
        let mut plan = self.plan.borrow_mut();
        if !plan.covers(
            track,
            video_width,
            travel,
            lanes,
            font_size,
            family,
            settings.bold,
        ) {
            *plan = overlay::plan_with_font_size(track, settings, video_width, font_size);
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

    /// Start a manual candidate search without touching the comments that are
    /// already on screen. Only picking a different candidate reloads the track.
    pub(crate) fn begin_search(&mut self) {
        self.error = None;
        self.hint = None;
        self.loading = true;
    }

    /// A search answer keeps the current track and highlights it if the newly
    /// returned candidates still contain that episode.
    pub(crate) fn search_loaded(&mut self, matches: Vec<DanmakuMatch>) {
        let current = self.track.as_ref().and_then(|track| track.episode_id());
        self.selected = current.filter(|id| matches.iter().any(|entry| entry.episode_id == *id));
        self.matches = matches;
        self.error = None;
        self.loading = false;
    }

    /// A failed search reports the error without clearing the loaded comments
    /// or the candidates the user can still pick from.
    pub(crate) fn search_failed(&mut self, error: String) {
        self.error = Some(error);
        self.hint = None;
        self.loading = false;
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
        self.loading = false;
    }

    /// The service answered with an empty comment list.
    ///
    /// This is a distinct outcome from both "loading" and "failed". The episode
    /// matched, so the candidate list stays usable, but the empty list means
    /// the overlay has nothing to paint and there is no HTTP error to show. It
    /// gets a hint (not an error) so the panel reads "this episode has no
    /// comments" instead of looking like a load that never finishes.
    pub(crate) fn empty_selection(&mut self, matches: Vec<DanmakuMatch>, selected: i64) {
        self.track = None;
        // The plan describes the comments that were just swapped out.
        self.plan.borrow_mut().clear();
        self.error = None;
        self.hint = Some(format!("剧集 {selected} 没有弹幕，可切换其它匹配"));
        self.loading = false;
        self.matches = matches;
        self.selected = Some(selected);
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
    fn an_empty_answer_stops_loading_and_keeps_the_candidates() {
        // An empty comment list used to leave `loading` set forever, so the
        // overlay stayed on "loading" while it really had an answer.
        let mut state = DanmakuState::default();
        let matches = vec![DanmakuMatch {
            episode_id: 7,
            title: "A - 1".into(),
            source: String::new(),
        }];
        state.begin_loading();
        state.restore_matches(matches.clone(), Some(7));
        assert!(state.is_loading());
        state.empty_selection(matches, 7);
        assert!(!state.is_loading(), "an empty answer is not a pending load");
        assert!(state.track().is_none());
        // It is a hint, not a failure: nothing was broken, there is just
        // nothing to paint.
        assert!(state.error().is_none());
        assert!(state.hint().is_some());
        assert_eq!(state.selected(), Some(7));
        assert_eq!(state.matches().len(), 1);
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
    #[test]
    fn searching_keeps_the_loaded_track_until_another_candidate_is_picked() {
        let mut state = DanmakuState::default();
        let first = DanmakuMatch {
            episode_id: 11,
            title: "A - 1".into(),
            source: "dandanplay".into(),
        };
        let second = DanmakuMatch {
            episode_id: 12,
            title: "A - 2".into(),
            source: "bilibili".into(),
        };
        let track = DanmakuTrack::new(
            vec![crate::danmaku::model::DanmakuComment {
                time_seconds: 1.0,
                text: "hello".into(),
                color: 0x00ff_ffff,
                mode: crate::danmaku::model::DanmakuMode::Scroll,
            }],
            Some("A - 1".into()),
        )
        .with_episode_id(Some(11));
        state.loaded_selection(vec![first.clone(), second.clone()], 11, track);

        state.begin_search();
        assert!(state.is_loading());
        assert_eq!(state.track().and_then(|track| track.episode_id()), Some(11));
        assert_eq!(state.matches().len(), 2);
        assert_eq!(state.selected(), Some(11));

        state.search_loaded(vec![first.clone(), second.clone()]);
        assert!(!state.is_loading());
        assert_eq!(state.track().and_then(|track| track.episode_id()), Some(11));
        assert_eq!(
            state.selected(),
            Some(11),
            "the playing candidate stays marked"
        );

        state.begin_search();
        state.search_loaded(vec![second]);
        assert!(
            state.track().is_some(),
            "a search answer must not replace the comments on screen"
        );
        assert_eq!(
            state.selected(),
            None,
            "an unrelated candidate list must not mark a row as playing"
        );

        state.begin_search();
        state.search_failed("boom".into());
        assert!(
            state.track().is_some(),
            "a failed search keeps the comments"
        );
        assert_eq!(state.error(), Some("boom"));
        assert_eq!(state.matches().len(), 1);
        assert_eq!(state.selected(), None);
        assert!(!state.is_loading());
    }
}

include!("danmaku_tests.rs");
