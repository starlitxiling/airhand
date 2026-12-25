//! 跨平台拟人化键鼠与文本输入引擎（Windows / macOS / Linux 通用）。
//!
//! 解决微信（`Weixin.exe` / `WeChat`）、QQ（NT Electron）及现代客户端反自动化风控的三大核心特征：
//! 1. **消除鼠标瞬移与 `0ms` 微动按抬**：基于人类运动控制的 Minimum-Jerk 速度曲线（$10t^3 - 15t^4 + 6t^5$）与随机控制点三阶贝塞尔弧线平滑移动光标，点击前带视觉瞄准停顿，按下与抬起之间带真实微动驻留时长（`48~105ms`）；
//! 2. **消除 `VK_PACKET` (`KEYEVENTF_UNICODE`) / `keycode=0` 多字符瞬发注入**：默认文本输入采用「剪贴板同步 + 拟人化 `Ctrl+V` / `Cmd+V` 物理扫描码粘贴」（既完全绕开 `VK_PACKET`，又不受远端中英文输入法候选框干扰），同时提供逐键物理扫描码模式（带真实按住时长与键间飞行抖动）；
//! 3. **消除组合键与回车 `0ms` 机械连发**：修饰键依次按下、分步释放，打字/粘贴后自动插入人类视觉确认反应间隔再敲回车。

use std::sync::Arc;
use std::time::Duration;

use airhand_link::controller::{Command, ControllerService};
use airhand_proto::session::{ClipboardKind, InputEvent, MAX_CLIPBOARD_TEXT, MouseButton, Platform};
use anyhow::{Result, anyhow, bail};
use rand::Rng;

use super::keys;
use super::session::{ActiveSession, InterruptInfo, McpManager};

/// 本机人类在 AI 动作执行期间物理触碰键鼠或双击 `Esc` 触发的即时让权中断。
#[derive(Debug, Clone, Copy)]
pub struct InterruptedByHuman(pub InterruptInfo);

impl std::fmt::Display for InterruptedByHuman {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "interrupted by human ({:?}, seq={}, read_only_engaged={})",
            self.0.reason, self.0.seq, self.0.read_only_engaged
        )
    }
}

impl std::error::Error for InterruptedByHuman {}

#[inline]
pub fn check_interrupt(sess: &ActiveSession) -> Result<()> {
    if let Some(info) = sess.peek_interrupt() {
        return Err(anyhow::Error::new(InterruptedByHuman(info)));
    }
    Ok(())
}

/// 可被本机物理人类接管即时唤醒的等待（先注册 `notified()` 再检查状态，零唤醒丢失竞态）。
pub async fn sleep_interruptible(sess: &ActiveSession, dur: Duration) -> Result<()> {
    let notified = sess.interrupt_notify.notified();
    tokio::pin!(notified);
    check_interrupt(sess)?;
    if dur.is_zero() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = &mut notified => check_interrupt(sess),
        _ = tokio::time::sleep(dur) => check_interrupt(sess),
    }
}

#[inline]
fn check_opt(sess: Option<&ActiveSession>) -> Result<()> {
    if let Some(s) = sess {
        check_interrupt(s)?;
    }
    Ok(())
}

async fn sleep_opt(sess: Option<&ActiveSession>, dur: Duration) -> Result<()> {
    if let Some(s) = sess {
        sleep_interruptible(s, dur).await
    } else {
        tokio::time::sleep(dur).await;
        Ok(())
    }
}

#[inline]
fn rand_ms(min_ms: u64, max_ms: u64) -> Duration {
    if min_ms >= max_ms {
        return Duration::from_millis(min_ms);
    }
    let mut rng = rand::rng();
    Duration::from_millis(rng.random_range(min_ms..=max_ms))
}

/// Minimum-jerk 人类手部运动位置比例曲线：$s(t) = 10t^3 - 15t^4 + 6t^5$（起止速度与加速度均为 0，中段自然加速）。
#[inline]
pub fn minimum_jerk(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;
    t3 * (10.0 - 15.0 * t + 6.0 * t2)
}

