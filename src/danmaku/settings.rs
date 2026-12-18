//! Persisted danmaku preferences.
//!
//! The defaults keep danmaku off: a fresh install behaves exactly like the
//! player did before danmaku existed, and the field still round-trips through
//! the on-disk cache so the choice sticks.

use serde::{Deserialize, Serialize};

/// Opacity presets for the danmaku overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DanmakuOpacity {
    Light,
    Strong,
    #[default]
    #[serde(other)]
    Normal,
}

impl DanmakuOpacity {
    pub(crate) const ALL: [Self; 3] = [Self::Light, Self::Normal, Self::Strong];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Light => "danmaku-opacity-light",
            Self::Normal => "danmaku-opacity-normal",
            Self::Strong => "danmaku-opacity-strong",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Light => "淡",
            Self::Normal => "标准",
            Self::Strong => "浓",
        }
    }

    /// Alpha byte applied to the danmaku text.
    pub(crate) fn alpha(self) -> u8 {
        match self {
            Self::Light => 0x8c,
            Self::Normal => 0xbf,
            Self::Strong => 0xff,
        }
    }
}

/// Scroll speed presets; the value is how long one comment takes to cross.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DanmakuSpeed {
    Slow,
    Fast,
    #[default]
    #[serde(other)]
    Normal,
}

impl DanmakuSpeed {
    pub(crate) const ALL: [Self; 3] = [Self::Slow, Self::Normal, Self::Fast];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Slow => "danmaku-speed-slow",
            Self::Normal => "danmaku-speed-normal",
            Self::Fast => "danmaku-speed-fast",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Slow => "慢",
            Self::Normal => "标准",
            Self::Fast => "快",
        }
    }

    /// Seconds one comment stays on screen.
    pub(crate) fn travel_seconds(self) -> f32 {
        match self {
            Self::Slow => 12.0,
            Self::Normal => 8.0,
            Self::Fast => 5.0,
        }
    }
}

/// Multiplier presets for the danmaku font size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DanmakuFontScale {
    Small,
    Large,
    #[default]
    #[serde(other)]
    Normal,
}

impl DanmakuFontScale {
    pub(crate) const ALL: [Self; 3] = [Self::Small, Self::Normal, Self::Large];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Small => "danmaku-scale-small",
            Self::Normal => "danmaku-scale-normal",
            Self::Large => "danmaku-scale-large",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Small => "小",
            Self::Normal => "标准",
            Self::Large => "大",
        }
    }

    pub(crate) fn factor(self) -> f32 {
        match self {
            Self::Small => 0.75,
            Self::Normal => 1.0,
            Self::Large => 1.35,
        }
    }
}

/// Where the danmaku overlay is allowed to draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DanmakuArea {
    /// Only the scrolling band, leaving the top and bottom edges clear.
    ScrollOnly,
    /// The whole video, top and bottom fixed comments included.
    #[default]
    #[serde(other)]
    Full,
}

