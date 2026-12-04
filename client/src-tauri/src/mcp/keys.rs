//! 按键名称标准化、ASCII 物理扫描码转换与截图观测坐标映射。

use std::time::{Duration, Instant};

use airhand_proto::session::{CropRect, InputEvent};
use anyhow::{Result, bail};

/// 截图观测记录：防止切换显示器或分辨率变化后旧坐标误点。
#[derive(Debug, Clone)]
pub struct Observation {
    pub id: String,
    pub display: u8,
    pub display_width: u32,
    pub display_height: u32,
    pub crop: CropRect,
    pub image_width: u32,
    pub image_height: u32,
    pub created_at: Instant,
}

pub const OBSERVATION_TTL: Duration = Duration::from_secs(300);
pub const MAX_OBSERVATIONS: usize = 32;

impl Observation {
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() > OBSERVATION_TTL
    }

    /// 将截图图像上的像素坐标 `(x, y)` 精确换算为目标显示器的归一化坐标 `[0.0, 1.0]`。
    /// 即便截图经过了局部裁剪（`crop`）和缩放，也能精准还原到全屏物理坐标。
    pub fn map_to_normalized(&self, x: f64, y: f64) -> Result<(f32, f32)> {
        let iw = f64::from(self.image_width.max(1));
        let ih = f64::from(self.image_height.max(1));
        if x < 0.0 || x >= iw || y < 0.0 || y >= ih {
            bail!(
                "coordinate ({x}, {y}) is outside screenshot bounds ({}x{})",
                self.image_width,
                self.image_height
            );
        }
        let cw = f64::from(self.crop.width.max(1));
        let ch = f64::from(self.crop.height.max(1));
        let px = f64::from(self.crop.x) + ((x + 0.5) / iw) * cw - 0.5;
        let py = f64::from(self.crop.y) + ((y + 0.5) / ih) * ch - 0.5;

        let dw_max = f64::from(self.display_width.max(2) - 1);
        let dh_max = f64::from(self.display_height.max(2) - 1);
        let nx = (px / dw_max).clamp(0.0, 1.0) as f32;
        let ny = (py / dh_max).clamp(0.0, 1.0) as f32;
        Ok((nx, ny))
    }
}

/// 将常见按键别名（如 `"Ctrl"`, `"Win"`, `"Enter"`, `"A"`, `"0"`）统一转换为 Airhand 使用的 W3C `KeyboardEvent.code`。
pub fn normalize_key_code(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("empty key name");
    }
    // Single ASCII letter or digit
    if trimmed.len() == 1 {
        let ch = trimmed.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            return Ok(format!("Key{}", (ch.to_ascii_uppercase()) as char));
        }
        if ch.is_ascii_digit() {
            return Ok(format!("Digit{}", ch as char));
        }
        if let Some((code, false)) = ascii_symbol_key(ch as char) {
            return Ok(code.to_string());
        }
    }

    let upper = trimmed.to_ascii_uppercase();
    let mapped = match upper.as_str() {
        "CTRL" | "CONTROL" | "LCTRL" | "CONTROLLEFT" => "ControlLeft",
        "RCTRL" | "CONTROLRIGHT" => "ControlRight",
        "ALT" | "OPTION" | "LALT" | "ALTLEFT" => "AltLeft",
        "RALT" | "ALTRIGHT" => "AltRight",
        "SHIFT" | "LSHIFT" | "SHIFTLEFT" => "ShiftLeft",
        "RSHIFT" | "SHIFTRIGHT" => "ShiftRight",
        "META" | "CMD" | "COMMAND" | "WIN" | "SUPER" | "METALEFT" | "OSLEFT" => "MetaLeft",
        "METARIGHT" | "OSRIGHT" | "RWIN" | "RCMD" => "MetaRight",
        "ENTER" | "RETURN" => "Enter",
        "ESC" | "ESCAPE" => "Escape",
        "SPACE" | "SPACEBAR" => "Space",
        "TAB" => "Tab",
        "BACKSPACE" | "BKSP" => "Backspace",
        "DEL" | "DELETE" => "Delete",
        "INS" | "INSERT" => "Insert",
        "UP" | "ARROWUP" => "ArrowUp",
        "DOWN" | "ARROWDOWN" => "ArrowDown",
        "LEFT" | "ARROWLEFT" => "ArrowLeft",
        "RIGHT" | "ARROWRIGHT" => "ArrowRight",
        "HOME" => "Home",
        "END" => "End",
        "PGUP" | "PAGEUP" => "PageUp",
        "PGDN" | "PAGEDOWN" => "PageDown",
        "CAPSLOCK" | "CAPS" => "CapsLock",
        "PRINTSCREEN" | "PRTSC" => "PrintScreen",
        "CONTEXTMENU" | "APPS" | "MENU" => "ContextMenu",
        "MINUS" => "Minus",
        "EQUAL" | "EQUALS" => "Equal",
        "BRACKETLEFT" | "BRACKET_LEFT" => "BracketLeft",
        "BRACKETRIGHT" | "BRACKET_RIGHT" => "BracketRight",
        "BACKSLASH" => "Backslash",
        "SEMICOLON" => "Semicolon",
        "QUOTE" => "Quote",
        "BACKQUOTE" | "GRAVE" => "Backquote",
        "COMMA" => "Comma",
        "PERIOD" | "DOT" => "Period",
        "SLASH" => "Slash",
        _ => {
            // F1..F24 or already exact W3C code (KeyA, Digit0, etc.)
            if let Some(rest) = upper.strip_prefix('F')
                && let Ok(n) = rest.parse::<u8>()
                && (1..=24).contains(&n)
            {
                return Ok(format!("F{n}"));
            }
            if is_known_w3c_code(trimmed) {
                return Ok(trimmed.to_string());
            }
            bail!("unsupported key name: {trimmed:?}");
        }
    };
    Ok(mapped.to_string())
}