/// 生成从 `(sx, sy)` 到 `(ex, ey)` 的三阶贝塞尔平滑轨迹点（归一化坐标 `[0.0, 1.0]`，最后一点精确落在目标点）。
pub fn build_bezier_path(sx: f32, sy: f32, ex: f32, ey: f32) -> Vec<(f32, f32)> {
    let dx = f64::from(ex) - f64::from(sx);
    let dy = f64::from(ey) - f64::from(sy);
    let dist = (dx * dx + dy * dy).sqrt();
    if dist < 0.0015 {
        return vec![(ex.clamp(0.0, 1.0), ey.clamp(0.0, 1.0))];
    }

    let mut rng = rand::rng();
    let steps: usize = if dist < 0.03 {
        rng.random_range(5..=7)
    } else if dist < 0.18 {
        rng.random_range(9..=14)
    } else {
        rng.random_range(14..=21)
    };

    // 法向量方向加轻微自然弧度偏移（手腕转动弧线），幅度随距离缩放并限制上限
    let nx = -dy / dist;
    let ny = dx / dist;
    let arc_scale = (dist * 0.14).min(0.045);
    let side = if rng.random_bool(0.5) { 1.0 } else { -1.0 };
    let offset1 = side * rng.random_range(0.25..=1.0) * arc_scale;
    let offset2 = side * rng.random_range(0.15..=0.85) * arc_scale;

    let c1x = f64::from(sx) + dx * rng.random_range(0.22..=0.36) + nx * offset1;
    let c1y = f64::from(sy) + dy * rng.random_range(0.22..=0.36) + ny * offset1;
    let c2x = f64::from(sx) + dx * rng.random_range(0.64..=0.80) + nx * offset2;
    let c2y = f64::from(sy) + dy * rng.random_range(0.64..=0.80) + ny * offset2;

    let mut pts = Vec::with_capacity(steps);
    for i in 1..=steps {
        if i == steps {
            pts.push((ex.clamp(0.0, 1.0), ey.clamp(0.0, 1.0)));
            break;
        }
        let raw_t = (i as f64) / (steps as f64);
        let s = minimum_jerk(raw_t);
        let inv = 1.0 - s;
        let bx = inv * inv * inv * f64::from(sx)
            + 3.0 * inv * inv * s * c1x
            + 3.0 * inv * s * s * c2x
            + s * s * s * f64::from(ex);
        let by = inv * inv * inv * f64::from(sy)
            + 3.0 * inv * inv * s * c1y
            + 3.0 * inv * s * s * c2y
            + s * s * s * f64::from(ey);

        // 中段微米级手部生理抖动，接近终点时收敛为 0
        let taper = (1.0 - raw_t) * raw_t * 4.0;
        let jx = rng.random_range(-0.0005..=0.0005) * taper;
        let jy = rng.random_range(-0.0005..=0.0005) * taper;
        pts.push(((bx + jx).clamp(0.0, 1.0) as f32, (by + jy).clamp(0.0, 1.0) as f32));
    }
    pts
}

fn send_one(svc: &ControllerService, sid: u32, event: InputEvent) -> Result<()> {
    svc.command(Command::Input {
        sid,
        events: vec![event],
    })
    .map_err(|e| anyhow!("{e}"))
}

/// 将光标沿拟人化贝塞尔曲线平滑移动到指定显示器的 `(tx, ty)`，并更新会话光标记忆。
pub async fn move_cursor(
    svc: &ControllerService,
    sess: &Arc<ActiveSession>,
    display: u8,
    tx: f32,
    ty: f32,
) -> Result<()> {
    let sid = sess.sid();
    let start = {
        let st = sess.state.lock().unwrap();
        match st.last_cursor {
            Some((d, x, y)) if d == display => (x, y),
            _ => {
                let mut rng = rand::rng();
                let ox: f32 = rng.random_range(-0.16..=0.16);
                let oy: f32 = rng.random_range(-0.14..=0.14);
                let sx = (tx + if ox.abs() < 0.04 { 0.08 } else { ox }).clamp(0.03, 0.97);
                let sy = (ty + if oy.abs() < 0.04 { 0.07 } else { oy }).clamp(0.03, 0.97);
                (sx, sy)
            }
        }
    };

    if (start.0 - tx).abs() > 0.001 || (start.1 - ty).abs() > 0.001 {
        check_interrupt(sess)?;
        send_one(
            svc,
            sid,
            InputEvent::MouseMove {
                x: start.0,
                y: start.1,
                stream: 0,
                window_id: None,
            },
        )?;
        sleep_interruptible(sess, rand_ms(8, 14)).await?;
    }

    let path = build_bezier_path(start.0, start.1, tx, ty);
    for (px, py) in path {
        check_interrupt(sess)?;
        send_one(
            svc,
            sid,
            InputEvent::MouseMove {
                x: px,
                y: py,
                stream: 0,
                window_id: None,
            },
        )?;
        sleep_interruptible(sess, rand_ms(8, 15)).await?;
    }

    sess.state.lock().unwrap().last_cursor = Some((display, tx, ty));
    Ok(())
}

