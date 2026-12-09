//! Danmaku fetching and overlay wiring for the playback page.
//!
//! Fetching is blocking HTTP on the background executor; the result lands back
//! on the page through a request slot so a replaced playback never paints
//! comments from the previous title.

use super::subtitles::local_video_viewport_bounds;
use super::*;
use crate::danmaku::{DanmakuMatch, DanmakuSettings, client::DanmakuClient, overlay};
use crate::effects::RequestToken;
use gpui::AnyElement;

impl PlaybackPage {
    /// Start (or restart) the danmaku fetch for the current title.
    pub(super) fn begin_danmaku_load(&mut self, cx: &mut Context<Self>) {
        self.clear_danmaku();
        let settings = DanmakuSettings::get(cx);
        if !settings.enabled {
            return;
        }
        let title = self.title.to_string();
        if title.trim().is_empty() {
            self.danmaku.failed("播放标题为空，无法匹配弹幕".into());
            return;
        }
        let client = match DanmakuClient::new(&settings) {
            Ok(client) => client,
            Err(error) => {
                self.danmaku.failed(format!("{error:#}"));
                return;
            }
        };
        self.danmaku.begin_loading();
        let token = self.danmaku_request.issue();
        let task = cx.background_spawn(async move { client.load_with_matches(&title) });
        self.danmaku_effects
            .replace(cx.spawn(async move |page, cx| {
                let result = task.await;
                page.update(cx, |page, cx| page.finish_danmaku_load(&token, result, cx))
                    .ok();
            }));
    }

    fn finish_danmaku_load(
        &mut self,
        token: &RequestToken,
        result: anyhow::Result<(crate::danmaku::DanmakuTrack, Vec<DanmakuMatch>)>,
        cx: &mut Context<Self>,
    ) {
        if !token.is_current(&self.danmaku_request) {
            return;
        }
        if !self.danmaku_request.commit(token) {
            return;
        }
        match result {
            Ok((track, matches)) => {
                let selected = track.episode_id();
                self.danmaku.loaded(track);
                self.danmaku.matches_loaded(matches, selected);
            }
            Err(error) => self.danmaku.failed(format!("{error:#}")),
        }
        cx.notify();
    }

