//! In-player danmaku panel: the button on the controls bar and the popover it
//! opens.
//!
//! The panel is the only place a user can fix a wrong match, so it stays
//! deliberately manual: search uses the text in the box (seeded with the
//! playing title), every candidate can be switched to, and the display
//! preferences (size, lanes, speed, opacity, area) are stepped with buttons
//! that write straight into the global settings.

use super::fullscreen::PLAYBACK_BACK_BUTTON_OFFSET_PX;
use super::*;
use crate::danmaku::{DanmakuMatch, DanmakuSettings, FONT_FAMILIES, FontFamilyPreset};
use crate::ui::editor::{Editor, EditorEvent};
use gpui::{AnyElement, App, Entity, MouseDownEvent, Window};

/// Debug selector of the controls-bar button.
pub(super) const DANMAKU_BUTTON_ID: &str = "playback-danmaku-button";
/// Debug selector of the popover root.
pub(super) const DANMAKU_PANEL_ID: &str = "playback-danmaku-panel";
/// Debug selector of the search field.
pub(super) const DANMAKU_SEARCH_ID: &str = "playback-danmaku-search";

/// Panel width in pixels.
const PANEL_WIDTH_PX: f32 = 384.0;
/// Height cap of the candidate list, in pixels. The list itself scrolls, so the
/// cap only keeps a long match list from pushing the steppers off screen.
const MATCH_LIST_MAX_HEIGHT_PX: f32 = 168.0;

impl PlaybackPage {
    /// Toggle the popover, keeping the other overlays mutually exclusive.
    pub(super) fn toggle_danmaku_panel(&mut self, cx: &mut Context<Self>) {
        self.toggle_overlay(PlaybackOverlay::Danmaku, cx);
    }

    /// Single entry point for every button in the panel and its controls-bar
    /// trigger. Keeping the dispatch id-based lets the buttons stay plain
    /// closures that only own a handle to the page.
    pub(super) fn dispatch_danmaku_button(&mut self, id: &str, cx: &mut Context<Self>) {
        match id {
            "playback-danmaku-submit" => self.submit_danmaku_query(cx),
            "playback-danmaku-reset" => self.reset_danmaku_query(cx),
            "playback-danmaku-close" => self.toggle_danmaku_panel(cx),
            "playback-danmaku-toggle" => {
                self.adjust_danmaku(DanmakuSettings::toggling_player_visible, cx);
            }
            "playback-danmaku-bold" => {
                self.adjust_danmaku(DanmakuSettings::toggling_bold, cx);
            }
            "playback-danmaku-outline" => {
                self.adjust_danmaku(DanmakuSettings::toggling_outline, cx);
            }
            _ => {}
        }
    }

    /// Search for the title typed into the panel.
    ///
    /// Manual search is the recovery path for a wrong automatic match, so it
    /// always asks for candidates even when the text matches what is already
    /// playing. Picking a candidate remains a separate click.
    pub(super) fn submit_danmaku_query(&mut self, cx: &mut Context<Self>) {
        let query = self.danmaku_query.trim().to_string();
        self.search_danmaku(&query, cx);
    }

    /// Reset the search box to the title being played and match it again.
    pub(super) fn reset_danmaku_query(&mut self, cx: &mut Context<Self>) {
        let title = self.title.to_string();
        self.danmaku_query = title.clone();
        if let Some(editor) = self.danmaku_editor.clone() {
            editor.update(cx, |editor, cx| editor.set_value(title, cx));
        }
        self.begin_danmaku_load(cx);
    }