/// 拟人化鼠标单击（平滑移动 → 视觉瞄准停顿 → 按下 → 真实微动驻留 → 抬起）。
pub async fn click(
    svc: &ControllerService,
    sess: &Arc<ActiveSession>,
    display: u8,
    tx: f32,
    ty: f32,
    button: MouseButton,
) -> Result<()> {
    let sid = sess.sid();
    move_cursor(svc, sess, display, tx, ty).await?;
    sleep_interruptible(sess, rand_ms(38, 82)).await?;
    check_interrupt(sess)?;
    send_one(svc, sid, InputEvent::MouseButton { button, down: true })?;
    if let Err(e) = sleep_interruptible(sess, rand_ms(48, 102)).await {
        let _ = send_one(svc, sid, InputEvent::ReleaseAll);
        return Err(e);
    }
    send_one(
        svc,
        sid,
        InputEvent::MouseButton {
            button,
            down: false,
        },
    )?;
    sleep_interruptible(sess, rand_ms(26, 55)).await?;
    Ok(())
}

/// 拟人化鼠标双击。
pub async fn double_click(
    svc: &ControllerService,
    sess: &Arc<ActiveSession>,
    display: u8,
    tx: f32,
    ty: f32,
) -> Result<()> {
    let sid = sess.sid();
    move_cursor(svc, sess, display, tx, ty).await?;
    sleep_interruptible(sess, rand_ms(38, 78)).await?;

    check_interrupt(sess)?;
    send_one(
        svc,
        sid,
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
        },
    )?;
    if let Err(e) = sleep_interruptible(sess, rand_ms(42, 76)).await {
        let _ = send_one(svc, sid, InputEvent::ReleaseAll);
        return Err(e);
    }
    send_one(
        svc,
        sid,
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
        },
    )?;

    sleep_interruptible(sess, rand_ms(72, 128)).await?;

    check_interrupt(sess)?;
    send_one(
        svc,
        sid,
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
        },
    )?;
    if let Err(e) = sleep_interruptible(sess, rand_ms(46, 84)).await {
        let _ = send_one(svc, sid, InputEvent::ReleaseAll);
        return Err(e);
    }
    send_one(
        svc,
        sid,
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
        },
    )?;
    sleep_interruptible(sess, rand_ms(30, 60)).await?;
    Ok(())
}

/// 拟人化鼠标拖拽（滑到起点 → 按下停顿 → 沿贝塞尔曲线拖到终点 → 停顿松开）。
pub async fn drag(
    svc: &ControllerService,
    sess: &Arc<ActiveSession>,
    display: u8,
    sx: f32,
    sy: f32,
    ex: f32,
    ey: f32,
) -> Result<()> {
    let sid = sess.sid();
    move_cursor(svc, sess, display, sx, sy).await?;
    sleep_interruptible(sess, rand_ms(45, 85)).await?;
    check_interrupt(sess)?;
    send_one(
        svc,
        sid,
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
        },
    )?;
    if let Err(e) = sleep_interruptible(sess, rand_ms(65, 115)).await {
        let _ = send_one(svc, sid, InputEvent::ReleaseAll);
        return Err(e);
    }

    let path = build_bezier_path(sx, sy, ex, ey);
    for (px, py) in path {
        if let Err(e) = check_interrupt(sess) {
            let _ = send_one(svc, sid, InputEvent::ReleaseAll);
            return Err(e);
        }
        send_one(
            svc,
            sid,
            InputEvent::MouseMove {
                x: px,
                y: py,
                stream: 0,
                window_id: None,
            },
        )?;
        if let Err(e) = sleep_interruptible(sess, rand_ms(10, 17)).await {
            let _ = send_one(svc, sid, InputEvent::ReleaseAll);
            return Err(e);
        }
    }
    sess.state.lock().unwrap().last_cursor = Some((display, ex, ey));

    if let Err(e) = sleep_interruptible(sess, rand_ms(48, 90)).await {
        let _ = send_one(svc, sid, InputEvent::ReleaseAll);
        return Err(e);
    }
    send_one(
        svc,
        sid,
        InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
        },
    )?;
    sleep_interruptible(sess, rand_ms(30, 60)).await?;
    Ok(())
}

