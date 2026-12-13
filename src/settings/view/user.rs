//! User-facing preferences. Advanced cache tuning stays in the development dialog.
use super::controls::{
    DANMAKU_AREA_DESCRIPTION, DANMAKU_AREA_LABEL, DANMAKU_ENABLED_DESCRIPTION,
    DANMAKU_ENABLED_LABEL, DANMAKU_ENDPOINT_DESCRIPTION, DANMAKU_ENDPOINT_LABEL,
    DANMAKU_FONT_FAMILY_DESCRIPTION, DANMAKU_FONT_FAMILY_LABEL, DANMAKU_FONT_SCALE_DESCRIPTION,
    DANMAKU_FONT_SCALE_LABEL, DANMAKU_OPACITY_DESCRIPTION, DANMAKU_OPACITY_LABEL,
    DANMAKU_SPEED_DESCRIPTION, DANMAKU_SPEED_LABEL, DANMAKU_TOKEN_DESCRIPTION, DANMAKU_TOKEN_LABEL,
    PLAYBACK_DEBUG_LOG_DESCRIPTION, PLAYBACK_DEBUG_LOG_LABEL, SUBTITLE_BACKGROUND_DESCRIPTION,
    SUBTITLE_BACKGROUND_LABEL, SUBTITLE_OUTLINE_DESCRIPTION, SUBTITLE_OUTLINE_LABEL,
    SUBTITLE_SCALE_DESCRIPTION, SUBTITLE_SCALE_LABEL, SUBTITLE_TEXT_COLOR_DESCRIPTION,
    SUBTITLE_TEXT_COLOR_LABEL, USER_HARDWARE_DECODE_DESCRIPTION, app_language_selector,
    danmaku_area_selector, danmaku_font_family_selector, danmaku_font_scale_selector,
    danmaku_opacity_selector, danmaku_speed_selector, danmaku_text_control, danmaku_text_input,
    disk_cache_capacity_control, disk_cache_capacity_input, hardware_decode_selector,
    playback_log_location, settings_category_button, settings_sidebar,
    subtitle_background_selector, subtitle_outline_selector, subtitle_scale_selector,
    subtitle_text_color_selector, track_language_selector,
};
use super::dialog::SettingsChanged;
use crate::ui::{
    dropdown::{DropdownState, selector_row},
    toggle::toggle_switch,
};

#[cfg(test)]
use crate::media::PlaybackLanguagePreferences;
#[cfg(test)]
use tiny_playback::PlaybackCacheConfig;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, StatefulInteractiveElement, Styled, Window, div, point,
    px, relative,
};

use crate::{
    app::window_corner_radii,
    danmaku::{DanmakuArea, DanmakuFontScale, DanmakuOpacity, DanmakuSpeed},
    media::{SubtitleBackground, SubtitleOutline, SubtitleTextColor, TrackLanguage},
    theme::{self, ColorTheme},
};
use tiny_playback::HardwareDecodeMode;

use crate::settings::{
    AppLanguage, NumericSetting, SettingsCategory, SettingsController, SettingsIntent,
    SettingsMode, SettingsSnapshot, ToggleSetting, memory_budget::MemoryBudget,
};
use crate::ui::{editor::Editor, scrollbar::Scrollbar};

pub(crate) struct UserSettingsDialogState {
    controller: SettingsController,
    dropdown: Entity<DropdownState>,
    disk_cache_gib: Entity<Editor>,
    danmaku_endpoint: Entity<Editor>,
    danmaku_token: Entity<Editor>,
    scroll_handle: ScrollHandle,
}

impl EventEmitter<SettingsChanged> for UserSettingsDialogState {}