    /// Lazily create the search editor, which needs a window for its input.
    fn ensure_danmaku_editor(&mut self, cx: &mut Context<Self>) {
        if self.danmaku_editor.is_some() {
            return;
        }
        let initial = self.danmaku_query.clone();
        let entity = cx.new(|cx| {
            Editor::new("搜索番剧或关键词，例如：片名 01", cx)
                .search()
                .default_value(initial)
        });
        cx.subscribe(&entity, |page, editor, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::Changed) {
                page.danmaku_query = editor.read(cx).value().to_string();
            }
            if matches!(event, EditorEvent::Submitted) {
                page.submit_danmaku_query(cx);
            }
        })
        .detach();
        self.danmaku_editor = Some(entity);
    }

    /// Focus the search box so typing reaches it. The playback page puts the
    /// focus back on its root handle every frame, so this has to run after the
    /// editor was attached and be repeated when the user asks for it.
    pub(super) fn focus_danmaku_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.danmaku_editor.clone() else {
            return;
        };
        let handle = editor.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub(super) fn adjust_danmaku(
        &mut self,
        edit: impl FnOnce(DanmakuSettings) -> DanmakuSettings,
        cx: &mut Context<Self>,
    ) {
        let settings = edit(DanmakuSettings::get(cx)).normalized();
        self.apply_danmaku_settings(settings, cx);
    }

    pub(super) fn render_danmaku_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let had_editor = self.danmaku_editor.is_some();
        self.ensure_danmaku_editor(cx);
        if !had_editor {
            // First frame after the search box appeared: give it the keyboard
            // so clicking the danmaku button is enough to start typing.
            self.focus_danmaku_search(window, cx);
        }
        let theme = crate::theme::get(cx);
        let settings = DanmakuSettings::get(cx);
        // Measured against the real video box: once playback is running the
        // panel shows the exact pixel size the overlay paints with, otherwise
        // it shows the stored base size.
        self.danmaku_preview_font_size = Some(current_overlay_font_size(self, cx));
        let font_size_px = self
            .danmaku_preview_font_size
            .unwrap_or(settings.font_size_px);
        let entity = cx.entity();
        let title = render_panel_title(font_size_px, settings.lane_limit(), theme);
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(title)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(panel_button(
                        entity.clone(),
                        theme,
                        "playback-danmaku-toggle",
                        if settings.player_visible {
                            "隐藏"
                        } else {
                            "显示"
                        },
                        settings.player_visible,
                        |_, _, _| {},
                    ))
                    .child(panel_button(
                        entity.clone(),
                        theme,
                        "playback-danmaku-close",
                        "关闭",
                        false,
                        |_, _, _| {},
                    )),
            );

        let mut panel = div()
            .id(DANMAKU_PANEL_ID)
            .debug_selector(|| DANMAKU_PANEL_ID.to_string())
            .absolute()
            .right(px(PLAYBACK_BACK_BUTTON_OFFSET_PX))
            .bottom(px(PLAYBACK_BACK_BUTTON_OFFSET_PX))
            .w(px(PANEL_WIDTH_PX))
            .max_h(px(560.0))
            .overflow_hidden()
            .rounded_lg()
            .border_1()
            .border_color(theme.input_border)
            .bg(theme.dialog_background)
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header);

        if let Some(status) = self.render_danmaku_status(cx) {
            panel = panel.child(status);
        }

        panel = panel.child(self.render_danmaku_search_row(cx));

        if let Some(list) = self.render_danmaku_matches(cx) {
            panel = panel.child(list);
        }

        let steps = div()
            .mt_1()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.render_step_row(
                "字号",
                format!("{font_size_px:.1} px"),
                DanmakuAdjust::FontSize,
                cx,
            ))
            .child(self.render_font_row(&settings, cx))
            .child(self.render_toggle_row("加粗", "playback-danmaku-bold", settings.bold, cx))
            .child(self.render_toggle_row("描边", "playback-danmaku-outline", settings.outline, cx))
            .child(self.render_step_row(
                "显示行数",
                format!("{} 行", settings.lane_limit()),
                DanmakuAdjust::Lanes,
                cx,
            ))
            .child(self.render_step_row(
                "速度",
                settings.speed.name().to_string(),
                DanmakuAdjust::Speed,
                cx,
            ))
            .child(self.render_step_row(
                "不透明度",
                settings.opacity.name().to_string(),
                DanmakuAdjust::Opacity,
                cx,
            ))
            .child(self.render_step_row(
                "显示区域",
                settings.area.name().to_string(),
                DanmakuAdjust::Area,
                cx,
            ));

        panel
            .child(
                div()
                    .id("playback-danmaku-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(steps),
            )
            .into_any_element()
    }

    fn render_danmaku_status(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let settings = DanmakuSettings::get(cx);
        let theme = crate::theme::get(cx);
        let (message, warning) = if !settings.enabled {
            ("弹幕总开关未开启，请到 设置 → 弹幕 打开".to_string(), true)
        } else if self.danmaku.is_loading() {
            match self.danmaku.track() {
                Some(track) if !track.is_empty() => {
                    (format!("已载入 {} 条，正在搜索候选…", track.len()), false)
                }
                _ => ("正在匹配弹幕…".to_string(), false),
            }
        } else if let Some(error) = self.danmaku.error() {
            (error.to_string(), true)
        } else if let Some(hint) = self.danmaku.hint() {
            // A search that found candidates but loaded nothing is a step to
            // take, not a failure: keep the colour neutral.
            (hint.to_string(), false)
        } else {
            match self.danmaku.track() {
                Some(track) if track.is_empty() => ("这条视频没有弹幕".to_string(), false),
                Some(track) => (
                    format!(
                        "已载入 {} 条{}",
                        track.len(),
                        track
                            .source_title()
                            .map(|title| format!(" · {title}"))
                            .unwrap_or_default()
                    ),
                    false,
                ),
                // Matches but no track: the overlay was hidden and shown again,
                // or the candidate has not been loaded yet. Say so instead of a
                // bare "no match" while the list below already shows rows.
                None if !self.danmaku.matches().is_empty() => (
                    format!(
                        "匹配到 {} 个候选，点下面任意一条载入弹幕",
                        self.danmaku.matches().len()
                    ),
                    false,
                ),
                None => ("还没有匹配到弹幕".to_string(), false),
            }
        };
        Some(
            div()
                .debug_selector(|| "playback-danmaku-status".to_string())
                .text_xs()
                .text_color(if warning {
                    theme.error
                } else {
                    theme.muted_foreground
                })
                .child(message)
                .into_any_element(),
        )
    }

    fn render_danmaku_search_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = crate::theme::get(cx);
        let entity = cx.entity();
        // Clicking the field hands the keyboard back to it, because the playback
        // page re-grabs focus for its own shortcuts. The editor takes focus
        // itself on a press, so this row must not put anything on top of it: a
        // transparent `inset_0` layer used to cover the whole field and swallow
        // the editor's own clear button along with every click on it.
        let focus_on_click = {
            let focus_page = entity.clone();
            move |_: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                focus_page.update(cx, |page, cx| page.focus_danmaku_search(window, cx));
            }
        };
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .debug_selector(|| DANMAKU_SEARCH_ID.to_string())
                    .flex_1()
                    .min_w_0()
                    .h(px(30.0))
                    .rounded_md()
                    .bg(theme.input_background)
                    .px_2()
                    .relative()
                    .when_some(self.danmaku_editor.clone(), |this, editor| {
                        this.child(editor)
                    }),
            )
            .child(panel_button(
                entity.clone(),
                theme,
                "playback-danmaku-submit",
                "搜索",
                true,
                focus_on_click.clone(),
            ))
            .child(panel_button(
                entity.clone(),
                theme,
                "playback-danmaku-reset",
                "重载",
                false,
                focus_on_click,
            ))
            .into_any_element()
    }

    fn render_danmaku_matches(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let matches = self.danmaku.matches().to_vec();
        if matches.is_empty() {
            return None;
        }
        let selected = self.danmaku.selected();
        let mut list = div()
            .id("playback-danmaku-match-list")
            .debug_selector(|| "playback-danmaku-matches".to_string())
            .max_h(px(MATCH_LIST_MAX_HEIGHT_PX))
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        // Every candidate stays reachable: no truncation, the list scrolls.
        for (index, candidate) in matches.iter().enumerate() {
            let is_selected = selected == Some(candidate.episode_id);
            list = list.child(self.render_match_row(index, candidate, is_selected, cx));
        }
        let mut container = div().flex().flex_col().gap_1();
        let mut sources: Vec<&str> = matches
            .iter()
            .map(DanmakuMatch::source_label)
            .filter(|source| !source.is_empty())
            .collect();
        sources.sort_unstable();
        sources.dedup();
        if !sources.is_empty() {
            // With several upstream sites the list holds the same episode more
            // than once, so the header says how many sites answered and each
            // row says which one it is.
            let summary = format!("{} 条候选，来自 {} 个来源", matches.len(), sources.len());
            let muted = crate::theme::get(cx).muted_foreground;
            container = container.child(
                div()
                    .debug_selector(|| "playback-danmaku-sources".to_string())
                    .text_xs()
                    .text_color(muted)
                    .child(summary),
            );
        }
        Some(container.child(list).into_any_element())
    }

    fn render_match_row(
        &self,
        index: usize,
        candidate: &DanmakuMatch,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::get(cx);
        let entity = cx.entity();
        let episode_id = candidate.episode_id;
        let title = candidate.title.clone();
        let source = candidate.source_label().to_string();
        div()
            .id(("playback-danmaku-match", index))
            .debug_selector(move || format!("playback-danmaku-match-episode-{episode_id}"))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .text_xs()
            .bg(if selected {
                theme.element_selected
            } else {
                theme.input_background
            })
            .hover(|this| this.bg(theme.secondary_hover))
            .on_mouse_down(MouseButton::Left, move |_, _, cx: &mut App| {
                cx.stop_propagation();
                entity.update(cx, |page, cx| page.select_danmaku_index(index, cx));
            })
            .child(
                // Zero-based ordinal so a pick maps 1:1 onto the candidate the
                // service returned, matching what the backend logs.
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child(format!("#{index}")),
            )
            .when(!source.is_empty(), |this| {
                this.child(
                    div()
                        .flex_none()
                        .debug_selector(move || {
                            format!("playback-danmaku-match-source-{episode_id}")
                        })
                        .rounded_sm()
                        .px_1()
                        .bg(theme.element_selected_hover)
                        .text_color(theme.muted_foreground)
                        .child(source),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_color(theme.foreground)
                    .child(title),
            )
            .when(selected, |this| {
                this.child(
                    div()
                        .flex_none()
                        .text_color(theme.accent_text)
                        .child("使用中"),
                )
            })
            .into_any_element()
    }

    /// One "label  ·  value" row for a stepped preference.
    fn render_step_row(
        &self,
        label: &'static str,
        value: String,
        adjust: DanmakuAdjust,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::get(cx);
        let entity = cx.entity();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .text_xs()
            .child(div().text_color(theme.muted_foreground).child(label))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(step_button(entity.clone(), theme, adjust, false))
                    .child(
                        div()
                            .min_w(px(64.0))
                            .text_center()
                            .text_color(theme.foreground)
                            .child(value),
                    )
                    .child(step_button(entity, theme, adjust, true)),
            )
            .into_any_element()
    }

    /// One "label  ·  开/关" row for a boolean preference.
    fn render_toggle_row(
        &self,
        label: &'static str,
        id: &'static str,
        active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::get(cx);
        let entity = cx.entity();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .text_xs()
            .child(div().text_color(theme.muted_foreground).child(label))
            .child(panel_button(
                entity,
                theme,
                id,
                if active { "开" } else { "关" },
                active,
                |_, _, _| {},
            ))
            .into_any_element()
    }

    /// Font family row: a label, the current face, and every preset as a pill.
    /// Picking instead of typing is the point: the family names the text system
    /// accepts are a fixed list, and a typo used to mean a silent fallback.
    fn render_font_row(&self, settings: &DanmakuSettings, cx: &mut Context<Self>) -> AnyElement {
        let theme = crate::theme::get(cx);
        let entity = cx.entity();
        let current = settings.font_family.clone();
        let mut presets = div().flex().flex_wrap().gap_1();
        for preset in FONT_FAMILIES.iter() {
            let selected = preset.name == current;
            let id = preset.id;
            let label = preset.label;
            let family = preset.name.to_string();
            let foreground = if selected {
                theme.accent_text
            } else {
                theme.foreground
            };
            let background = if selected {
                theme.element_selected
            } else {
                theme.input_background
            };
            let hover = theme.secondary_hover;
            presets = presets.child(
                div()
                    .id(id)
                    .debug_selector(move || id.to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(22.0))
                    .px_2()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(foreground)
                    .bg(background)
                    .hover(move |this| this.bg(hover))
                    .on_mouse_down(MouseButton::Left, {
                        let entity = entity.clone();
                        move |_, _, cx: &mut App| {
                            cx.stop_propagation();
                            entity.update(cx, |page, cx| {
                                page.adjust_danmaku(
                                    |settings| DanmakuSettings {
                                        font_family: family.clone(),
                                        ..settings
                                    },
                                    cx,
                                )
                            });
                        }
                    })
                    .child(label),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_color(theme.muted_foreground).child("字体"))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_color(theme.foreground)
                            .child(FontFamilyPreset::label_for(&current).to_string()),
                    ),
            )
            .child(presets)
            .into_any_element()
    }
}