/// 拟人化滚轮（分小段平滑滚动，不单帧灌入巨量滚轮计数）。
pub async fn scroll(
    svc: &ControllerService,
    sid: u32,
    sess: Option<&ActiveSession>,
    dx: i16,
    dy: i16,
) -> Result<()> {
    let steps = ((dx.unsigned_abs().max(dy.unsigned_abs()) / 120).clamp(1, 6)) as i16;
    let sx = dx / steps;
    let sy = dy / steps;
    let rx = dx - sx * (steps - 1);
    let ry = dy - sy * (steps - 1);
    for i in 0..steps {
        check_opt(sess)?;
        let cur_x = if i == steps - 1 { rx } else { sx };
        let cur_y = if i == steps - 1 { ry } else { sy };
        if cur_x != 0 || cur_y != 0 {
            send_one(svc, sid, InputEvent::Wheel { dx: cur_x, dy: cur_y })?;
            if steps > 1 {
                sleep_opt(sess, rand_ms(22, 45)).await?;
            }
        }
    }
    sleep_opt(sess, rand_ms(30, 60)).await?;
    Ok(())
}

/// 拟人化单键敲击（物理扫描码按下 → 随机驻留 `48~96ms` → 抬起）。
pub async fn key_press(
    svc: &ControllerService,
    sid: u32,
    sess: Option<&ActiveSession>,
    code: &str,
) -> Result<()> {
    check_opt(sess)?;
    send_one(
        svc,
        sid,
        InputEvent::Key {
            code: code.to_string(),
            down: true,
        },
    )?;
    if let Err(e) = sleep_opt(sess, rand_ms(48, 96)).await {
        let _ = send_one(svc, sid, InputEvent::ReleaseAll);
        return Err(e);
    }
    send_one(
        svc,
        sid,
        InputEvent::Key {
            code: code.to_string(),
            down: false,
        },
    )?;
    sleep_opt(sess, rand_ms(35, 75)).await?;
    Ok(())
}

/// 拟人化组合快捷键（修饰键依次按下并错开 `32~68ms` → 主键驻留 `50~94ms` → 逆序错开释放）。
pub async fn hotkey(
    svc: &ControllerService,
    sid: u32,
    sess: Option<&ActiveSession>,
    codes: &[String],
) -> Result<()> {
    if codes.is_empty() {
        return Ok(());
    }
    let mut pressed: Vec<String> = Vec::with_capacity(codes.len());
    for (idx, c) in codes.iter().enumerate() {
        if let Err(e) = check_opt(sess) {
            let _ = send_one(svc, sid, InputEvent::ReleaseAll);
            return Err(e);
        }
        if let Err(e) = send_one(
            svc,
            sid,
            InputEvent::Key {
                code: c.clone(),
                down: true,
            },
        ) {
            for p in pressed.into_iter().rev() {
                let _ = send_one(svc, sid, InputEvent::Key { code: p, down: false });
            }
            return Err(e);
        }
        pressed.push(c.clone());
        if idx + 1 < codes.len()
            && let Err(e) = sleep_opt(sess, rand_ms(34, 68)).await
        {
            let _ = send_one(svc, sid, InputEvent::ReleaseAll);
            return Err(e);
        }
    }

    if let Err(e) = sleep_opt(sess, rand_ms(50, 94)).await {
        let _ = send_one(svc, sid, InputEvent::ReleaseAll);
        return Err(e);
    }

    for (idx, p) in pressed.iter().rev().enumerate() {
        send_one(
            svc,
            sid,
            InputEvent::Key {
                code: p.clone(),
                down: false,
            },
        )?;
        if idx + 1 < pressed.len()
            && let Err(e) = sleep_opt(sess, rand_ms(24, 52)).await
        {
            let _ = send_one(svc, sid, InputEvent::ReleaseAll);
            return Err(e);
        }
    }
    sleep_opt(sess, rand_ms(45, 85)).await?;
    Ok(())
}

