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

pub(crate) use model::DanmakuTrack;
pub(crate) use settings::{
    DanmakuArea, DanmakuFontScale, DanmakuOpacity, DanmakuSettings, DanmakuSpeed,
};

use gpui::{App, Global};

impl Global for DanmakuSettings {}

impl DanmakuSettings {
    pub(crate) fn get(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_default()
    }

    /// Store normalized preferences, returning whether anything changed.
    pub(crate) fn store(self, cx: &mut App) -> bool {
        let settings = self.normalized();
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

    pub(crate) fn clear(&mut self) {
        self.track = None;
        self.error = None;
        self.loading = false;
    }

    pub(crate) fn begin_loading(&mut self) {
        self.track = None;
        self.error = None;
        self.loading = true;
    }

    pub(crate) fn loaded(&mut self, track: DanmakuTrack) {
        self.track = Some(track);
        self.error = None;
        self.loading = false;
    }

    pub(crate) fn failed(&mut self, error: String) {
        self.track = None;
        self.error = Some(error);
        self.loading = false;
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
}
