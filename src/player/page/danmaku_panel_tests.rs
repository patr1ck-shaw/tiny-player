//! Panel-level danmaku behaviour: keyboard focus, candidate handling, and the
//! hide/show cycle of the overlay.
//!
//! Nothing here touches the network: the tests drive `PlaybackPage` state
//! directly, or park the page after a spawn, and check what the panel would
//! render from it. A fetch that does start stays parked, so it never resolves
//! against the danmu service.

use super::danmaku_panel::{DANMAKU_PANEL_ID, DANMAKU_SEARCH_ID};
use super::presentation::PlaybackOverlay;
use super::test_support::playback_window;
use super::*;
use crate::danmaku::settings::{DEFAULT_FONT_FAMILY, DEFAULT_FONT_SIZE_PX, FONT_SIZE_STEP_PX};
use crate::danmaku::{DanmakuMatch, DanmakuSettings, DanmakuState, DanmakuTrack, FONT_FAMILIES};
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};

/// Three candidates, so a pick by index and a pick by id can be told apart.
///
/// Comments the fetched track would carry, a second apart.
fn comments() -> Vec<crate::danmaku::model::DanmakuComment> {
    (45..48)
        .map(|second| crate::danmaku::model::DanmakuComment {
            time_seconds: f64::from(second),
            text: format!("row {second}").into(),
            color: 0x00ff_ffff,
            mode: crate::danmaku::model::DanmakuMode::Scroll,
        })
        .collect()
}

/// The middle one comes from a second upstream site: that is what a real
/// `danmu_api` returns when the same episode exists on more than one service.
fn candidates() -> Vec<DanmakuMatch> {
    vec![
        DanmakuMatch {
            episode_id: 11,
            title: "A - 01".into(),
            source: "dandanplay".into(),
        },
        DanmakuMatch {
            episode_id: 12,
            title: "A - 02".into(),
            source: "bilibili".into(),
        },
        DanmakuMatch {
            episode_id: 13,
            title: "A - 03".into(),
            source: String::new(),
        },
    ]
}

/// Open the panel the way the toolbar button does and let it render. The first
/// frame creates the search editor, the second frame focuses it.
fn open_panel(page: &Entity<PlaybackPage>, cx: &mut VisualTestContext) {
    toggle_panel(page, cx);
    cx.run_until_parked();
    focus_search(page, cx);
    cx.run_until_parked();
}

/// Toggle the danmaku panel without touching the keyboard.
fn toggle_panel(page: &Entity<PlaybackPage>, cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.toggle_overlay(PlaybackOverlay::Danmaku, cx);
        });
    });
}

/// Hand the keyboard to the search box the way the toolbar button does.
fn focus_search(page: &Entity<PlaybackPage>, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        page.update(cx, |page, cx| page.focus_danmaku_search(window, cx));
    });
}

/// Give the page a candidate list, which is what a finished search leaves.
fn load_candidates(
    page: &Entity<PlaybackPage>,
    selection: Option<i64>,
    cx: &mut VisualTestContext,
) {
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.danmaku.matches_loaded(candidates(), selection);
            cx.notify();
        });
    });
}

/// Apply settings from inside the page, the way the panel buttons do.
fn apply(page: &Entity<PlaybackPage>, settings: DanmakuSettings, cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.apply_danmaku_settings(settings, cx);
        });
    });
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

fn overlay_hidden() -> DanmakuSettings {
    DanmakuSettings {
        enabled: true,
        player_visible: false,
        ..DanmakuSettings::default()
    }
}