impl UserSettingsDialogState {
    pub(crate) fn new(snapshot: SettingsSnapshot, cx: &mut Context<Self>) -> Self {
        let config = snapshot.playback.clone().normalized();
        let danmaku = snapshot.danmaku.clone().normalized();
        cx.on_release(|dialog, _| {
            dialog.controller.dispatch(SettingsIntent::Close);
        })
        .detach();
        let danmaku_endpoint = danmaku_text_input(
            "http://127.0.0.1:9321",
            &danmaku.api_base,
            256,
            |this, input, cx| this.dispatch(SettingsIntent::DanmakuEndpoint(input), cx),
            cx,
        );
        let danmaku_token = danmaku_text_input(
            "访问令牌（可为空）",
            &danmaku.api_token,
            128,
            |this, input, cx| this.dispatch(SettingsIntent::DanmakuToken(input), cx),
            cx,
        );
        Self {
            controller: SettingsController::from_snapshot(snapshot, SettingsMode::User),
            disk_cache_gib: disk_cache_capacity_input(
                config.disk_cache_max_bytes,
                |this, input, cx| {
                    this.dispatch(
                        SettingsIntent::EditNumber {
                            field: NumericSetting::DiskCacheGib,
                            input,
                        },
                        cx,
                    )
                },
                cx,
            ),
            danmaku_endpoint,
            danmaku_token,
            dropdown: cx.new(DropdownState::new),
            scroll_handle: ScrollHandle::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn playback_config(&self) -> PlaybackCacheConfig {
        self.controller.view_model().config.clone()
    }
    #[cfg(test)]
    pub(crate) fn color_theme(&self) -> ColorTheme {
        self.controller.view_model().color_theme
    }
    #[cfg(test)]
    pub(crate) fn track_languages(&self) -> PlaybackLanguagePreferences {
        self.controller.view_model().track_languages
    }
    pub(crate) fn snapshot(&self) -> SettingsSnapshot {
        self.controller.snapshot()
    }

    pub(crate) fn restore_playback_debug_log(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.controller
            .dispatch(SettingsIntent::PlaybackDebugLog(enabled));
        cx.notify();
    }

    fn dispatch(&mut self, intent: SettingsIntent, cx: &mut Context<Self>) {
        let change = self.controller.dispatch(intent);
        if let Some(language) = change.app_language {
            language.apply(cx);
        }
        if let Some(selection) = change.theme {
            theme::set(selection, cx);
            self.controller
                .finish_theme_selection(theme::get(cx).selection);
        }
        if let Some(languages) = change.languages {
            languages.apply(cx);
        }
        if let Some(appearance) = change.subtitle_appearance {
            appearance.apply_appearance(cx);
        }
        if let Some(danmaku) = change.danmaku {
            danmaku.apply(cx);
        }
        if change.persist {
            cx.emit(SettingsChanged);
        }
        if change.view_changed {
            cx.notify();
        }
    }
    fn select_theme(&mut self, selection: ColorTheme, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::Theme(selection), cx);
    }
    fn select_app_language(&mut self, language: AppLanguage, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::AppLanguage(language), cx);
    }
    fn select_language(&mut self, language: TrackLanguage, audio: bool, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::Language { language, audio }, cx);
    }
    fn select_memory_budget(&mut self, budget: Option<MemoryBudget>, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::MemoryBudget(budget), cx);
    }
    fn select_hardware_decode(&mut self, mode: HardwareDecodeMode, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::HardwareDecode(mode), cx);
    }

    fn select_subtitle_text_color(&mut self, color: SubtitleTextColor, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::SubtitleTextColor(color), cx);
    }

    fn select_subtitle_outline(&mut self, outline: SubtitleOutline, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::SubtitleOutline(outline), cx);
    }

    fn select_subtitle_background(
        &mut self,
        background: SubtitleBackground,
        cx: &mut Context<Self>,
    ) {
        self.dispatch(SettingsIntent::SubtitleBackground(background), cx);
    }
    fn toggle_disk_cache(&mut self, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::Toggle(ToggleSetting::DiskCache), cx);
    }

    fn select_danmaku_opacity(&mut self, opacity: DanmakuOpacity, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::DanmakuOpacity(opacity), cx);
    }

    fn select_danmaku_speed(&mut self, speed: DanmakuSpeed, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::DanmakuSpeed(speed), cx);
    }

    fn select_danmaku_font_family(&mut self, family: String, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::DanmakuFontFamily(family), cx);
    }

    fn select_danmaku_font_scale(&mut self, scale: DanmakuFontScale, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::DanmakuFontScale(scale), cx);
    }

    fn select_danmaku_area(&mut self, area: DanmakuArea, cx: &mut Context<Self>) {
        self.dispatch(SettingsIntent::DanmakuArea(area), cx);
    }

    fn toggle_danmaku(&mut self, cx: &mut Context<Self>) {
        let enabled = self.controller.view_model().danmaku.enabled;
        self.dispatch(SettingsIntent::DanmakuEnabled(!enabled), cx);
    }

    fn language_control(&self, audio: bool, cx: &Context<Self>) -> impl IntoElement {
        let dialog = cx.entity();
        track_language_selector(
            if audio {
                ("audio-language-dropdown", "音轨语言")
            } else {
                ("subtitle-language-dropdown", "字幕语言")
            },
            self.dropdown.clone(),
            if audio {
                self.controller.view_model().track_languages.audio
            } else {
                self.controller.view_model().track_languages.subtitle
            },
            move |language, cx| {
                dialog.update(cx, |dialog, cx| dialog.select_language(language, audio, cx))
            },
        )
    }

    fn render_preferences(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = theme::get(cx);
        let budget = MemoryBudget::current(self.controller.view_model().config);
        let theme_dialog = cx.entity();
        let language_dialog = cx.entity();
        let budget_dialog = cx.entity();
        let disk_dialog = cx.entity();
        let decode_dialog = cx.entity();
        let scale_dialog = cx.entity();
        let color_dialog = cx.entity();
        let outline_dialog = cx.entity();
        let background_dialog = cx.entity();
        let logging_dialog = cx.entity();
        let danmaku_dialog = cx.entity();
        let danmaku_opacity_dialog = cx.entity();
        let danmaku_speed_dialog = cx.entity();
        let danmaku_scale_dialog = cx.entity();
        let danmaku_area_dialog = cx.entity();
        let danmaku_font_dialog = cx.entity();
        let logging_enabled = self.controller.view_model().playback_debug_log;
        let danmaku_enabled = self.controller.view_model().danmaku.enabled;
        let content = div().flex().flex_col().min_w_0().pb_6().child(
            div()
                .mt_2()
                .mb_3()
                .text_base()
                .text_color(theme.foreground)
                .child(crate::i18n::tr(
                    self.controller.view_model().category.title(),
                    cx,
                )),
        );
        match self.controller.view_model().category {
            SettingsCategory::Cache | SettingsCategory::Readahead => unreachable!("development category in user settings"),
            SettingsCategory::General => content.child(section("界面", cx).child(setting_row(
                "user-setting-app-language",
                "语言",
                "应用界面语言",
                app_language_selector(
                    self.dropdown.clone(),
                    self.controller.view_model().app_language,
                    move |language, cx| {
                        language_dialog.update(cx, |dialog, cx| dialog.select_app_language(language, cx))
                    },
                ),
                cx,
            ))
            .child(section("播放诊断", cx).mt_5()
                .child(setting_row(
                    "user-setting-playback-debug-log",
                    PLAYBACK_DEBUG_LOG_LABEL,
                    PLAYBACK_DEBUG_LOG_DESCRIPTION,
                    toggle_switch(PLAYBACK_DEBUG_LOG_LABEL, logging_enabled, move |cx| {
                        logging_dialog.update(cx, |dialog, cx| dialog.dispatch(SettingsIntent::PlaybackDebugLog(!logging_enabled), cx))
                    }, cx),
                    cx,
                ))
                .child(setting_row(
                    "user-setting-playback-debug-log-path",
                    "日志文件",
                    "每次播放开始时覆盖重写，关闭开关后保留日志。",
                    playback_log_location(cx),
                    cx,
                )))),
            SettingsCategory::About => super::about::render_about(cx),
            SettingsCategory::Appearance => content.child(section("主题", cx).child(setting_row(
                "user-setting-theme",
                "颜色主题",
                "选择你喜欢的明暗与配色，立即生效。",
                selector_row(
                    ("color-theme-dropdown", "颜色主题"),
                    self.dropdown.clone(),
                    ColorTheme::ALL.map(|selection| (selection.id(), selection.name(), selection)),
                    self.controller.view_model().color_theme,
                    move |selection, cx| {
                        theme_dialog.update(cx, |dialog, cx| dialog.select_theme(selection, cx))
                    },
                ),
                cx,
            ))),
            SettingsCategory::Playback => content
                .child(
                    section("首选语言", cx)
                        .child(setting_row(
                            "user-setting-audio",
                            "音轨语言",
                            "播放时优先选择此语言；Default 或无匹配时使用默认音轨。",
                            self.language_control(true, cx),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-subtitle",
                            "字幕语言",
                            "播放时优先选择此语言；Default 或无匹配时使用默认字幕，可在详情页手动选择。",
                            self.language_control(false, cx),
                            cx,
                        ))
                )
                .child(section("视频解码", cx).mt_5().child(setting_row(
                    "user-setting-hardware-decode",
                    "硬件解码",
                    USER_HARDWARE_DECODE_DESCRIPTION,
                    hardware_decode_selector(
                        self.dropdown.clone(),
                        SettingsMode::User,
                        self.controller.view_model().config.hardware_decode,
                        move |mode, cx| {
                            decode_dialog
                                .update(cx, |dialog, cx| dialog.select_hardware_decode(mode, cx))
                        },
                    ),
                    cx,
                )))
                .child(
                    section("字幕样式", cx)
                        .mt_5()
                        .child(setting_row(
                            "user-setting-subtitle-scale",
                            SUBTITLE_SCALE_LABEL,
                            SUBTITLE_SCALE_DESCRIPTION,
                            subtitle_scale_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().config.subtitle_scale,
                                move |scale, cx| {
                                    scale_dialog.update(cx, |dialog, cx| {
                                        dialog.dispatch(SettingsIntent::SubtitleScale(scale), cx)
                                    })
                                },
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-subtitle-color",
                            SUBTITLE_TEXT_COLOR_LABEL,
                            SUBTITLE_TEXT_COLOR_DESCRIPTION,
                            subtitle_text_color_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().subtitle_appearance.text_color,
                                move |color, cx| {
                                    color_dialog.update(cx, |dialog, cx| {
                                        dialog.select_subtitle_text_color(color, cx)
                                    })
                                },
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-subtitle-outline",
                            SUBTITLE_OUTLINE_LABEL,
                            SUBTITLE_OUTLINE_DESCRIPTION,
                            subtitle_outline_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().subtitle_appearance.outline,
                                move |outline, cx| {
                                    outline_dialog.update(cx, |dialog, cx| {
                                        dialog.select_subtitle_outline(outline, cx)
                                    })
                                },
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-subtitle-background",
                            SUBTITLE_BACKGROUND_LABEL,
                            SUBTITLE_BACKGROUND_DESCRIPTION,
                            subtitle_background_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().subtitle_appearance.background,
                                move |background, cx| {
                                    background_dialog.update(cx, |dialog, cx| {
                                        dialog.select_subtitle_background(background, cx)
                                    })
                                },
                            ),
                            cx,
                        )),
                ),
            SettingsCategory::Danmaku => content
                .child(
                    section("弹幕服务", cx)
                        .child(setting_row(
                            "user-setting-danmaku-enabled",
                            DANMAKU_ENABLED_LABEL,
                            DANMAKU_ENABLED_DESCRIPTION,
                            toggle_switch(
                                DANMAKU_ENABLED_LABEL,
                                danmaku_enabled,
                                move |cx| {
                                    danmaku_dialog
                                        .update(cx, |dialog, cx| dialog.toggle_danmaku(cx))
                                },
                                cx,
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-danmaku-endpoint",
                            DANMAKU_ENDPOINT_LABEL,
                            DANMAKU_ENDPOINT_DESCRIPTION,
                            danmaku_text_control(
                                "danmaku-endpoint-input",
                                self.danmaku_endpoint.clone(),
                                320.0,
                                cx,
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-danmaku-token",
                            DANMAKU_TOKEN_LABEL,
                            DANMAKU_TOKEN_DESCRIPTION,
                            danmaku_text_control(
                                "danmaku-token-input",
                                self.danmaku_token.clone(),
                                200.0,
                                cx,
                            ),
                            cx,
                        )),
                )
                .child(
                    section("显示样式", cx)
                        .mt_5()
                        .child(setting_row(
                            "user-setting-danmaku-opacity",
                            DANMAKU_OPACITY_LABEL,
                            DANMAKU_OPACITY_DESCRIPTION,
                            danmaku_opacity_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().danmaku.opacity,
                                move |opacity, cx| {
                                    danmaku_opacity_dialog.update(cx, |dialog, cx| {
                                        dialog.select_danmaku_opacity(opacity, cx)
                                    })
                                },
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-danmaku-speed",
                            DANMAKU_SPEED_LABEL,
                            DANMAKU_SPEED_DESCRIPTION,
                            danmaku_speed_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().danmaku.speed,
                                move |speed, cx| {
                                    danmaku_speed_dialog.update(cx, |dialog, cx| {
                                        dialog.select_danmaku_speed(speed, cx)
                                    })
                                },
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-danmaku-font",
                            DANMAKU_FONT_FAMILY_LABEL,
                            DANMAKU_FONT_FAMILY_DESCRIPTION,
                            danmaku_font_family_selector(
                                self.dropdown.clone(),
                                &self.controller.view_model().danmaku.font_family,
                                move |family, cx| {
                                    danmaku_font_dialog.update(cx, |dialog, cx| {
                                        dialog.select_danmaku_font_family(family, cx)
                                    })
                                },
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-danmaku-scale",
                            DANMAKU_FONT_SCALE_LABEL,
                            DANMAKU_FONT_SCALE_DESCRIPTION,
                            danmaku_font_scale_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().danmaku.font_scale,
                                move |scale, cx| {
                                    danmaku_scale_dialog.update(cx, |dialog, cx| {
                                        dialog.select_danmaku_font_scale(scale, cx)
                                    })
                                },
                            ),
                            cx,
                        ))
                        .child(setting_row(
                            "user-setting-danmaku-area",
                            DANMAKU_AREA_LABEL,
                            DANMAKU_AREA_DESCRIPTION,
                            danmaku_area_selector(
                                self.dropdown.clone(),
                                self.controller.view_model().danmaku.area,
                                move |area, cx| {
                                    danmaku_area_dialog.update(cx, |dialog, cx| {
                                        dialog.select_danmaku_area(area, cx)
                                    })
                                },
                            ),
                            cx,
                        )),
                ),
            SettingsCategory::Memory => content.child(
                section("缓存容量", cx)
                    .child(setting_row(
                        "user-setting-memory-budget",
                        "内存预算",
                        if budget.is_some() { "设置缓存可使用的内存容量，自动分配预读和回看空间。" }
                        else { "当前使用自定义内存预算，选择容量后会调整缓存空间分配。" },
                        selector_row(
                            ("memory-budget-dropdown", "内存预算"),
                            self.dropdown.clone(),
                            MemoryBudget::ALL
                                .map(|budget| (budget.id(), budget.label(), Some(budget)))
                                .into_iter()
                                .chain(budget.is_none().then_some((
                                    "memory-budget-custom",
                                    "自定义",
                                    None,
                                ))),
                            budget,
                            move |budget, cx| {
                                budget_dialog
                                    .update(cx, |dialog, cx| dialog.select_memory_budget(budget, cx))
                            },
                        ),
                        cx,
                    )),
            ),
            SettingsCategory::Disk => content.child(section("存储与清理", cx)
                    .child(setting_row(
                        "user-setting-disk",
                        "启用磁盘缓存",
                        "将较远的数据存入磁盘，扩大预读和回看范围。",
                        toggle_switch("启用磁盘缓存", self.controller.view_model().config.disk_cache,
                            move |cx| disk_dialog.update(cx, |dialog, cx| dialog.toggle_disk_cache(cx)), cx),
                        cx,
                    ))
                    .child(setting_row("user-setting-disk-limit", "磁盘缓存上限", "限制磁盘缓存使用的空间。",
                        disk_cache_capacity_control(self.disk_cache_gib.clone(), self.controller.view_model().config.disk_cache_max_bytes), cx))),
        }
    }

    fn render_sidebar(
        &self,
        bottom_left_radius: gpui::Pixels,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        settings_sidebar(bottom_left_radius, cx).child(div().flex().flex_col().gap_1().children(
            SettingsCategory::USER.map(|category| {
                let dialog = cx.entity();
                settings_category_button(
                    category.title(),
                    self.controller.view_model().category == category,
                    cx,
                )
                .on_click(move |_, window, cx| {
                    dialog.update(cx, |dialog, cx| {
                        window.blur(cx);
                        dialog.dispatch(SettingsIntent::Category(category), cx);
                        dialog.dropdown.update(cx, |state, cx| state.close(cx));
                        dialog.scroll_handle.set_offset(point(px(0.0), px(0.0)));
                        cx.notify();
                    })
                })
            }),
        ))
    }
}