impl DanmakuArea {
    pub(crate) const ALL: [Self; 2] = [Self::Full, Self::ScrollOnly];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Full => "danmaku-area-full",
            Self::ScrollOnly => "danmaku-area-scroll",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Full => "全屏",
            Self::ScrollOnly => "滚动区域",
        }
    }

    pub(crate) fn draws_fixed(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// Everything the danmaku overlay needs at render time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DanmakuSettings {
    /// Master switch. Off by default so existing users see no change.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Show the overlay inside the player without touching the master switch.
    /// Purely a session preference: it is the player's own on/off button.
    #[serde(default = "default_player_visible")]
    pub(crate) player_visible: bool,
    /// Base URL of the danmu_api compatible service, e.g. `http://host:9321`.
    #[serde(default = "default_api_base")]
    pub(crate) api_base: String,
    /// Optional API token; danmu_api accepts it as a path prefix.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) api_token: String,
    /// Ignore the saved preferences for this one playback from the player.
    #[serde(default)]
    pub(crate) hidden: bool,
    #[serde(default)]
    pub(crate) opacity: DanmakuOpacity,
    #[serde(default)]
    pub(crate) speed: DanmakuSpeed,
    #[serde(default)]
    pub(crate) font_scale: DanmakuFontScale,
    /// Hard cap on how many lanes the overlay may use.
    #[serde(default = "default_max_lanes")]
    pub(crate) max_lanes: usize,
    /// Caret pixel size chosen in the in-player panel; `font_scale` is kept in
    /// sync so the settings window and the panel show the same size.
    #[serde(default = "default_font_size_px")]
    pub(crate) font_size_px: f32,
    /// Font family the overlay shapes its comments with. Empty means the
    /// application UI font; a named family such as `Microsoft YaHei UI` renders
    /// CJK comments the way the magic os built-in danmaku does.
    #[serde(default = "default_font_family")]
    pub(crate) font_family: String,
    /// Draw comments with the bold face of the selected family.
    #[serde(default = "default_bold")]
    pub(crate) bold: bool,
    /// Draw a dark outline behind comment glyphs.
    #[serde(default)]
    pub(crate) outline: bool,
    #[serde(default)]
    pub(crate) area: DanmakuArea,
}

fn default_api_base() -> String {
    "http://127.0.0.1:9321".to_string()
}

fn default_player_visible() -> bool {
    true
}

fn default_max_lanes() -> usize {
    DEFAULT_MAX_LANES
}

fn default_font_size_px() -> f32 {
    DEFAULT_FONT_SIZE_PX
}

fn default_font_family() -> String {
    DEFAULT_FONT_FAMILY.to_string()
}

fn default_bold() -> bool {
    true
}

impl Default for DanmakuSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            player_visible: true,
            api_base: default_api_base(),
            api_token: String::new(),
            hidden: false,
            opacity: DanmakuOpacity::default(),
            speed: DanmakuSpeed::default(),
            font_scale: DanmakuFontScale::default(),
            max_lanes: DEFAULT_MAX_LANES,
            font_size_px: DEFAULT_FONT_SIZE_PX,
            font_family: default_font_family(),
            bold: default_bold(),
            outline: false,
            area: DanmakuArea::default(),
        }
    }
}

impl DanmakuSettings {
    /// Trim the endpoint and drop a trailing slash so joins stay predictable.
    pub(crate) fn normalized(mut self) -> Self {
        self.api_base = self.api_base.trim().trim_end_matches('/').to_string();
        if self.api_base.is_empty() {
            self.api_base = default_api_base();
        }
        self.api_token = self.api_token.trim().to_string();
        self.max_lanes = self.max_lanes.clamp(MIN_MAX_LANES, MAX_MAX_LANES);
        self.font_size_px = self.font_size_px.clamp(MIN_FONT_SIZE_PX, MAX_FONT_SIZE_PX);
        self.font_family = self.font_family.trim().to_string();
        if self.font_family.is_empty() {
            self.font_family = default_font_family();
        }
        self
    }

    /// Whether the overlay should draw for this playback.
    pub(crate) fn overlay_visible(&self) -> bool {
        self.enabled && !self.hidden && self.player_visible
    }

    /// Step the lane cap up or down by one, staying inside the range.
    pub(crate) fn stepping_lanes(mut self, up: bool) -> Self {
        let next = if up {
            self.max_lanes.saturating_add(1)
        } else {
            self.max_lanes.saturating_sub(1)
        };
        self.max_lanes = next.clamp(MIN_MAX_LANES, MAX_MAX_LANES);
        self
    }