#[gpui::test]
fn the_clear_button_in_the_search_box_is_clickable(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    open_panel(&page, cx);
    let editor = page
        .read_with(cx, |page, _| page.danmaku_editor.clone())
        .expect("editor exists");
    cx.update(|_window, cx| editor.update(cx, |editor, cx| editor.set_value("movie", cx)));
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |page, _| page.danmaku_query.clone()),
        "movie",
        "typing reaches the page before the clear is tried"
    );

    // The X is the editor's own suffix icon, and the search row paints a
    // transparent focus layer around the field. When that layer was declared
    // after the editor it covered the icon and this click did nothing, which
    // is exactly the dead button a user reported.
    let clear = cx
        .debug_bounds("text-input-clear-button")
        .expect("the X renders while the field has text");
    cx.simulate_click(clear.center(), Modifiers::default());
    cx.run_until_parked();

    assert_eq!(
        editor.read_with(cx, |editor, _| editor.value().to_string()),
        "",
        "the X empties the field"
    );
    assert_eq!(
        page.read_with(cx, |page, _| page.danmaku_query.clone()),
        "",
        "the page follows the cleared field"
    );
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
    // Several frames, because `Render::render` used to re-grab focus on every
    // one, which is what made the box impossible to type into.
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
    cx.update(|window, cx| {
        page.update(cx, |page, cx| {
            page.toggle_overlay(PlaybackOverlay::Danmaku, cx);
            assert!(page.presentation.active_overlay.is_none());
            let handle = page.presentation.focus_handle.clone();
            window.focus(&handle, cx);
        });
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
    load_candidates(&page, None, cx);
    open_panel(&page, cx);
    assert!(
        cx.debug_bounds("playback-danmaku-matches").is_some(),
        "the candidate list is rendered"
    );
    // `debug_bounds` wants `&'static str`, so each row is named by a match arm
    // rather than by a formatted string.
    for candidate in candidates() {
        let selector = match candidate.episode_id {
            11 => "playback-danmaku-match-episode-11",
            12 => "playback-danmaku-match-episode-12",
            _ => "playback-danmaku-match-episode-13",
        };
        assert!(
            cx.debug_bounds(selector).is_some(),
            "candidate {} must have its own row",
            candidate.episode_id
        );
    }
}

#[gpui::test]
fn picking_a_row_selects_that_candidate(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    load_candidates(&page, Some(11), cx);
    open_panel(&page, cx);
    let row = cx
        .debug_bounds("playback-danmaku-match-episode-12")
        .expect("the second candidate is visible");
    cx.simulate_click(row.center(), Modifiers::default());
    // The click starts a fetch; leaving it parked keeps the network out of the
    // test while the selection it already made stays observable.
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |page, _| page.danmaku.selected()),
        Some(12)
    );
}

#[gpui::test]
fn hiding_parks_the_comments_and_showing_them_again_does_not_reload(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    load_candidates(&page, Some(12), cx);
    cx.update(|_, cx| {
        page.update(cx, |page, _| {
            // Stands in for the fetched track: a row only carries candidates,
            // so the comments have to be delivered the way a request would.
            page.danmaku.loaded_selection(
                candidates(),
                12,
                DanmakuTrack::new(comments(), Some("A - 2".into())).with_episode_id(Some(12)),
            );
        });
    });
    open_panel(&page, cx);

    // Hide: the comments leave the screen but are kept, together with the
    // candidate list and the pick, so showing the overlay is a repaint.
    cx.update(|_, cx| {
        page.update(cx, |page, _| page.park_danmaku_track());
    });
    page.read_with(cx, |page, _| {
        assert!(page.danmaku.track().is_none(), "the track is off screen");
        assert!(page.danmaku.has_parked(), "the comments are parked");
        assert!(!page.danmaku.is_loading());
    });

    // Show: the parked comments come straight back, still on the picked
    // episode, and no request is started for a title that was already loaded.
    apply(&page, overlay_shown(), cx);
    page.read_with(cx, |page, _| {
        assert!(
            page.danmaku.track().is_some(),
            "showing the overlay paints the parked comments instead of re-matching"
        );
        assert!(
            !page.danmaku.is_loading(),
            "nothing is fetched when the comments are still in memory"
        );
        assert_eq!(page.danmaku.selected(), Some(12), "the pick survives");
    });
}

#[gpui::test]
fn showing_the_overlay_without_a_pick_reloads_the_first_candidate(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    load_candidates(&page, None, cx);
    page.read_with(cx, |page, _| {
        assert_eq!(page.danmaku.first_candidate(), Some(11));
    });
    apply(&page, overlay_shown(), cx);
    page.read_with(cx, |page, _| {
        assert_eq!(
            page.danmaku.selected(),
            Some(11),
            "an unpicked panel shows the first candidate"
        );
    });
}

#[gpui::test]
fn a_stale_pick_falls_back_to_the_first_candidate() {
    let mut state = DanmakuState::default();
    state.matches_loaded(candidates(), Some(99));
    // The id survives `matches_loaded` even when the list no longer has it,
    // which is exactly why hide/show goes through `first_candidate`.
    assert_eq!(state.first_candidate(), Some(11));
}