/// Which preference a stepper row edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DanmakuAdjust {
    FontSize,
    Lanes,
    Speed,
    Opacity,
    Area,
}

impl DanmakuAdjust {
    /// Debug selector prefix shared by the two buttons of a row.
    fn id_prefix(self) -> &'static str {
        match self {
            Self::FontSize => "playback-danmaku-size",
            Self::Lanes => "playback-danmaku-lanes",
            Self::Speed => "playback-danmaku-speed",
            Self::Opacity => "playback-danmaku-opacity",
            Self::Area => "playback-danmaku-area",
        }
    }

    /// Apply the step to a settings value.
    fn apply(self, settings: DanmakuSettings, up: bool) -> DanmakuSettings {
        match self {
            Self::FontSize => settings.stepping_font_size(up),
            Self::Lanes => settings.stepping_lanes(up),
            Self::Speed => settings.stepping_speed(up),
            Self::Opacity => settings.stepping_opacity(up),
            Self::Area => settings.toggling_area(),
        }
    }
}

/// Header of the panel: the label plus the current display shape.
fn render_panel_title(size_px: f32, lanes: usize, theme: &crate::theme::TinyTheme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(div().text_sm().text_color(theme.foreground).child("弹幕"))
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .overflow_hidden()
                .child(format!("{size_px:.1}px · {lanes} 行")),
        )
        .into_any_element()
}