    /// Step the pixel size used by the in-player panel up or down by one and
    /// stop at the ends.
    ///
    /// A half-pixel step rather than presets: text over video is judged by eye,
    /// and a preset ladder either jumps too far in one press or is too coarse to
    /// land on the size that reads best for a given video height. Half a base
    /// pixel keeps the size on the physical grid wherever the video-height
    /// scaling already lands there, and halves the jump for a reader who wants
    /// to fine tune. A stored size that is off the grid still moves in the
    /// pressed direction.
    pub(crate) fn stepping_font_size(mut self, up: bool) -> Self {
        let step = f64::from(FONT_SIZE_STEP_PX);
        let current = f64::from(self.font_size_px.clamp(MIN_FONT_SIZE_PX, MAX_FONT_SIZE_PX));
        let grid = if up {
            ((current / step).floor() + 1.0) * step
        } else {
            ((current / step).ceil() - 1.0) * step
        };
        let snapped = grid.clamp(f64::from(MIN_FONT_SIZE_PX), f64::from(MAX_FONT_SIZE_PX));
        self.font_size_px = snapped as f32;
        self.font_scale = DanmakuFontScale::Normal;
        self
    }

    /// Step the opacity preset up or down, stopping at the ends.
    pub(crate) fn stepping_opacity(mut self, up: bool) -> Self {
        let all = DanmakuOpacity::ALL;
        let index = all
            .iter()
            .position(|opacity| *opacity == self.opacity)
            .unwrap_or(1);
        let next = if up {
            (index + 1).min(all.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        self.opacity = all[next];
        self
    }

    /// Step the scrolling speed preset up (faster) or down.
    pub(crate) fn stepping_speed(mut self, faster: bool) -> Self {
        let all = DanmakuSpeed::ALL;
        let index = all
            .iter()
            .position(|speed| *speed == self.speed)
            .unwrap_or(1);
        let next = if faster {
            (index + 1).min(all.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        self.speed = all[next];
        self
    }

    /// Cycle the covered area between the scrolling band and the whole frame.
    pub(crate) fn toggling_area(mut self) -> Self {
        self.area = match self.area {
            DanmakuArea::Full => DanmakuArea::ScrollOnly,
            DanmakuArea::ScrollOnly => DanmakuArea::Full,
        };
        self
    }

    /// One step through the offered font families.
    ///
    /// The editor never steps: the panel and the settings window both pick a
    /// family outright. This stays because it is the shortest statement of the
    /// wrap-around rule the picker relies on, and the tests below pin it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn stepping_font_family(mut self, forward: bool) -> Self {
        let all = FONT_FAMILIES;
        let current = all
            .iter()
            .position(|family| family.name == self.font_family)
            .or_else(|| {
                all.iter()
                    .position(|family| family.name == DEFAULT_FONT_FAMILY)
            })
            .unwrap_or(0);
        let len = all.len();
        let next = if forward {
            (current + 1) % len
        } else {
            (current + len - 1) % len
        };
        self.font_family = all[next].name.to_string();
        self
    }

    /// Flip the player-local visibility flag without touching the master switch.
    pub(crate) fn toggling_player_visible(mut self) -> Self {
        self.player_visible = !self.player_visible;
        self
    }

    /// Flip the weight of the danmaku face between regular and bold.
    pub(crate) fn toggling_bold(mut self) -> Self {
        self.bold = !self.bold;
        self
    }

    /// Flip the outline behind the danmaku glyphs.
    pub(crate) fn toggling_outline(mut self) -> Self {
        self.outline = !self.outline;
        self
    }

    /// Outline (outer frame) width in device pixels for `font_size` at
    /// `device_scale`, or zero when the outline is off. The width tracks the
    /// glyph size so a larger comment keeps the same visual weight ratio.
    pub(crate) fn outline_px(&self, font_size: f32, device_scale: f32) -> f32 {
        if !self.outline {
            return 0.0;
        }
        let scale = if device_scale.is_finite() && device_scale > 0.0 {
            device_scale
        } else {
            1.0
        };
        (font_size * OUTLINE_WIDTH_SHARE * scale)
            .round()
            .clamp(1.0, MAX_OUTLINE_PX)
    }

    /// Alpha byte applied to danmaku text.
    pub(crate) fn alpha(&self) -> u8 {
        self.opacity.alpha()
    }

    /// Seconds one comment stays on screen.
    pub(crate) fn travel_seconds(&self) -> f32 {
        self.speed.travel_seconds()
    }

    /// Font size in pixels for a given video height.
    ///
    /// `device_scale` is how many physical pixels the window paints per logical
    /// one. The size is snapped to that grid before it is handed to the shaper:
    /// a text run whose size falls between two device pixels is rasterised as a
    /// resampled bitmap (grey, soft letters), while a size on the grid lands on
    /// the coverage HintingDPI produces for it and stays crisp. It also makes
    /// the half-pixel stepper fine-tunes the snapped size on a HiDPI window
    /// without leaving the physical-pixel grid.
    pub(crate) fn font_size(&self, video_height: f32, device_scale: f32) -> f32 {
        let scaled = (video_height * 0.038).clamp(14.0, 44.0) * self.font_scale.factor();
        let px = self.font_size_px.clamp(MIN_FONT_SIZE_PX, MAX_FONT_SIZE_PX);
        let base = if (px - DEFAULT_FONT_SIZE_PX).abs() < f32::EPSILON {
            scaled
        } else {
            scaled * (px / DEFAULT_FONT_SIZE_PX)
        };
        snap_to_device_pixels(base, device_scale)
    }

    /// Lane cap used by the overlay layout.
    pub(crate) fn lane_limit(&self) -> usize {
        self.max_lanes.clamp(MIN_MAX_LANES, MAX_MAX_LANES)
    }
}

/// Supported range for the danmaku lane cap.
pub(crate) const MIN_MAX_LANES: usize = 1;
pub(crate) const MAX_MAX_LANES: usize = 24;
pub(crate) const DEFAULT_MAX_LANES: usize = 24;

/// One press of the font stepper moves the size by this many base pixels.
///
/// A constant instead of an inline literal because the stepper, its tests and
/// the panel's own stepping all have to agree on what "one step" is. Half a
/// base pixel gives a finer ladder than the old whole pixel without letting a
/// single press leave the snapped device-pixel grid in unusable gaps.
pub(crate) const FONT_SIZE_STEP_PX: f32 = 0.5;
/// Outline width as a share of the glyph size, before rounding to device pixels.
///
/// A thin outer frame like Excel's text outline: around one pixel wide at the
/// default 22 px size on a 1x display. The frame is derived from the hinted
/// body mask and painted only outside the glyph, so it follows the glyph's
/// actual shape and keeps dense CJK counters open.
pub(crate) const OUTLINE_WIDTH_SHARE: f32 = 0.05;
/// Cap the outline so very large comments do not turn into black blocks.
pub(crate) const MAX_OUTLINE_PX: f32 = 4.0;
pub(crate) const MIN_FONT_SIZE_PX: f32 = 12.0;
pub(crate) const MAX_FONT_SIZE_PX: f32 = 48.0;
pub(crate) const DEFAULT_FONT_SIZE_PX: f32 = 22.0;
/// Font family the overlay shapes with unless the user picks another one.
/// A dedicated CJK UI face bent to semibold reads far crisper over video at
/// danmaku sizes than the compact application default.
pub(crate) const DEFAULT_FONT_FAMILY: &str = "Microsoft YaHei UI";

/// Snap a text size onto the window's physical-pixel grid.
///
/// A size on the grid is the only one the text system rasterises from its own
/// coverage; everything else is scaled between two of those bitmaps, which at
/// danmaku sizes is exactly the soft, greyish look readers call "blurry". The
/// grid is also what a step has to move by, so a 1080p video on a 150 % window
/// (1.5 physical pixels per logical one) steps 3 physical pixels rather than
/// landing between two of them.
///
/// Values are kept away from zero, where rounding would erase the text.
pub(crate) fn snap_to_device_pixels(size: f32, device_scale: f32) -> f32 {
    if !size.is_finite() || size <= 0.0 {
        return DEFAULT_FONT_SIZE_PX;
    }
    let scale = if device_scale.is_finite() && device_scale > 0.0 {
        device_scale
    } else {
        1.0
    };
    let snapped = (size * scale).round() / scale;
    snapped.max(1.0 / scale)
}

/// One selectable overlay face.
pub(crate) struct FontFamilyPreset {
    /// Stable id for the settings dropdown and the UI tests.
    pub(crate) id: &'static str,
    /// Family name handed to the text system.
    pub(crate) name: &'static str,
    /// Chinese label shown in the player panel and the settings list.
    pub(crate) label: &'static str,
}

/// Faces offered by the settings dropdown and cycled by the in-player panel.
///
/// Ordered from the crispest to the most decorative: the first is the default.
/// Family names are the ones Windows registers; a face that is not installed
/// simply falls through to the system's CJK fallback, which is still readable,
/// so the list does not have to be probed at start-up.
pub(crate) const FONT_FAMILIES: [FontFamilyPreset; 7] = [
    FontFamilyPreset {
        id: "danmaku-font-yahei",
        name: DEFAULT_FONT_FAMILY,
        label: "微软雅黑",
    },
    FontFamilyPreset {
        id: "danmaku-font-dengxian",
        name: "DengXian",
        label: "等线",
    },
    FontFamilyPreset {
        id: "danmaku-font-notosans",
        name: "Noto Sans SC",
        label: "思源黑体",
    },
    FontFamilyPreset {
        id: "danmaku-font-heiti",
        name: "SimHei",
        label: "黑体",
    },
    FontFamilyPreset {
        id: "danmaku-font-songti",
        name: "SimSun",
        label: "宋体",
    },
    FontFamilyPreset {
        id: "danmaku-font-kaiti",
        name: "KaiTi",
        label: "楷体",
    },
    FontFamilyPreset {
        id: "danmaku-font-fangsong",
        name: "FangSong",
        label: "仿宋",
    },
];

impl FontFamilyPreset {
    /// Short label for a family name, falling back to the name itself so a
    /// hand-typed face still shows something in the panel.
    pub(crate) fn label_for(name: &str) -> &str {
        FONT_FAMILIES
            .iter()
            .find(|family| family.name == name)
            .map(|family| family.label)
            .unwrap_or(name)
    }

    /// Index of `name` in [`FONT_FAMILIES`], or the default's index.
    pub(crate) fn index_of(name: &str) -> usize {
        FONT_FAMILIES
            .iter()
            .position(|family| family.name == name)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepping_the_font_family_visits_every_preset_and_wraps() {
        let mut settings = DanmakuSettings::default();
        assert_eq!(settings.font_family, DEFAULT_FONT_FAMILY);
        let mut seen = std::collections::BTreeSet::new();
        seen.insert(settings.font_family.clone());
        for _ in 1..FONT_FAMILIES.len() {
            settings = settings.stepping_font_family(true);
            seen.insert(settings.font_family.clone());
        }
        assert_eq!(seen.len(), FONT_FAMILIES.len());
        // One more step must come back around to the start.
        assert_eq!(
            settings.stepping_font_family(true).font_family,
            DEFAULT_FONT_FAMILY
        );
        assert_eq!(
            DanmakuSettings::default()
                .stepping_font_family(false)
                .font_family,
            FONT_FAMILIES[FONT_FAMILIES.len() - 1].name
        );
    }

    #[test]
    fn stepping_from_a_typed_family_lands_on_the_default() {
        let typed = DanmakuSettings {
            font_family: "Comic Sans MS".into(),
            ..DanmakuSettings::default()
        };
        assert_eq!(
            typed.clone().stepping_font_family(true).font_family,
            FONT_FAMILIES[1].name
        );
        assert_eq!(
            typed.stepping_font_family(false).font_family,
            FONT_FAMILIES[FONT_FAMILIES.len() - 1].name
        );
    }

    #[test]
    fn font_family_labels_fall_back_to_the_name() {
        assert_eq!(FontFamilyPreset::label_for(DEFAULT_FONT_FAMILY), "微软雅黑");
        assert_eq!(
            FontFamilyPreset::label_for("Comic Sans MS"),
            "Comic Sans MS"
        );
        assert_eq!(FontFamilyPreset::index_of("SimSun"), 4);
        assert_eq!(FontFamilyPreset::index_of("Comic Sans MS"), 0);
    }

    #[test]
    fn defaults_keep_danmaku_off() {
        let settings = DanmakuSettings::default();
        assert!(!settings.enabled);
        assert!(!settings.overlay_visible());
        assert_eq!(settings.api_base, "http://127.0.0.1:9321");
        assert_eq!(settings.font_family, DEFAULT_FONT_FAMILY);
    }

    #[test]
    fn normalization_keeps_a_named_font_family() {
        let settings = DanmakuSettings {
            font_family: "  Source Han Sans SC  ".into(),
            ..DanmakuSettings::default()
        }
        .normalized();
        assert_eq!(settings.font_family, "Source Han Sans SC");

        let blank = DanmakuSettings {
            font_family: "   ".into(),
            ..DanmakuSettings::default()
        }
        .normalized();
        assert_eq!(blank.font_family, DEFAULT_FONT_FAMILY);
    }

    #[test]
    fn normalization_trims_endpoint_and_falls_back() {
        let settings = DanmakuSettings {
            api_base: "  http://host:9321/  ".into(),
            api_token: " token ".into(),
            ..DanmakuSettings::default()
        }
        .normalized();
        assert_eq!(settings.api_base, "http://host:9321");
        assert_eq!(settings.api_token, "token");

        let empty = DanmakuSettings {
            api_base: "   ".into(),
            ..DanmakuSettings::default()
        }
        .normalized();
        assert_eq!(empty.api_base, "http://127.0.0.1:9321");
    }

    #[test]
    fn hidden_suppresses_the_overlay() {
        let settings = DanmakuSettings {
            enabled: true,
            ..DanmakuSettings::default()
        };
        assert!(settings.overlay_visible());
        assert!(
            !DanmakuSettings {
                hidden: true,
                ..settings
            }
            .overlay_visible()
        );
    }

    #[test]
    fn unknown_wire_values_fall_back_to_normal() {
        assert_eq!(
            serde_json::from_str::<DanmakuSpeed>("\"nonsense\"").unwrap(),
            DanmakuSpeed::Normal
        );
        assert_eq!(
            serde_json::from_str::<DanmakuOpacity>("\"nonsense\"").unwrap(),
            DanmakuOpacity::Normal
        );
    }

    #[test]
    fn font_size_stays_within_bounds() {
        let settings = DanmakuSettings {
            font_scale: DanmakuFontScale::Large,
            ..DanmakuSettings::default()
        };
        assert!(settings.font_size(100.0, 1.0) >= 14.0);
        assert!(settings.font_size(4000.0, 1.0) <= 44.0 * 1.35 + f32::EPSILON);
    }

    /// The size handed to the shaper has to land on the window's physical-pixel
    /// grid, whatever the video height and the scale multiplies it to.
    #[test]
    fn font_size_snaps_onto_the_device_pixel_grid() {
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            for height in [320.0_f32, 480.0, 720.0, 1080.0, 1440.0, 2160.0] {
                let size = DanmakuSettings::default().font_size(height, scale);
                let device = size * scale;
                assert!(
                    (device - device.round()).abs() < 1.0e-3,
                    "{size}px at {scale}x is not on the device grid"
                );
            }
        }
        // A scale the window could report before its first frame is not a
        // reason to return a zero-sized font.
        assert!(DanmakuSettings::default().font_size(720.0, 0.0) > 0.0);
        assert!(DanmakuSettings::default().font_size(720.0, f32::NAN) > 0.0);
    }

    /// One press moves one physical pixel: that is the finest step a display
    /// can show, and the reason the panel does not use a coarser ladder.
    #[test]
    fn a_font_step_is_one_physical_pixel_on_a_hidpi_window() {
        let settings = DanmakuSettings::default();
        let before = settings.font_size(1080.0, 1.5);
        let after = settings
            .clone()
            .stepping_font_size(true)
            .font_size(1080.0, 1.5);
        // The size is derived from `font_size_px` relative to the default, so
        // one logical pixel of the base size is a fraction of the painted one;
        // what must hold is that the painted size moved by a whole number of
        // device pixels.
        let step_device = (after - before) * 1.5;
        assert!(
            (step_device - step_device.round()).abs() < 1.0e-3,
            "a press moved the text {step_device} device pixels"
        );
        assert!(after > before, "an upward press grows the text");
    }

    #[test]
    fn lane_cap_is_clamped_and_steppable() {
        assert_eq!(DanmakuSettings::default().lane_limit(), DEFAULT_MAX_LANES);
        assert_eq!(
            DanmakuSettings {
                max_lanes: 0,
                ..DanmakuSettings::default()
            }
            .lane_limit(),
            MIN_MAX_LANES
        );
        assert_eq!(
            DanmakuSettings {
                max_lanes: 999,
                ..DanmakuSettings::default()
            }
            .lane_limit(),
            MAX_MAX_LANES
        );
        let stepped = DanmakuSettings {
            max_lanes: 5,
            ..DanmakuSettings::default()
        }
        .stepping_lanes(true);
        assert_eq!(stepped.max_lanes, 6);
        let floored = DanmakuSettings {
            max_lanes: MIN_MAX_LANES,
            ..DanmakuSettings::default()
        }
        .stepping_lanes(false);
        assert_eq!(floored.max_lanes, MIN_MAX_LANES);
    }

    #[test]
    fn font_size_steps_half_a_base_pixel_at_a_time_and_stops_at_the_ends() {
        let settings = DanmakuSettings::default();
        let bigger = settings.clone().stepping_font_size(true);
        assert!((bigger.font_size_px - (settings.font_size_px + FONT_SIZE_STEP_PX)).abs() < 1.0e-6);
        let smaller = settings.clone().stepping_font_size(false);
        assert!(
            (smaller.font_size_px - (settings.font_size_px - FONT_SIZE_STEP_PX)).abs() < 1.0e-6
        );
        // The ends stop instead of wrapping: the stepper over the whole range
        // would otherwise jump from the largest size back to the smallest.
        let top = DanmakuSettings {
            font_size_px: MAX_FONT_SIZE_PX,
            ..DanmakuSettings::default()
        }
        .stepping_font_size(true);
        assert!((top.font_size_px - MAX_FONT_SIZE_PX).abs() < f32::EPSILON);
        let bottom = DanmakuSettings {
            font_size_px: MIN_FONT_SIZE_PX,
            ..DanmakuSettings::default()
        }
        .stepping_font_size(false);
        assert!((bottom.font_size_px - MIN_FONT_SIZE_PX).abs() < f32::EPSILON);
        // Three presses from the default land three steps away, which is what
        // makes the size fine-grained enough to tune by eye.
        let mut three_up = settings.clone();
        for _ in 0..3 {
            three_up = three_up.stepping_font_size(true);
        }
        assert!(
            (three_up.font_size_px - (settings.font_size_px + 3.0 * FONT_SIZE_STEP_PX)).abs()
                < 1.0e-6
        );
    }

    #[test]
    fn an_off_grid_size_snaps_in_the_pressed_direction() {
        let between = DanmakuSettings {
            font_size_px: 21.2,
            ..DanmakuSettings::default()
        };
        assert!(
            (between.clone().stepping_font_size(true).font_size_px - 21.5).abs() < f32::EPSILON
        );
        assert!(
            (between.clone().stepping_font_size(false).font_size_px - 21.0).abs() < f32::EPSILON
        );
        let huge = DanmakuSettings {
            font_size_px: 100.0,
            ..DanmakuSettings::default()
        }
        .stepping_font_size(true);
        assert!((huge.font_size_px - MAX_FONT_SIZE_PX).abs() < f32::EPSILON);
        let tiny = DanmakuSettings {
            font_size_px: 1.0,
            ..DanmakuSettings::default()
        }
        .stepping_font_size(false);
        assert!((tiny.font_size_px - MIN_FONT_SIZE_PX).abs() < f32::EPSILON);
    }

    #[test]
    fn player_toggle_hides_without_touching_the_master_switch() {
        let settings = DanmakuSettings {
            enabled: true,
            ..DanmakuSettings::default()
        };
        assert!(settings.overlay_visible());
        let hidden = DanmakuSettings {
            player_visible: false,
            ..settings
        };
        assert!(!hidden.overlay_visible());
        assert!(hidden.enabled);
    }

    #[test]
    fn older_caches_gain_the_new_fields() {
        let settings: DanmakuSettings = serde_json::from_str(
            r#"{"enabled":true,"api_base":"http://host:9321","hidden":false,"area":"Full"}"#,
        )
        .unwrap();
        assert!(settings.enabled);
        assert!(settings.player_visible);
        assert_eq!(settings.max_lanes, DEFAULT_MAX_LANES);
        assert!((settings.font_size_px - DEFAULT_FONT_SIZE_PX).abs() < f32::EPSILON);
        assert!(settings.bold);
        assert!(!settings.outline);
    }

    #[test]
    fn bold_and_outline_toggle_and_outline_width_follows_the_font_size() {
        let settings = DanmakuSettings::default();
        assert!(settings.bold);
        assert!(!settings.outline);
        assert_eq!(settings.outline_px(22.0, 1.0), 0.0);
        let toggled = settings.clone().toggling_bold().toggling_outline();
        assert!(!toggled.bold);
        assert!(toggled.outline);
        assert_eq!(toggled.outline_px(22.0, 1.0), 1.0);
        assert_eq!(toggled.outline_px(22.0, 2.0), 2.0);
        assert_eq!(toggled.outline_px(22.0, 0.0), 1.0);
        assert_eq!(toggled.outline_px(44.0, 1.0), 2.0);
    }

    #[test]
    fn pixel_font_size_steps_and_stays_in_range() {
        let settings = DanmakuSettings {
            font_size_px: DEFAULT_FONT_SIZE_PX,
            ..DanmakuSettings::default()
        };
        let bigger = settings.clone().stepping_font_size(true);
        assert!(bigger.font_size_px > settings.font_size_px);
        let minimum = DanmakuSettings {
            font_size_px: MIN_FONT_SIZE_PX,
            ..DanmakuSettings::default()
        };
        // At the floor the down step stops instead of wrapping to the ceiling.
        assert!(
            (minimum.stepping_font_size(false).font_size_px - MIN_FONT_SIZE_PX).abs()
                < f32::EPSILON
        );
        let huge = DanmakuSettings {
            font_size_px: 1.0e9,
            ..DanmakuSettings::default()
        }
        .normalized();
        assert!((huge.font_size_px - MAX_FONT_SIZE_PX).abs() < 0.01);
    }

    #[test]
    fn opacity_speed_and_area_steps_cycle_within_bounds() {
        let settings = DanmakuSettings::default();
        assert_eq!(
            settings.clone().stepping_opacity(true).opacity,
            DanmakuOpacity::Strong
        );
        assert_eq!(
            settings.clone().stepping_opacity(false).opacity,
            DanmakuOpacity::Light
        );
        assert_eq!(
            settings.clone().stepping_speed(true).speed,
            DanmakuSpeed::Fast
        );
        assert_eq!(
            settings.clone().stepping_speed(false).speed,
            DanmakuSpeed::Slow
        );
        assert_eq!(
            settings.clone().toggling_area().area,
            DanmakuArea::ScrollOnly
        );
        assert_eq!(
            settings.clone().toggling_area().toggling_area().area,
            DanmakuArea::Full
        );
    }
}
