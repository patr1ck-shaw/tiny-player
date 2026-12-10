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
                let needs_comments = track.is_empty() && !matches.is_empty();
                self.danmaku.loaded(track);
                self.danmaku.matches_loaded(matches, selected);
                if needs_comments {
                    // The service matched episodes but handed back no comments
                    // for the playing one: load the first candidate so the
                    // overlay has something to show.
                    self.select_danmaku_index(0, cx);
                    return;
                }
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
            Ok(matches) => {
                let has_candidates = !matches.is_empty();
                let first = if has_candidates {
                    Some(matches[0].clone())
                } else {
                    None
                };
                self.danmaku.matches_loaded(matches, None);
                if let Some(first) = first {
                    // A search only lists candidates; load the first one so the
                    // overlay is not left "matched but empty" until the user
                    // clicks a row.
                    self.load_danmaku_match(first, cx);
                    return;
                }
            }
            Err(error) => self.danmaku.failed(format!("{error:#}")),
        }
        cx.notify();
    }

    /// Load the comments of the candidate at `index` in the match list.
    ///
    /// Zero-based on purpose: the number shown next to a row is the index the
    /// user types or reports, so it maps straight onto the returned list.
    pub(super) fn select_danmaku_index(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(matched) = self.danmaku.matches().get(index).cloned() else {
            return;
        };
        self.load_danmaku_match(matched, cx);
    }

    /// Load the comments of an explicitly picked candidate by episode id.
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
        self.load_danmaku_match(matched, cx);
    }

    fn load_danmaku_match(&mut self, matched: DanmakuMatch, cx: &mut Context<Self>) {
        let episode_id = matched.episode_id;
        let settings = DanmakuSettings::get(cx);
        let client = match DanmakuClient::new(&settings) {
            Ok(client) => client,
            Err(error) => {
                self.danmaku.failed(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        // The candidate list has to survive the loading transition: it is what
        // the user picks from, and it is also what restoring the panel after a
        // hide/show relies on.
        let candidates = self.danmaku.matches().to_vec();
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        self.danmaku.begin_loading();
        self.danmaku
            .restore_matches(candidates.clone(), Some(episode_id));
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
            Err(error) => {
                // Keep the candidates on a failed fetch: the user can retry
                // another row without re-running the search.
                self.danmaku.matches_loaded(candidates, Some(episode_id));
                self.danmaku.set_error(format!("{error:#}"));
            }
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
        if !settings.player_visible || !settings.enabled {
            self.drop_danmaku_track();
        } else if !self.danmaku.is_loading() && self.danmaku.track().is_none() {
            // Showing the overlay again has to rebuild the track: hiding it
            // dropped every comment, and the candidate list alone is not enough
            // to paint anything.
            match self.danmaku.first_candidate() {
                Some(episode_id) => self.select_danmaku_match(episode_id, cx),
                None => self.begin_danmaku_load(cx),
            }
        }
        cx.notify();
    }

    /// Drop the fetched track and cancel any in-flight fetch.
    pub(super) fn clear_danmaku(&mut self) {
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        self.danmaku.clear();
    }

    /// Hide/show or disable/enable: the track goes away, but the candidate list
    /// stays so showing the overlay again does not need a new search.
    pub(super) fn drop_danmaku_track(&mut self) {
        let matches = self.danmaku.matches().to_vec();
        let selected = self.danmaku.selected();
        self.clear_danmaku();
        self.danmaku.restore_matches(matches, selected);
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
        let Some(position) = self.danmaku_clock() else {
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
        // The previous frame's lane plan is handed back to the layout so a
        // running episode only places the comments that arrived since instead
        // of replaying everything it ever showed.
        let history = self.danmaku.draw_history();
        let (element, history) =
            overlay::render(fitted_bounds, position, &active, &settings, history);
        self.danmaku.set_draw_history(history);
        element
    }

    /// The playback position to draw this frame, advanced to the frame time.
    ///
    /// The backend reports its position a few times a second, but a comment has
    /// to move on every frame or the overlay looks like it runs at a fraction of
    /// the video's frame rate. Extrapolating from the last report with the
    /// elapsed wall time keeps the movement smooth; the report corrects it a few
    /// times a second, so the two never drift for long.
    pub(super) fn danmaku_clock(&self) -> Option<f64> {
        let timeline = self.session.timeline();
        let position = timeline.position?;
        if timeline.paused
            || timeline.ended
            || timeline.pending_seek_position.is_some()
            || timeline.buffering
        {
            return Some(position);
        }
        let Some(reported) = self.session.clock_reading() else {
            return Some(position);
        };
        let elapsed = reported.reported_at().elapsed().as_secs_f64() * f64::from(timeline.rate);
        if !elapsed.is_finite() || elapsed <= 0.0 {
            return Some(position);
        }
        let advanced = timeline
            .duration
            .map_or(position + elapsed, |duration| {
                (position + elapsed).min(duration)
            });
        Some(advanced)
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
        let Some(position) = self.danmaku_clock() else {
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