#[gpui::test]
fn hiding_the_overlay_clears_what_is_on_screen(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    load_candidates(&page, Some(12), cx);
    open_panel(&page, cx);

    apply(&page, overlay_hidden(), cx);
    page.read_with(cx, |page, _| {
        assert!(page.danmaku.track().is_none(), "nothing is drawn");
        // Hiding is a display choice: a list that was never picked from is
        // parked with the comments, so showing the overlay again lists it again
        // without a new search.
        assert!(!page.danmaku.is_loading(), "nothing is fetched");
        assert!(
            page.danmaku.has_parked(),
            "the list is set aside, not thrown away"
        );
    });

    apply(&page, overlay_shown(), cx);
    page.read_with(cx, |page, _| {
        assert_eq!(page.danmaku.matches().len(), 3, "the list is back");
        assert!(!page.danmaku.is_loading(), "and nothing is fetched");
    });
}

#[gpui::test]
fn candidates_without_a_track_still_render_the_panel(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    load_candidates(&page, Some(12), cx);
    open_panel(&page, cx);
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
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.danmaku
                .loaded_selection(candidates(), 12, DanmakuTrack::default());
            cx.notify();
        });
    });
    open_panel(&page, cx);
    page.read_with(cx, |page, _| {
        let track = page.danmaku.track().expect("a loaded, empty track");
        assert!(track.is_empty(), "an empty track is still a loaded track");
        assert_eq!(page.danmaku.matches().len(), 3);
    });
}

/// Click the centre of a debug selector. Panics where the element is missing so
/// a layout regression shows up as "not rendered" instead of a silent no-op.
fn click(page: &Entity<PlaybackPage>, selector: &'static str, cx: &mut VisualTestContext) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is rendered"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
    let _ = page;
}

#[gpui::test]
fn every_candidate_names_the_site_it_came_from(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    load_candidates(&page, Some(11), cx);
    open_panel(&page, cx);
    // A candidate with a source is labelled; one without stays unlabelled
    // instead of borrowing a neighbour's site.
    assert!(
        cx.debug_bounds("playback-danmaku-match-source-11")
            .is_some(),
        "the dandanplay candidate names its source"
    );
    assert!(
        cx.debug_bounds("playback-danmaku-match-source-12")
            .is_some(),
        "the bilibili candidate names its source"
    );
    assert!(
        cx.debug_bounds("playback-danmaku-match-source-13")
            .is_none(),
        "a candidate without a source shows no badge"
    );
    assert!(
        cx.debug_bounds("playback-danmaku-sources").is_some(),
        "the list header counts the sources"
    );
}

#[gpui::test]
fn the_font_row_picks_a_family_without_typing(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    apply(&page, overlay_shown(), cx);
    open_panel(&page, cx);
    // Every preset is offered as a pill; the default is the one marked active.
    for preset in FONT_FAMILIES.iter() {
        assert!(
            cx.debug_bounds(preset.id).is_some(),
            "{} must be offered",
            preset.id
        );
    }
    assert_eq!(
        page.read_with(cx, |_, cx| DanmakuSettings::get(cx).font_family),
        DEFAULT_FONT_FAMILY
    );

    click(&page, FONT_FAMILIES[2].id, cx);
    assert_eq!(
        page.read_with(cx, |_, cx| DanmakuSettings::get(cx).font_family),
        FONT_FAMILIES[2].name,
        "picking a pill stores its family"
    );
}

#[gpui::test]
fn the_font_size_stepper_moves_half_a_base_pixel_per_press(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    apply(&page, overlay_shown(), cx);
    open_panel(&page, cx);
    assert!(
        (page.read_with(cx, |_, cx| DanmakuSettings::get(cx).font_size_px) - DEFAULT_FONT_SIZE_PX)
            .abs()
            < f32::EPSILON,
        "the panel starts on the default size"
    );
    click(&page, "playback-danmaku-size-up", cx);
    assert!(
        (page.read_with(cx, |_, cx| DanmakuSettings::get(cx).font_size_px)
            - (DEFAULT_FONT_SIZE_PX + FONT_SIZE_STEP_PX))
            .abs()
            < 1.0e-6,
        "one press is one half-base-pixel step, not a jump to the next preset"
    );
    click(&page, "playback-danmaku-size-down", cx);
    click(&page, "playback-danmaku-size-down", cx);
    assert!(
        (page.read_with(cx, |_, cx| DanmakuSettings::get(cx).font_size_px)
            - (DEFAULT_FONT_SIZE_PX - FONT_SIZE_STEP_PX))
            .abs()
            < 1.0e-6,
        "two presses down land two steps below the default"
    );
}