fn is_known_w3c_code(code: &str) -> bool {
    if let Some(rest) = code.strip_prefix("Key") {
        return rest.len() == 1 && rest.as_bytes()[0].is_ascii_uppercase();
    }
    if let Some(rest) = code.strip_prefix("Digit") {
        return rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit();
    }
    matches!(
        code,
        "Escape"
            | "Minus"
            | "Equal"
            | "Backspace"
            | "Tab"
            | "BracketLeft"
            | "BracketRight"
            | "Enter"
            | "ControlLeft"
            | "ControlRight"
            | "Semicolon"
            | "Quote"
            | "Backquote"
            | "ShiftLeft"
            | "ShiftRight"
            | "Backslash"
            | "Comma"
            | "Period"
            | "Slash"
            | "AltLeft"
            | "AltRight"
            | "Space"
            | "CapsLock"
            | "PrintScreen"
            | "Home"
            | "ArrowUp"
            | "PageUp"
            | "ArrowLeft"
            | "ArrowRight"
            | "End"
            | "ArrowDown"
            | "PageDown"
            | "Insert"
            | "Delete"
            | "MetaLeft"
            | "MetaRight"
            | "ContextMenu"
    )
}

fn ascii_symbol_key(ch: char) -> Option<(&'static str, bool)> {
    Some(match ch {
        '-' => ("Minus", false),
        '_' => ("Minus", true),
        '=' => ("Equal", false),
        '+' => ("Equal", true),
        '[' => ("BracketLeft", false),
        '{' => ("BracketLeft", true),
        ']' => ("BracketRight", false),
        '}' => ("BracketRight", true),
        '\\' => ("Backslash", false),
        '|' => ("Backslash", true),
        ';' => ("Semicolon", false),
        ':' => ("Semicolon", true),
        '\'' => ("Quote", false),
        '"' => ("Quote", true),
        '`' => ("Backquote", false),
        '~' => ("Backquote", true),
        ',' => ("Comma", false),
        '<' => ("Comma", true),
        '.' => ("Period", false),
        '>' => ("Period", true),
        '/' => ("Slash", false),
        '?' => ("Slash", true),
        ' ' => ("Space", false),
        '!' => ("Digit1", true),
        '@' => ("Digit2", true),
        '#' => ("Digit3", true),
        '$' => ("Digit4", true),
        '%' => ("Digit5", true),
        '^' => ("Digit6", true),
        '&' => ("Digit7", true),
        '*' => ("Digit8", true),
        '(' => ("Digit9", true),
        ')' => ("Digit0", true),
        _ => return None,
    })
}

/// 将单个字符转换为硬件按键序列（优先使用物理扫描码，确保系统锁屏页 PIN/密码输入框均可接收；非 ASCII 回退 `Text`）。
pub fn char_to_key_events(ch: char) -> Vec<InputEvent> {
    if ch.is_ascii_digit() {
        let code = format!("Digit{ch}");
        return vec![
            InputEvent::Key {
                code: code.clone(),
                down: true,
            },
            InputEvent::Key { code, down: false },
        ];
    }
    if ch.is_ascii_alphabetic() {
        let code = format!("Key{}", ch.to_ascii_uppercase());
        if ch.is_ascii_uppercase() {
            return vec![
                InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: true,
                },
                InputEvent::Key {
                    code: code.clone(),
                    down: true,
                },
                InputEvent::Key { code, down: false },
                InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: false,
                },
            ];
        }
        return vec![
            InputEvent::Key {
                code: code.clone(),
                down: true,
            },
            InputEvent::Key { code, down: false },
        ];
    }
    if let Some((code, shifted)) = ascii_symbol_key(ch) {
        if shifted {
            return vec![
                InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: true,
                },
                InputEvent::Key {
                    code: code.into(),
                    down: true,
                },
                InputEvent::Key {
                    code: code.into(),
                    down: false,
                },
                InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: false,
                },
            ];
        }
        return vec![
            InputEvent::Key {
                code: code.into(),
                down: true,
            },
            InputEvent::Key {
                code: code.into(),
                down: false,
            },
        ];
    }
    vec![InputEvent::Text {
        text: ch.to_string(),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_cropped_and_scaled_observation_accurately() {
        let obs = Observation {
            id: "obs_1_1".into(),
            display: 0,
            display_width: 3840,
            display_height: 2160,
            crop: CropRect {
                x: 1920,
                y: 1080,
                width: 1920,
                height: 1080,
            },
            image_width: 960,
            image_height: 540,
            created_at: Instant::now(),
        };
        // Center of bottom-right quadrant (480, 270) -> ~(2880, 1620) -> ~(0.75, 0.75)
        let (nx, ny) = obs.map_to_normalized(480.0, 270.0).unwrap();
        assert!((nx - 0.75).abs() < 0.002, "nx={nx}");
        assert!((ny - 0.75).abs() < 0.002, "ny={ny}");
        assert!(obs.map_to_normalized(960.0, 10.0).is_err());
    }

    #[test]
    fn normalizes_common_keys_and_pin_digits() {
        assert_eq!(normalize_key_code("ctrl").unwrap(), "ControlLeft");
        assert_eq!(normalize_key_code("w").unwrap(), "KeyW");
        assert_eq!(normalize_key_code("Enter").unwrap(), "Enter");
        let events = char_to_key_events('7');
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            InputEvent::Key {
                code: "Digit7".into(),
                down: true
            }
        );
    }
}
