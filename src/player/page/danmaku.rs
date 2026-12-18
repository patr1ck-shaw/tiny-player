//! Danmaku fetching and overlay wiring for the playback page.
//!
//! Fetching is blocking HTTP on the background executor; the result lands back
//! on the page through a request slot so a replaced playback never paints
//! comments from the previous title.

use super::subtitles::local_video_viewport_bounds;
use super::*;
use crate::danmaku::{DanmakuMatch, DanmakuSettings, client::DanmakuRequest, overlay};
use crate::effects::RequestToken;
use gpui::AnyElement;
use std::time::Instant;

impl PlaybackPage {
    /// Start (or restart) the danmaku fetch for the current title.
    pub(super) fn begin_danmaku_load(&mut self, cx: &mut Context<Self>) {
        let settings = DanmakuSettings::get(cx);
        let title = self.title.to_string();
        let source = self
            .danmaku_file_name
            .as_deref()
            .map(str::trim)
            .filter(|file| !file.is_empty())
            .unwrap_or(title.as_str())
            .to_string();
        // A playback event can ask for the same source several times in one
        // frame (load, resume, overlay re-shown). Restarting the HTTP round trip
        // on every one of those cancelled the request that was already running
        // and left the panel showing "正在匹配弹幕…" forever.
        if self.danmaku.is_loading() && self.danmaku_title == source {
            return;
        }
        // A reload is about this title, so anything parked for another one (or
        // for this one, about to be fetched again) is stale.
        self.danmaku.discard_parked();
        let candidates = self.danmaku.matches().to_vec();
        let selected = self.danmaku.selected();
        self.clear_danmaku();
        if !settings.enabled {
            return;
        }
        if source.trim().is_empty() {
            self.danmaku.failed("播放标题为空，无法匹配弹幕".into());
            return;
        }
        let api_base = settings.api_base.clone();
        let api_token = settings.api_token.clone();
        self.danmaku_title = source.clone();
        self.danmaku.begin_loading();
        // A reload keeps the candidates on screen while the request runs.
        self.danmaku.restore_matches(candidates, selected);
        let token = self.danmaku_request.issue();
        // Only plain settings cross into the job: `reqwest::blocking` creates a
        // runtime per client and refuses to build one inside an async context,
        // so the client is created by the job that is going to use it.
        let request = DanmakuRequest::from_parts(&api_base, &api_token);
        let task = cx.background_spawn(async move { request.load_with_matches(&source) });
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
        if let Err(error) = &result {
            tracing::warn!(target: "tiny_player::danmaku", %error, "弹幕加载失败");
        }
        match result {
            Ok((track, matches)) => {
                if track.is_empty() {
                    // Every candidate came back without comments. Keep the
                    // list so the panel can still report the empty answer (and
                    // offer the other candidates) instead of forgetting that
                    // the match ever happened.
                    let selected = track
                        .episode_id()
                        .or_else(|| matches.first().map(|entry| entry.episode_id));
                    match selected {
                        Some(selected) => self.danmaku.empty_selection(matches, selected),
                        None => self.danmaku.failed("未匹配到弹幕剧集".into()),
                    }
                } else {
                    let selected = track.episode_id();
                    self.danmaku.loaded(track);
                    self.danmaku.matches_loaded(matches, selected);
                }
            }
            Err(error) => self.danmaku.failed(format!("{error:#}")),
        }
        cx.notify();
    }