/// Font size in pixels the overlay paints with for the current video box,
/// falling back to the stored base size before the first frame is measured.
fn current_overlay_font_size(page: &PlaybackPage, cx: &gpui::App) -> f32 {
    page.danmaku_font_size(cx)
}

/// A small pill button. Buttons share one dispatcher so the panel stays a
/// pure function of the page state.
fn panel_button(
    entity: Entity<PlaybackPage>,
    theme: &crate::theme::TinyTheme,
    id: &'static str,
    label: &'static str,
    active: bool,
    after_click: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let tint = if active {
        theme.accent_text
    } else {
        theme.muted_foreground
    };
    let background = theme.input_background;
    let hover = theme.secondary_hover;
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .flex()
        .items_center()
        .justify_center()
        .h(px(24.0))
        .px_2()
        .rounded_md()
        .cursor_pointer()
        .text_xs()
        .text_color(tint)
        .bg(background)
        .hover(move |this| this.bg(hover))
        .on_mouse_down(MouseButton::Left, move |event, window, cx: &mut App| {
            cx.stop_propagation();
            entity.update(cx, |page, cx| page.dispatch_danmaku_button(id, cx));
            after_click(event, window, cx);
        })
        .child(label)
}

/// Stable debug selector for one stepper button.
fn panel_step_selector(prefix: &str, suffix: &str) -> String {
    format!("{prefix}-{suffix}")
}

/// A `-`/`+` stepper for one preference row.
fn step_button(
    entity: Entity<PlaybackPage>,
    theme: &crate::theme::TinyTheme,
    row: DanmakuAdjust,
    up: bool,
) -> impl IntoElement {
    let id_prefix = row.id_prefix();
    let suffix = if up { "up" } else { "down" };
    let glyph = if up { "+" } else { "-" };
    let foreground = theme.foreground;
    let background = theme.input_background;
    let hover = theme.secondary_hover;
    div()
        .id(gpui::ElementId::Name(
            format!("{id_prefix}-{suffix}").into(),
        ))
        .debug_selector(move || panel_step_selector(id_prefix, suffix))
        .flex()
        .items_center()
        .justify_center()
        .size(px(22.0))
        .rounded_sm()
        .cursor_pointer()
        .text_sm()
        .text_color(foreground)
        .bg(background)
        .hover(move |this| this.bg(hover))
        .on_mouse_down(MouseButton::Left, move |_, _, cx: &mut App| {
            cx.stop_propagation();
            entity.update(cx, |page, cx| {
                page.adjust_danmaku(|settings| row.apply(settings, up), cx)
            });
        })
        .child(glyph)
}