impl Render for UserSettingsDialogState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dropdown = self.dropdown.clone();
        div()
            .id("user-settings-panel")
            .debug_selector(|| "user-settings-panel".into())
            .flex()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .child(self.render_sidebar(window_corner_radii(window, cx).bottom_left, cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        div()
                            .id("user-settings-scroll")
                            .size_full()
                            .px_8()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .on_scroll_wheel(move |_, _, cx| {
                                dropdown.update(cx, |state, cx| state.close(cx))
                            })
                            .child(self.render_preferences(cx)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .left_0()
                            .child(Scrollbar::vertical(&self.scroll_handle).right_inset(px(4.0))),
                    ),
            )
    }
}

fn section(title: &'static str, cx: &App) -> gpui::Div {
    let theme = theme::get(cx);
    div().flex().flex_col().child(
        div()
            .pb_2()
            .border_b_1()
            .border_color(theme.title_bar_border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(crate::i18n::tr(title, cx)),
    )
}

fn setting_row(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    control: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    let theme = theme::get(cx);
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex()
        .items_center()
        .justify_between()
        .min_w_0()
        .gap_5()
        .py_3()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(crate::i18n::tr(title, cx)),
                )
                .child(
                    div()
                        .text_xs()
                        .line_height(relative(1.5))
                        .text_color(theme.muted_foreground)
                        .child(crate::i18n::tr(description, cx)),
                ),
        )
        .child(div().flex_shrink_0().child(control))
}

#[cfg(test)]
mod interaction_tests;
