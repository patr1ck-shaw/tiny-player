mod app;
mod app_metadata;
mod assets;
mod config;
mod danmaku;
mod effects;
pub mod emby;
mod home;
mod i18n;
mod images;
mod logging;
mod media;
mod observability;
mod persistence;
pub mod player;
mod search_history;
pub mod server;
mod settings;
mod storage;
mod theme;
mod ui;

use std::rc::Rc;

use app::TinyApp;
use app_metadata::APP_NAME;
use assets::ProjectAssets;
use gpui::{App, AppContext, Application, Bounds, Global, Platform, px, size};
use storage::ServerCache;
use ui::editor::Editor;

const DEFAULT_WINDOW_WIDTH: u32 = 1280;
const DEFAULT_WINDOW_HEIGHT: u32 = 800;
const MIN_WINDOW_WIDTH: u32 = 900;
const MIN_WINDOW_HEIGHT: u32 = 600;

struct TinyPlatform(Rc<dyn Platform>);

impl Global for TinyPlatform {}

pub(crate) fn hide_cursor_until_mouse_moves(cx: &App) {
    if cx.has_global::<TinyPlatform>() {
        cx.global::<TinyPlatform>()
            .0
            .hide_cursor_until_mouse_moves();
    }
}

pub fn run() {
    // First thing: a crash from here on leaves a file behind instead of a
    // window that vanishes without a trace.
    logging::install_panic_log();
    let _log_guard = logging::init();
    let platform = gpui_platform::current_platform(false);
    Application::with_platform(platform.clone())
        .with_assets(ProjectAssets::new())
        .run(move |cx| {
            // Subpixel (ClearType-style) text: the danmaku overlay paints a few
            // hundred short glyph runs per frame over video, and grayscale
            // antialiasing at those sizes is what made them look out of focus.
            // Baked into the glyph atlas once, so it costs nothing per frame.
            cx.set_text_rendering_mode(gpui::TextRenderingMode::Subpixel);
            cx.set_global(TinyPlatform(platform));
            theme::init(cx);
            Editor::bind_keys(cx);

            let (cache, startup_error) = match persistence::AppPersistence::load_settings(
                &persistence::FilePersistence::default(),
            ) {
                Ok(cache) => (cache, None),
                Err(error) => (
                    ServerCache::empty(),
                    Some(format!("加载服务器缓存失败：{error}").into()),
                ),
            };
            theme::set(cache.color_theme, cx);
            let window_size = restored_window_size(&cache);
            let bounds = Bounds::centered(
                None,
                size(px(window_size.0 as f32), px(window_size.1 as f32)),
                cx,
            );

            cx.open_window(
                app::app_window_options(
                    APP_NAME.into(),
                    bounds,
                    size(px(MIN_WINDOW_WIDTH as f32), px(MIN_WINDOW_HEIGHT as f32)),
                ),
                |_, cx| cx.new(|cx| TinyApp::new(cache, startup_error, cx)),
            )
            .unwrap();

            cx.activate(true);
        });
}

fn restored_window_size(cache: &ServerCache) -> (u32, u32) {
    cache
        .window_size()
        .map(|window| {
            (
                window.width.max(MIN_WINDOW_WIDTH),
                window.height.max(MIN_WINDOW_HEIGHT),
            )
        })
        .unwrap_or((DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT))
}