/// 对纯 ASCII 字符逐键发送真实硬件扫描码（带 Shift 错位按抬、自然驻留与键间抖动），
/// 不依赖 `McpManager`，供 MCP 与桌面控制台锁屏解锁共同复用。
pub async fn type_ascii_scancodes(svc: &ControllerService, sid: u32, text: &str) -> Result<()> {
    type_ascii_scancodes_inner(svc, sid, None, text).await
}

async fn type_ascii_scancodes_inner(
    svc: &ControllerService,
    sid: u32,
    sess: Option<&ActiveSession>,
    text: &str,
) -> Result<()> {
    for ch in text.chars() {
        check_opt(sess)?;
        let evs = keys::char_to_key_events(ch);
        let split = evs.len() / 2;
        for ev in &evs[..split] {
            send_one(svc, sid, ev.clone())?;
            if split > 1
                && let Err(e) = sleep_opt(sess, rand_ms(22, 45)).await
            {
                let _ = send_one(svc, sid, InputEvent::ReleaseAll);
                return Err(e);
            }
        }
        if let Err(e) = sleep_opt(sess, rand_ms(45, 92)).await {
            let _ = send_one(svc, sid, InputEvent::ReleaseAll);
            return Err(e);
        }
        for ev in &evs[split..] {
            send_one(svc, sid, ev.clone())?;
            if split > 1
                && let Err(e) = sleep_opt(sess, rand_ms(18, 38)).await
            {
                let _ = send_one(svc, sid, InputEvent::ReleaseAll);
                return Err(e);
            }
        }
        sleep_opt(sess, rand_ms(62, 138)).await?;
    }
    Ok(())
}

