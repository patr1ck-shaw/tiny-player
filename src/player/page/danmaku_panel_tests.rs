//! Panel-level danmaku behaviour: keyboard focus, candidate handling, and the
//! hide/show cycle of the overlay.
//!
//! Nothing here touches the network: the tests drive `PlaybackPage` state
//! directly and check what the panel would render from it, so they stay fast
//! and independent of the danmu service.

use super::danmaku_panel::{DANMAKU_PANEL_ID, DANMAKU_SEARCH_ID};
use super::presentation::PlaybackOverlay;
use super::test_support::playback_window;
use super::*;
use crate::danmaku::{DanmakuMatch, DanmakuSettings, DanmakuState, DanmakuTrack};

/// Three candidates, so a pick by index and a pick by id can be told apart.
fn candidates() -> Vec<DanmakuMatch> {
    vec![
        DanmakuMatch {
            episode_id: 11,
            title: "A - 01".into(),
        },
        DanmakuMatch {
            episode_id: 12,
            title: "A - 02".into(),
        },
        DanmakuMatch {
            episode_id: 13,
            title: "A - 03".into(),
        },
    ]
}

fn open_panel(page: &Entity<PlaybackPage>, cx: &mut VisualTestContext) {
    page.update(cx, |page, cx| {
        page.presentation.active_overlay = Some(PlaybackOverlay::Danmaku);
        cx.notify();
    });
    cx.run_until_parked();
}

/// Settings that leave the overlay on screen, the way the panel's "显示"
/// button does.
fn overlay_shown() -> DanmakuSettings {
    DanmakuSettings {
        enabled: true,
        player_visible: true,
        ..DanmakuSettings::default()
    }
}

#[gpui::test]
fn opening_the_panel_creates_and_focuses_the_search_box(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    open_panel(&page, cx);
    assert!(
        cx.debug_bounds(DANMAKU_SEARCH_ID).is_some(),
        "the search field is rendered"
    );
    let focused = cx.update(|window, cx| {
        let editor = page
            .read(cx)
            .danmaku_editor
            .clone()
            .expect("opening the panel creates the editor");
        editor.read(cx).focus_handle(cx).is_focused(window)
    });
    assert!(
        focused,
        "opening the panel must hand the keyboard to the box"
    );
}

#[gpui::test]
fn the_page_does_not_steal_focus_while_typing(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    open_panel(&page, cx);
    let editor = page
        .read_with(cx, |page, _| page.danmaku_editor.clone())
        .expect("editor exists");
    // Several frames, because `Render::render` re-grabs focus on every one.
    for _ in 0..3 {
        cx.update(|window, cx| {
            page.update(cx, |_, cx| cx.notify());
            window.refresh();
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                editor.read(cx).focus_handle(cx).is_focused(window),
                "the page must leave the keyboard in the search box"
            );
        });
    }
}