    /// Re-run the match for a title the user typed in the player.
    pub(super) fn search_danmaku(&mut self, query: &str, cx: &mut Context<Self>) {
        let query = query.trim().to_string();
        self.danmaku_query = query.clone();
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        if query.is_empty() {
            self.danmaku.clear();
            cx.notify();
            return;
        }
        let settings = DanmakuSettings::get(cx);
        let client = match DanmakuClient::new(&settings) {
            Ok(client) => client,
            Err(error) => {
                self.danmaku.failed(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        self.danmaku.begin_loading();
        let token = self.danmaku_request.issue();
        let task = cx.background_spawn(async move { client.search(&query) });
        self.danmaku_effects
            .replace(cx.spawn(async move |page, cx| {
                let result = task.await;
                page.update(cx, |page, cx| {
                    page.finish_danmaku_search(&token, result, cx)
                })
                .ok();
            }));
        cx.notify();
    }

    fn finish_danmaku_search(
        &mut self,
        token: &RequestToken,
        result: anyhow::Result<Vec<DanmakuMatch>>,
        cx: &mut Context<Self>,
    ) {
        if !token.is_current(&self.danmaku_request) || !self.danmaku_request.commit(token) {
            return;
        }
        match result {
            Ok(matches) => self.danmaku.matches_loaded(matches, None),
            Err(error) => self.danmaku.failed(format!("{error:#}")),
        }
        cx.notify();
    }

    /// Load the comments of one explicitly picked candidate.
    pub(super) fn select_danmaku_match(&mut self, episode_id: i64, cx: &mut Context<Self>) {
        let Some(matched) = self
            .danmaku
            .matches()
            .iter()
            .find(|entry| entry.episode_id == episode_id)
            .cloned()
        else {
            return;
        };
        let settings = DanmakuSettings::get(cx);
        let client = match DanmakuClient::new(&settings) {
            Ok(client) => client,
            Err(error) => {
                self.danmaku.failed(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        let candidates = self.danmaku.matches().to_vec();
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        self.danmaku.begin_loading();
        let token = self.danmaku_request.issue();
        let task = cx.background_spawn(async move { client.comments_for(matched) });
        self.danmaku_effects
            .replace(cx.spawn(async move |page, cx| {
                let result = task.await;
                page.update(cx, |page, cx| {
                    page.finish_danmaku_selection(&token, episode_id, candidates, result, cx)
                })
                .ok();
            }));
        cx.notify();
    }

    fn finish_danmaku_selection(
        &mut self,
        token: &RequestToken,
        episode_id: i64,
        candidates: Vec<DanmakuMatch>,
        result: anyhow::Result<crate::danmaku::DanmakuTrack>,
        cx: &mut Context<Self>,
    ) {
        if !token.is_current(&self.danmaku_request) || !self.danmaku_request.commit(token) {
            return;
        }
        match result {
            Ok(track) => self.danmaku.loaded_selection(candidates, episode_id, track),
            Err(error) => self.danmaku.failed(format!("{error:#}")),
        }
        cx.notify();
    }

    /// Apply player-side danmaku preferences: mirror them into the global so
    /// the overlay repaints, and tell the app so they are persisted.
    pub(super) fn apply_danmaku_settings(
        &mut self,
        settings: DanmakuSettings,
        cx: &mut Context<Self>,
    ) {
        let changed = settings.store(cx);
        if changed {
            cx.emit(PlaybackEvent::DanmakuSettingsChanged {
                settings: Box::new(settings.clone()),
            });
        }
        if !settings.player_visible {
            self.clear_danmaku();
        } else if settings.enabled && self.danmaku.track().is_none() && !self.danmaku.is_loading() {
            self.begin_danmaku_load(cx);
        }
        cx.notify();
    }

    /// Drop the fetched track and cancel any in-flight fetch.
    pub(super) fn clear_danmaku(&mut self) {
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        self.danmaku.clear();
    }

    /// Font size in pixels the overlay paints with right now: derived from the
    /// fitted video height, falling back to the stored base size before the
    /// first frame has been measured.
    pub(super) fn danmaku_font_size(&self, cx: &gpui::App) -> f32 {
        let settings = DanmakuSettings::get(cx);
        self.fitted_video_bounds()
            .map(|bounds| settings.font_size(f32::from(bounds.size.height)))
            .unwrap_or(settings.font_size_px)
    }

    /// The letterboxed video rectangle inside the viewport, once measured.
    fn fitted_video_bounds(&self) -> Option<gpui::Bounds<gpui::Pixels>> {
        let observed_video_bounds = self.presentation.frame.viewport_bounds?;
        let video_bounds = local_video_viewport_bounds(observed_video_bounds);
        let source_size = self.presentation.frame.source_size?;
        aspect_fit_bounds(video_bounds, source_size)
    }

    pub(super) fn render_danmaku_overlay(&self, cx: &gpui::App) -> AnyElement {
        let settings = DanmakuSettings::get(cx);
        if !settings.overlay_visible() {
            return self.empty_danmaku_overlay();
        }
        let Some(position) = self.session.timeline().position else {
            return self.empty_danmaku_overlay();
        };
        let Some(track) = self.danmaku.track() else {
            return self.empty_danmaku_overlay();
        };
        let active = track.active(position, f64::from(settings.travel_seconds().max(1.0)));
        if active.is_empty() {
            return self.empty_danmaku_overlay();
        }
        let Some(observed_video_bounds) = self.presentation.frame.viewport_bounds else {
            return self.empty_danmaku_overlay();
        };
        let video_bounds = local_video_viewport_bounds(observed_video_bounds);
        let Some(source_size) = self.presentation.frame.source_size else {
            return self.empty_danmaku_overlay();
        };
        let Some(fitted_bounds) = aspect_fit_bounds(video_bounds, source_size) else {
            return self.empty_danmaku_overlay();
        };
        overlay::render(fitted_bounds, position, &active, &settings)
    }

    /// Whether the overlay has anything to animate this frame.
    pub(super) fn danmaku_animating(&self, cx: &gpui::App) -> bool {
        if self.session.timeline().paused || self.session.timeline().ended {
            return false;
        }
        let settings = DanmakuSettings::get(cx);
        if !settings.overlay_visible() {
            return false;
        }
        let Some(position) = self.session.timeline().position else {
            return false;
        };
        self.danmaku.track().is_some_and(|track| {
            !track
                .active(position, f64::from(settings.travel_seconds().max(1.0)))
                .is_empty()
        })
    }

    fn empty_danmaku_overlay(&self) -> AnyElement {
        let state = if self.danmaku.is_loading() {
            "loading".to_string()
        } else if self.danmaku.error().is_some() {
            "error".to_string()
        } else {
            match self.danmaku.track() {
                Some(track) if track.is_empty() => "no-comments".to_string(),
                Some(track) => format!(
                    "ready-{}-{}",
                    track.len(),
                    track.source_title().unwrap_or("unmatched")
                ),
                None => "idle".to_string(),
            }
        };
        div()
            .id("playback-danmaku-overlay-empty")
            .debug_selector(move || format!("playback-danmaku-overlay-{state}"))
            .into_any_element()
    }
}