    /// Search the service for a title the user typed in the player.
    pub(super) fn search_danmaku(&mut self, query: &str, cx: &mut Context<Self>) {
        let query = query.trim().to_string();
        if query.is_empty() {
            self.danmaku_query.clear();
            self.danmaku.set_hint("请输入要搜索的关键词".into());
            cx.notify();
            return;
        }
        // Typing runs on every keystroke: re-matching the same text restarts
        // the request that is already on the wire for it.
        if self.danmaku.is_loading() && self.danmaku_title == query {
            return;
        }
        self.danmaku_query = query.clone();
        self.danmaku_title = query.clone();
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        // A new query describes a different match, so a parked track of the old
        // one must not come back when the overlay is shown again.
        self.danmaku.discard_parked();
        let settings = DanmakuSettings::get(cx);
        let api_base = settings.api_base.clone();
        let api_token = settings.api_token.clone();
        // Searching only refreshes the candidate list. The track that is on
        // screen keeps playing until the user picks a different candidate.
        self.danmaku.begin_search();
        let token = self.danmaku_request.issue();
        // Built in the job, for the same reason as in `begin_danmaku_load`.
        let request = DanmakuRequest::from_parts(&api_base, &api_token);
        let task = cx.background_spawn(async move { request.search_candidates(&query) });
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
        if let Err(error) = &result {
            tracing::warn!(target: "tiny_player::danmaku", %error, "弹幕搜索失败");
        }
        match result {
            Ok(matches) => {
                // A manual search only refreshes the candidate list. Picking a
                // row is what fetches comments, so the overlay keeps playing
                // whatever it was already showing.
                let had_comments = self.danmaku.track().is_some_and(|track| !track.is_empty());
                self.danmaku.search_loaded(matches);
                if !had_comments {
                    // Nothing was on screen, so an empty overlay would look
                    // like a broken search: say what to do next instead.
                    self.danmaku
                        .set_hint("已匹配到候选，点一条开始加载弹幕".into());
                }
            }
            Err(error) => self.danmaku.search_failed(format!("{error:#}")),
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
        // Picking the candidate that is already on screen is not a reload.
        if self.danmaku.track().and_then(|track| track.episode_id()) == Some(matched.episode_id) {
            return;
        }
        // The candidate list has to survive the loading transition: it is what
        // the user picks from, and it is also what restoring the panel after a
        // hide/show relies on. `begin_loading` clears it, so it is handed to
        // the request and put back with the same pick marked as in use.
        let candidates = self.danmaku.matches().to_vec();
        self.request_danmaku_track(matched, candidates, cx);
        cx.notify();
    }

    /// Fetch the comments of one candidate and keep `candidates` listed while
    /// the request runs, so the pick can be retried without a new search.
    fn request_danmaku_track(
        &mut self,
        matched: DanmakuMatch,
        candidates: Vec<DanmakuMatch>,
        cx: &mut Context<Self>,
    ) {
        let episode_id = matched.episode_id;
        let settings = DanmakuSettings::get(cx);
        let api_base = settings.api_base.clone();
        let api_token = settings.api_token.clone();
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        // Picking a row replaces whatever was parked for the previous pick.
        self.danmaku.discard_parked();
        self.danmaku.begin_loading();
        self.danmaku
            .restore_matches(candidates.clone(), Some(episode_id));
        let token = self.danmaku_request.issue();
        // The client is created inside the blocking job: `reqwest::blocking`
        // builds a runtime per client, and a client captured from the UI side
        // would drop its runtime on a worker that cannot host one.
        let request = DanmakuRequest::from_parts(&api_base, &api_token);
        let task = cx.background_spawn(async move { request.comments_for(matched) });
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
        if let Err(error) = &result {
            tracing::warn!(target: "tiny_player::danmaku", episode_id, %error, "loading danmaku comments failed");
        }
        match result {
            Ok(track) if track.is_empty() => {
                // The service matched the episode but had nothing to say.
                // `loaded_selection` with an empty track left `track =
                // Some(empty)`, which the overlay paints as nothing while the
                // panel claims a load finished: an empty answer has to look
                // like an empty answer.
                self.danmaku.empty_selection(candidates, episode_id);
            }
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
        let previous = DanmakuSettings::get(cx);
        let changed = settings.store(cx);
        if changed {
            // Comments belong to the service they came from: repointing the API
            // base or token has to drop every cached answer.
            if previous.api_base != settings.api_base || previous.api_token != settings.api_token {
                crate::danmaku::client::Cache::clear();
            }
            cx.emit(PlaybackEvent::DanmakuSettingsChanged {
                settings: Box::new(settings.clone()),
            });
        }
        if !settings.player_visible || !settings.enabled {
            self.park_danmaku_track();
        } else if !self.danmaku.is_loading() && self.danmaku.track().is_none() {
            // Showing the overlay again paints the parked comments, which is
            // the whole point of parking them: only a playback that never had
            // any (or a pick that no longer applies) has to go fetch.
            if !self.danmaku.restore_parked(None) {
                match self.danmaku.first_candidate() {
                    Some(episode_id) => self.select_danmaku_match(episode_id, cx),
                    None => self.begin_danmaku_load(cx),
                }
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

    /// Hide/show or disable/enable: the comments go off screen but stay in
    /// memory, so showing the overlay again paints them immediately instead of
    /// matching and fetching the very same title a second time.
    pub(super) fn park_danmaku_track(&mut self) {
        self.danmaku_request.invalidate();
        self.danmaku_effects.cancel();
        self.danmaku.park();
    }

    /// Font size in pixels the overlay paints with right now: derived from the
    /// fitted video picture's height, falling back to the stored base size
    /// before the first frame or source size has been measured.
    pub(super) fn danmaku_font_size(&self, cx: &gpui::App) -> f32 {
        let settings = DanmakuSettings::get(cx);
        self.danmaku_font_height()
            .map(|height| settings.font_size(height, crate::danmaku::overlay::device_scale()))
            .unwrap_or(settings.font_size_px)
    }

    /// Height of the fitted video picture in local player pixels.
    ///
    /// Danmaku rows span the whole player viewport, but their glyph size keeps
    /// following the picture: letterbox bars add room for comments without
    /// making the same window render a bigger font.
    fn danmaku_font_height(&self) -> Option<f32> {
        let viewport = self.danmaku_bounds()?;
        let source = self.presentation.frame.source_size?;
        Some(f32::from(aspect_fit_bounds(viewport, source)?.size.height))
    }

    /// The whole player viewport in local coordinates.
    ///
    /// Danmaku start at the top of the player, not at the top of the picture:
    /// when the video is letterboxed the upper band is part of the player and
    /// is where the first rows belong.
    fn danmaku_bounds(&self) -> Option<gpui::Bounds<gpui::Pixels>> {
        self.presentation
            .frame
            .viewport_bounds
            .map(local_video_viewport_bounds)
    }

    pub(super) fn render_danmaku_overlay(
        &self,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(frame) = self.danmaku_frame(cx) else {
            return self.empty_danmaku_overlay("");
        };
        self.render_danmaku_frame(&frame, window, cx)
    }

    /// Paint a frame that `Render` already built, so one repaint advances the
    /// clock once instead of twice.
    pub(super) fn render_danmaku_frame(
        &self,
        frame: &overlay::DanmakuFrame,
        window: &mut gpui::Window,
        cx: &gpui::App,
    ) -> AnyElement {
        let settings = DanmakuSettings::get(cx);
        // The scale is recorded before anything is measured or painted: the
        // size and the snapped positions all read it, and a frame laid out at
        // one scale and painted at another is exactly the resampled text this
        // exists to avoid.
        overlay::set_device_scale(window.scale_factor());
        match frame.bounds() {
            Some(bounds) => overlay::render(
                bounds,
                &frame.placed,
                &settings,
                frame.font_size(),
                window.scale_factor(),
            ),
            None => self.empty_danmaku_overlay(frame.cadence()),
        }
    }

    /// What the overlay draws this repaint, plus the rectangle it draws into.
    ///
    /// The lane plan is only rebuilt when the track, the speed, the video width
    /// or the font size changed; every other repaint just advances the overlay
    /// clock and looks the rows up, which is what keeps a dense stretch at
    /// display rate. The height is part of it because the text is measured for
    /// the rows: a plan made for another font size reserves the wrong distance.
    pub(super) fn danmaku_frame(&self, cx: &mut Context<Self>) -> Option<overlay::DanmakuFrame> {
        let settings = DanmakuSettings::get(cx);
        if !settings.overlay_visible() {
            return None;
        }
        let paused = self.session.timeline().paused;
        // The overlay clock runs in real time, so it has to be told how many
        // playback seconds a real second covers. Without this a 2x playback left
        // the comments half a second behind per second until the window they
        // belong to was gone and the layer emptied out.
        let rate = self.session.controls_view().rate;
        let position = self.session.timeline().position?;
        let bounds = self.danmaku_bounds()?;
        let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let font_size = self.danmaku_font_size(cx);

        // The clock lives in the page so every repaint advances the same one;
        // `RefCell` because a repaint only borrows the page immutably.
        let mut clock = self.danmaku_clock.borrow_mut();
        // The clock cannot see how much work a repaint is, only how often one
        // arrives: handing it what the last frame placed is what lets a heavy
        // stretch be told apart from a jittery one in the cadence readout.
        let frame = self
            .danmaku
            .with_plan(width, font_size, &settings, |track, plan| {
                overlay::frame(
                    track,
                    plan,
                    &mut clock,
                    overlay::FrameQuery {
                        position_seconds: position,
                        paused,
                        rate,
                        video_width: width,
                        video_height: height,
                        now: Instant::now(),
                        // The frame this repaint paints is the one built below,
                        // and its cost is only known once it is placed: the
                        // readout therefore reports the previous repaint's.
                        cost: Some(overlay::RenderCost {
                            placed: self.danmaku_placed.get(),
                        }),
                    },
                    &settings,
                )
            })?;
        self.danmaku_placed.set(frame.placed.len());
        drop(clock);
        Some(frame.with_bounds(Some(bounds)))
    }

    /// Whether the overlay has anything left to animate this frame.
    #[allow(dead_code)]
    pub(super) fn danmaku_animating(&self, cx: &gpui::App) -> bool {
        let timeline = self.session.timeline();
        if timeline.position.is_none()
            || timeline.paused
            || timeline.ended
            || !DanmakuSettings::get(cx).overlay_visible()
        {
            return false;
        }
        let clock = self.danmaku_clock.borrow();
        clock.is_animating(Instant::now())
    }

    /// The overlay node for a repaint that has nothing to paint.
    ///
    /// The selector carries the overlay clock's own cadence, so a frame that
    /// stutters can be measured after the fact from the window tree: a repaint
    /// rate alone cannot tell a heavy layer from a jittery one.
    fn empty_danmaku_overlay(&self, cadence: &str) -> AnyElement {
        let cadence = cadence.to_string();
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
            .debug_selector(move || format!("playback-danmaku-overlay-{state}-{cadence}"))
            .into_any_element()
    }
}
