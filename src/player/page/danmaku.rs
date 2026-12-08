//! Danmaku fetching and overlay wiring for the playback page.
//!
//! Fetching is blocking HTTP on the background executor; the result lands back
//! on the page through a request slot so a replaced playback never paints
//! comments from the previous title.

use super::subtitles::local_video_viewport_bounds;
use super::*;
use crate::danmaku::{DanmakuSettings, client::DanmakuClient, overlay};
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
        let task = cx.background_spawn(async move { client.load(&title) });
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
        result: anyhow::Result<crate::danmaku::DanmakuTrack>,
        cx: &mut Context<Self>,
    ) {
        if !token.is_current(&self.danmaku_request) {
            return;
        }
        if !self.danmaku_request.commit(token) {
            return;
        }
        match result {
            Ok(track) => self.danmaku.loaded(track),
            Err(error) => self.danmaku.failed(format!("{error:#}")),
        }
        cx.notify();
    }

    /// Drop the fetched track and cancel any in-flight fetch.
    pub(super) fn clear_danmaku(&mut self) {
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        self.danmaku.clear();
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
