//! 主窗口的外观：跟随系统（默认）/ 浅色 / 深色。在主窗口的设置里切换，记在 `config.toml` 的 `theme` 里。
//!
//! 界面自己按它切换颜色（见 `client/src/lib/theme.ts`）；这里只管窗口本身：系统画的部分（macOS 的标题栏）跟着它，
//! 窗口刚打开、网页还没画出来时的底色和界面的背景一样，不会闪一下白 / 黑。

use serde::{Deserialize, Serialize};
use tauri::window::Color;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    pub fn code(self) -> &'static str {
        match self {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" => Some(Theme::System),
            "light" => Some(Theme::Light),
            "dark" => Some(Theme::Dark),
            _ => None,
        }
    }

    /// 交给窗口的（`None`：跟随系统）
    pub fn native(self) -> Option<tauri::Theme> {
        match self {
            Theme::System => None,
            Theme::Light => Some(tauri::Theme::Light),
            Theme::Dark => Some(tauri::Theme::Dark),
        }
    }

    /// 实际是不是深色。跟随系统时问系统，问不到（macOS、Linux）时为 `None`：窗口建好之后再按窗口的外观定
    pub fn dark(self) -> Option<bool> {
        match self {
            Theme::System => system_dark(),
            Theme::Light => Some(false),
            Theme::Dark => Some(true),
        }
    }
}

/// 窗口的底色：和界面的 `--bg` 一样（见 styles.css）
pub fn background(dark: bool) -> Color {
    if dark {
        Color(17, 17, 19, 255)
    } else {
        Color(246, 246, 247, 255)
    }
}

/// Windows：应用用深色还是浅色（设置 → 个性化 → 颜色 → 选择默认应用模式）
#[cfg(windows)]
fn system_dark() -> Option<bool> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .ok()?;
    let light: u32 = key.get_value("AppsUseLightTheme").ok()?;
    Some(light == 0)
}

#[cfg(not(windows))]
fn system_dark() -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip() {
        for t in [Theme::System, Theme::Light, Theme::Dark] {
            assert_eq!(Theme::from_code(t.code()), Some(t));
        }
        assert_eq!(Theme::from_code(" Dark "), Some(Theme::Dark));
        assert_eq!(Theme::from_code("auto"), Some(Theme::System));
        assert_eq!(Theme::from_code("blue"), None);
        assert_eq!(
            serde_json::to_string(&Theme::Light).unwrap(),
            "\"light\""
        );
    }
}