#[gpui::test]
fn closing_the_panel_returns_the_keyboard_to_the_player(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    open_panel(&page, cx);
    page.update(cx, |page, cx| {
        page.toggle_overlay(PlaybackOverlay::Danmaku, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let presentation = &page.read(cx).presentation;
        assert!(
            presentation.focus_handle.is_focused(window),
            "shortcuts work again once the panel is gone"
        );
    });
}

#[gpui::test]
fn every_candidate_is_listed_and_pickable(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    page.update(cx, |page, cx| {
        page.danmaku.matches_loaded(candidates(), None);
        page.presentation.active_overlay = Some(PlaybackOverlay::Danmaku);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("playback-danmaku-matches").is_some(),
        "the candidate list is rendered"
    );
    for candidate in candidates() {
        let selector = format!("playback-danmaku-match-episode-{}", candidate.episode_id);
        assert!(
            cx.debug_bounds(&selector).is_some(),
            "candidate {} must have its own row",
            candidate.episode_id
        );
    }
}

#[gpui::test]
fn picking_a_row_selects_that_candidate(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    page.update(cx, |page, cx| {
        page.danmaku.matches_loaded(candidates(), None);
        page.presentation.active_overlay = Some(PlaybackOverlay::Danmaku);
        cx.notify();
    });
    cx.run_until_parked();
    let row = cx
        .debug_bounds("playback-danmaku-match-episode-12")
        .expect("the second candidate is visible");
    cx.simulate_click(row.center(), Modifiers::default());
    assert_eq!(
        page.read_with(cx, |page, _| page.danmaku.selected()),
        Some(12)
    );
}

#[gpui::test]
fn hiding_keeps_the_candidates_and_showing_reloads_the_pick(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    page.update(cx, |page, cx| {
        page.danmaku.matches_loaded(candidates(), Some(12));
        page.presentation.active_overlay = Some(PlaybackOverlay::Danmaku);
        cx.notify();
    });
    cx.run_until_parked();

    // Hide: the track goes away, the candidate list stays so showing the
    // overlay again needs no new search.
    page.update(cx, |page, cx| page.drop_danmaku_track());
    page.read_with(cx, |page, _| {
        assert!(page.danmaku.track().is_none(), "the track is dropped");
        assert_eq!(page.danmaku.matches().len(), 3, "candidates survive");
        assert_eq!(page.danmaku.selected(), Some(12), "the pick survives");
    });

    // Show: re-attach the same candidate rather than the first one, so a
    // switched episode stays switched.
    page.update(cx, |page, cx| {
        page.apply_danmaku_settings(overlay_shown(), cx);
    });
    page.read_with(cx, |page, _| {
        assert!(
            page.danmaku.is_loading() || page.danmaku.track().is_some(),
            "showing the overlay rebuilds the track instead of leaving it empty"
        );
        assert_eq!(page.danmaku.selected(), Some(12));
    });
}

#[gpui::test]
fn showing_the_overlay_without_a_pick_reloads_the_first_candidate(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    page.update(cx, |page, cx| {
        page.danmaku.matches_loaded(candidates(), None);
        page.drop_danmaku_track();
        cx.notify();
    });
    page.read_with(cx, |page, _| {
        assert_eq!(page.danmaku.first_candidate(), Some(11));
    });
    page.update(cx, |page, cx| {
        page.apply_danmaku_settings(overlay_shown(), cx);
    });
    page.read_with(cx, |page, _| {
        assert_eq!(page.danmaku.selected(), Some(11));
    });
}

#[gpui::test]
fn a_stale_pick_falls_back_to_the_first_candidate(cx: &mut TestAppContext) {
    let mut state = DanmakuState::default();
    state.matches_loaded(candidates(), Some(99));
    // The id survives `matches_loaded` even when the list no longer has it,
    // which is exactly why hide/show goes through `first_candidate`.
    assert_eq!(state.first_candidate(), Some(11));
}

#[gpui::test]
fn candidates_without_a_track_still_render_the_panel(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    page.update(cx, |page, cx| {
        page.danmaku.matches_loaded(candidates(), Some(12));
        page.presentation.active_overlay = Some(PlaybackOverlay::Danmaku);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds(DANMAKU_PANEL_ID).is_some(),
        "the panel is open"
    );
    assert!(
        cx.debug_bounds("playback-danmaku-status").is_some(),
        "the status line explains the empty overlay"
    );
    page.read_with(cx, |page, _| {
        assert!(page.danmaku.track().is_none());
        assert!(!page.danmaku.matches().is_empty());
    });
}

#[gpui::test]
fn an_empty_track_still_reports_candidates(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    page.update(cx, |page, cx| {
        page.danmaku
            .loaded_selection(candidates(), 12, DanmakuTrack::default());
        page.presentation.active_overlay = Some(PlaybackOverlay::Danmaku);
        cx.notify();
    });
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let track = page.danmaku.track().expect("a loaded, empty track");
        assert!(track.is_empty(), "an empty track is still a loaded track");
        assert_eq!(page.danmaku.matches().len(), 3);
    });
}
