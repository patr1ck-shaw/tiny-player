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
pub(crate) struct DanmakuSettings {
    /// Master switch. Off by default so existing users see no change.
    #[serde(default)]
    pub(crate) enabled: bool,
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
    #[serde(default)]
    pub(crate) area: DanmakuArea,
}

fn default_api_base() -> String {
    "http://127.0.0.1:9321".to_string()
}

impl Default for DanmakuSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            api_base: default_api_base(),
            api_token: String::new(),
            hidden: false,
            opacity: DanmakuOpacity::default(),
            speed: DanmakuSpeed::default(),
            font_scale: DanmakuFontScale::default(),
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
        self
    }

    /// Whether the overlay should draw for this playback.
    pub(crate) fn overlay_visible(&self) -> bool {
        self.enabled && !self.hidden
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
    pub(crate) fn font_size(&self, video_height: f32) -> f32 {
        (video_height * 0.038).clamp(14.0, 44.0) * self.font_scale.factor()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_keep_danmaku_off() {
        let settings = DanmakuSettings::default();
        assert!(!settings.enabled);
        assert!(!settings.overlay_visible());
        assert_eq!(settings.api_base, "http://127.0.0.1:9321");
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
        assert!(settings.font_size(100.0) >= 14.0);
        assert!(settings.font_size(4000.0) <= 44.0 * 1.35 + f32::EPSILON);
    }
}