#[gpui::test]
fn searching_the_playing_title_still_starts_a_candidate_search(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    apply(&page, overlay_shown(), cx);
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.danmaku_title = page.title.to_string();
            page.danmaku_query = page.title.to_string();
            page.danmaku.matches_loaded(candidates(), Some(11));
            page.submit_danmaku_query(cx);
        });
    });
    page.read_with(cx, |page, _| {
        assert!(
            page.danmaku.is_loading(),
            "a manual search on the playing title must not be swallowed"
        );
        assert_eq!(
            page.danmaku.hint(),
            None,
            "the old 'edit the title to search' hint must not block recovery"
        );
    });
}

#[gpui::test]
fn searching_keeps_the_loaded_comments_on_screen(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    apply(&page, overlay_shown(), cx);
    let track = DanmakuTrack::new(comments(), Some("A - 2".into())).with_episode_id(Some(12));
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.danmaku_query = "A".into();
            page.danmaku.loaded_selection(candidates(), 12, track);
            page.submit_danmaku_query(cx);
        });
    });
    page.read_with(cx, |page, _| {
        assert!(page.danmaku.is_loading());
        assert_eq!(
            page.danmaku.track().map(DanmakuTrack::len),
            Some(3),
            "searching must not take the loaded comments off screen"
        );
        assert_eq!(
            page.danmaku.track().and_then(DanmakuTrack::episode_id),
            Some(12)
        );
        assert_eq!(page.danmaku.matches().len(), 3);
        assert_eq!(
            page.danmaku.selected(),
            Some(12),
            "the playing candidate stays marked while a search runs"
        );
    });
}

#[gpui::test]
fn picking_the_already_loaded_candidate_does_not_reload_it(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    apply(&page, overlay_shown(), cx);
    let track = DanmakuTrack::new(comments(), Some("A - 2".into())).with_episode_id(Some(12));
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.danmaku.loaded_selection(candidates(), 12, track);
            page.select_danmaku_match(12, cx);
        });
    });
    page.read_with(cx, |page, _| {
        assert!(
            !page.danmaku.is_loading(),
            "the same candidate is already loaded"
        );
        assert_eq!(
            page.danmaku.track().and_then(DanmakuTrack::episode_id),
            Some(12)
        );
        assert_eq!(page.danmaku.matches().len(), 3);
    });

    cx.update(|_, cx| {
        page.update(cx, |page, cx| page.select_danmaku_match(11, cx));
    });
    page.read_with(cx, |page, _| {
        assert!(
            page.danmaku.is_loading(),
            "picking a different source reloads the comments"
        );
        assert!(page.danmaku.track().is_none());
    });
}

#[gpui::test]
fn automatic_matching_uses_the_real_file_name(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    apply(&page, overlay_shown(), cx);
    cx.update(|_, cx| {
        page.update(cx, |page, cx| {
            page.title = "Series S1E5: Episode".into();
            page.danmaku_file_name = Some("Series - S02E05 - 537.3M.strm".into());
            page.begin_danmaku_load(cx);
        });
    });
    page.read_with(cx, |page, _| {
        assert!(page.danmaku.is_loading());
        assert_eq!(
            page.danmaku_title, "Series - S02E05 - 537.3M.strm",
            "the matcher must receive the file name other players send"
        );
    });
}

#[gpui::test]
fn bold_and_outline_buttons_flip_the_panel_settings(cx: &mut TestAppContext) {
    let (page, cx) = playback_window(cx);
    apply(&page, overlay_shown(), cx);
    open_panel(&page, cx);
    assert!(cx.debug_bounds("playback-danmaku-bold").is_some());
    assert!(cx.debug_bounds("playback-danmaku-outline").is_some());
    let initial = page.read_with(cx, |_, cx| DanmakuSettings::get(cx));
    assert!(initial.bold, "bold starts on after the clarity pass");
    assert!(!initial.outline, "outline starts off");

    click(&page, "playback-danmaku-bold", cx);
    assert!(
        !page.read_with(cx, |_, cx| DanmakuSettings::get(cx).bold),
        "the bold pill toggles the bold flag"
    );
    click(&page, "playback-danmaku-outline", cx);
    assert!(
        page.read_with(cx, |_, cx| DanmakuSettings::get(cx).outline),
        "the outline pill toggles the outline flag"
    );
}