/// 拟人化文本输入：
/// * `"paste"`（默认 `"auto"` 对任意界面文本同样优先采用）：把文本写入远端系统剪贴板后，使用真实物理扫描码
///   执行拟人化 `Ctrl+V`（macOS 为 `Cmd+V`），既**彻底杜绝 `VK_PACKET` (`KEYEVENTF_UNICODE`) / `keycode=0` 风控特征**，
///   又完全不受远端中文输入法候选框拦截字母的影响；
/// * `"scancode"`：对纯 ASCII 字符逐键发送真实硬件扫描码（带 Shift 错位按抬、单键 `45~92ms` 驻留与键间 `62~138ms` 抖动），
///   适合禁止粘贴的输入框。
pub async fn type_text(
    svc: &ControllerService,
    mgr: &Arc<McpManager>,
    sess: &Arc<ActiveSession>,
    text: &str,
    mode: Option<&str>,
) -> Result<()> {
    if text.contains(['\r', '\n']) {
        bail!(
            "`type_text` does not allow embedded CR/LF (which can prematurely send chat messages); split lines and use hotkey [\"Shift\", \"Enter\"] for newline or key_press \"Enter\" to submit"
        );
    }
    if text.is_empty() {
        return Ok(());
    }
    if text.len() > MAX_CLIPBOARD_TEXT {
        bail!("`text` exceeds maximum length");
    }

    let sid = sess.sid();
    let platform = sess.state.lock().unwrap().platform;
    let raw_mode = mode.unwrap_or("auto");
    let use_scancode = match raw_mode {
        "scancode" => {
            if !text.is_ascii() {
                bail!("`typing_mode: \"scancode\"` only supports ASCII text; use `\"auto\"` or `\"paste\"` for Unicode/CJK text");
            }
            true
        }
        "paste" | "auto" => false,
        other => bail!("unsupported `typing_mode` {other:?}; expected \"auto\", \"paste\", or \"scancode\""),
    };

    if use_scancode {
        return type_ascii_scancodes_inner(svc, sid, Some(sess.as_ref()), text).await;
    }

    check_interrupt(sess)?;
    // Snapshot remote clipboard before paste so we never clobber copied text, screenshots, or staged files
    let prev_clip = mgr.read_clipboard_full(sess).await.ok();
    check_interrupt(sess)?;
    if raw_mode == "auto"
        && let Some((
            ClipboardKind::Files
            | ClipboardKind::Image
            | ClipboardKind::Other
            | ClipboardKind::Unknown(_),
            _,
        )) = &prev_clip
    {
        // Protect user's copied files / screenshot on clipboard: avoid overwriting clipboard altogether!
        if text.is_ascii() {
            return type_ascii_scancodes_inner(svc, sid, Some(sess.as_ref()), text).await;
        }
        for ch in text.chars() {
            check_interrupt(sess)?;
            send_one(
                svc,
                sid,
                InputEvent::Text {
                    text: ch.to_string(),
                },
            )?;
            sleep_interruptible(sess, rand_ms(42, 84)).await?;
        }
        sleep_interruptible(sess, rand_ms(140, 240)).await?;
        return Ok(());
    }

    // Non-destructive clipboard + humanized physical Ctrl+V / Cmd+V paste (zero VK_PACKET, zero IME interference)
    check_interrupt(sess)?;
    mgr.write_transient_clipboard(sess, Some(text.to_string()))
        .await?;
    // TransientClipboard 走 Bulk 通道而粘贴按键走 Control 通道：轮询确认远端剪贴板已落盘后再触发 Ctrl+V/Cmd+V，
    // 防止网络拥塞或异步剪贴板线程未完成时误贴旧内容。
    let mcp_ver = sess.state.lock().unwrap().mcp_version;
    if mcp_ver >= 2 {
        let mut confirmed = false;
        for attempt in 0..8 {
            sleep_interruptible(
                sess,
                if attempt == 0 {
                    Duration::from_millis(25)
                } else {
                    Duration::from_millis(45)
                },
            )
            .await?;
            if let Ok((ClipboardKind::Text | ClipboardKind::Legacy, cur)) =
                mgr.read_clipboard_full(sess).await
                && cur == text
            {
                confirmed = true;
                break;
            }
        }
        if !confirmed {
            bail!("timed out confirming remote clipboard write before paste; aborted to avoid pasting stale clipboard content");
        }
    } else {
        sleep_interruptible(sess, rand_ms(95, 155)).await?;
    }

    let mod_key = if platform == Platform::Mac {
        "MetaLeft"
    } else {
        "ControlLeft"
    };
    hotkey(
        svc,
        sid,
        Some(sess.as_ref()),
        &[mod_key.to_string(), "KeyV".to_string()],
    )
    .await?;
    // Allow target app to finish reading WM_PASTE / NSPasteboard before restoring previous clipboard
    sleep_interruptible(sess, rand_ms(125, 175)).await?;

    // 仅当远端剪贴板内容仍等于刚刚写入的临时文本时才恢复旧剪贴板，避免覆盖用户或目标应用期间复制的新内容
    let still_ours = match mgr.read_clipboard_full(sess).await {
        Ok((ClipboardKind::Text | ClipboardKind::Legacy, cur)) => cur == text,
        _ => false,
    };
    if still_ours && sess.peek_interrupt().is_none() {
        match prev_clip {
            Some((ClipboardKind::Text, prev)) => {
                let _ = mgr.write_transient_clipboard(sess, Some(prev)).await;
            }
            Some((ClipboardKind::Empty, _)) => {
                let _ = mgr.write_transient_clipboard(sess, None).await;
            }
            Some((ClipboardKind::Legacy, prev)) if !prev.is_empty() => {
                let _ = mgr.write_transient_clipboard(sess, Some(prev)).await;
            }
            _ => {}
        }
    }

    // Remaining human reading/confirmation settle pause after pasting text
    sleep_interruptible(sess, rand_ms(85, 155)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bezier_path_is_smooth_bounded_and_lands_exact() {
        let path = build_bezier_path(0.12, 0.25, 0.78, 0.66);
        assert!(path.len() >= 14 && path.len() <= 21);
        for &(x, y) in &path {
            assert!((0.0..=1.0).contains(&x));
            assert!((0.0..=1.0).contains(&y));
        }
        assert_eq!(*path.last().unwrap(), (0.78, 0.66));
    }

    #[test]
    fn minimum_jerk_boundary_conditions() {
        assert!((minimum_jerk(0.0) - 0.0).abs() < 1e-9);
        assert!((minimum_jerk(0.5) - 0.5).abs() < 1e-9);
        assert!((minimum_jerk(1.0) - 1.0).abs() < 1e-9);
    }
}
