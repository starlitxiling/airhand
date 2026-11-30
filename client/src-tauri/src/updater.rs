//! 托盘菜单“检查更新…”：查询 GitHub Releases 最新版本并弹出原生提示框。
//!
//! * 在后台线程调用系统自带的 `curl`（macOS `/usr/bin/curl`、Windows 10/11 `curl.exe`、Linux `curl`）
//!   请求 `https://api.github.com/repos/starlitxiling/airhand/releases/latest`，无需额外 TLS/HTTP 依赖，
//!   同时天然遵循系统代理设置；
//! * 用纯逻辑版本号比较 [`is_newer`] 判断是否发现更新，兼容标准 SemVer（含 `-alpha`/`-beta`/`-rc` 预发布版）
//!   以及本仓库的自定义发行标签（如 `v0.3.1-custom.1` → `v0.3.1-custom.2` → `v0.3.2`）；
//! * 用 [`CHECKING`] 原子锁防止重复点击并发拉起多个请求或叠加多个原生弹窗；
//! * macOS 在主线程弹出 `NSAlert`（与 [`crate::uninstall`] 一致），Windows 弹出 `MessageBoxW` 并通过
//!   `ShellExecuteW` 打开下载页面。

use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use serde::Deserialize;
use tauri::AppHandle;
use tracing::{info, warn};

const RELEASES_API_URL: &str = "https://api.github.com/repos/starlitxiling/airhand/releases/latest";
const RELEASES_PAGE_URL: &str = "https://github.com/starlitxiling/airhand/releases/latest";

static CHECKING: AtomicBool = AtomicBool::new(false);

struct CheckGuard;

impl Drop for CheckGuard {
    fn drop(&mut self) {
        CHECKING.store(false, AtomicOrdering::Release);
    }
}

#[derive(Debug, Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseInfo {
    tag_name: String,
    html_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateOutcome {
    Available {
        current: String,
        latest: String,
        url: String,
    },
    UpToDate {
        current: String,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ident {
    Num(u64),
    Text(String),
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
            (Ident::Num(_), Ident::Text(_)) => Ordering::Less,
            (Ident::Text(_), Ident::Num(_)) => Ordering::Greater,
            (Ident::Text(a), Ident::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum VersionSuffix {
    /// 标准预发布后缀（如 `-alpha.1` / `-beta.2` / `-rc.1`），排在正式版之前。
    PreRelease(Vec<Ident>),
    /// 无后缀的正式版（如 `0.3.1`）。
    Release,
    /// 自定义/后续修订后缀（如 `-custom.1` / `-custom.2`），排在同主版本的正式版之后、下一个版本号之前。
    PostRelease(Vec<Ident>),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    suffix: VersionSuffix,
}

fn is_prerelease_ident(ident: &Ident) -> bool {
    let Ident::Text(s) = ident else {
        return false;
    };
    matches!(
        s.as_str(),
        "alpha"
            | "a"
            | "beta"
            | "b"
            | "rc"
            | "pre"
            | "preview"
            | "dev"
            | "nightly"
            | "canary"
            | "snapshot"
    ) || ["alpha", "beta", "rc", "pre"].iter().any(|prefix| {
        s.strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    // 忽略 SemVer 构建元数据（+...）
    let without_build = stripped.split('+').next()?;
    let (core, suffix_raw) = match without_build.split_once('-') {
        Some((c, s)) => (c, Some(s)),
        None => (without_build, None),
    };

    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next()?.parse::<u64>().ok()?;
    let patch = match nums.next() {
        Some(p) => p.parse::<u64>().ok()?,
        None => 0,
    };
    if nums.next().is_some() {
        return None;
    }

    let suffix = match suffix_raw {
        None => VersionSuffix::Release,
        Some(s) => {
            if s.is_empty() {
                return None;
            }
            let mut idents = Vec::new();
            for part in s.split('.') {
                if part.is_empty() {
                    return None;
                }
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    idents.push(Ident::Num(part.parse::<u64>().ok()?));
                } else {
                    idents.push(Ident::Text(part.to_ascii_lowercase()));
                }
            }
            if is_prerelease_ident(&idents[0]) {
                VersionSuffix::PreRelease(idents)
            } else {
                VersionSuffix::PostRelease(idents)
            }
        }
    };

    Some(ParsedVersion {
        major,
        minor,
        patch,
        suffix,
    })
}

/// 比较当前版本 `current` 与远端 GitHub Release 标签 `latest_tag`；仅当远端版本严格更新时返回 `true`。
pub(crate) fn is_newer(current: &str, latest_tag: &str) -> bool {
    match (parse_version(current), parse_version(latest_tag)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

fn is_safe_release_url(url: &str) -> bool {
    url.starts_with("https://github.com/")
        && !url
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
}

fn resolve_release_url(url: &str) -> String {
    let trimmed = url.trim();
    if is_safe_release_url(trimmed) {
        trimmed.to_owned()
    } else {
        RELEASES_PAGE_URL.to_owned()
    }
}

fn parse_release_json(bytes: &[u8]) -> Result<ReleaseInfo, String> {
    let parsed: ReleaseResponse =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid GitHub release JSON: {e}"))?;
    let tag_name = parsed.tag_name.trim().to_owned();
    if tag_name.is_empty() {
        return Err("GitHub release response missing tag_name".into());
    }
    let html_url = resolve_release_url(&parsed.html_url);
    Ok(ReleaseInfo { tag_name, html_url })
}

fn curl_bin() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "/usr/bin/curl"
    }
    #[cfg(windows)]
    {
        "curl.exe"
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        "curl"
    }
}

fn fetch_latest_release() -> Result<ReleaseInfo, String> {
    let mut cmd = std::process::Command::new(curl_bin());
    cmd.args([
        "--silent",
        "--show-error",
        "--fail",
        "--location",
        "--max-time",
        "10",
        "--connect-timeout",
        "5",
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        "User-Agent: Airhand",
        RELEASES_API_URL,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW.0);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {}: {e}", curl_bin()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if stderr.is_empty() {
            return Err(format!("curl exited with {}", out.status));
        }
        return Err(stderr);
    }
    parse_release_json(&out.stdout)
}

fn evaluate_release(current: &str, result: Result<ReleaseInfo, String>) -> UpdateOutcome {
    match result {
        Ok(release) => {
            if is_newer(current, &release.tag_name) {
                UpdateOutcome::Available {
                    current: current.to_owned(),
                    latest: release.tag_name,
                    url: release.html_url,
                }
            } else {
                UpdateOutcome::UpToDate {
                    current: current.to_owned(),
                }
            }
        }
        Err(reason) => UpdateOutcome::Failed(reason),
    }
}

/// 异步触发一次 GitHub Releases 更新检查并展示原生对话框（防重复点击并发执行）。
pub fn check_for_updates(app: &AppHandle) {
    if CHECKING
        .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
        .is_err()
    {
        return;
    }
    let guard = CheckGuard;
    let handle = app.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("airhand-update-check".into())
        .spawn(move || {
            let current = crate::config::VERSION;
            let result = fetch_latest_release();
            match &result {
                Ok(rel) => info!(current, latest = %rel.tag_name, "checked for updates"),
                Err(err) => warn!("update check failed: {err}"),
            }
            let outcome = evaluate_release(current, result);
            present_outcome(&handle, outcome, guard);
        })
    {
        warn!("can't spawn update check thread: {e}");
    }
}

#[cfg(target_os = "macos")]
fn present_outcome(app: &AppHandle, outcome: UpdateOutcome, guard: CheckGuard) {
    if let Err(e) = app.run_on_main_thread(move || {
        let _guard = guard;
        show_macos_dialog(&outcome);
    }) {
        warn!("can't present macOS update dialog on main thread: {e}");
    }
}

#[cfg(target_os = "macos")]
fn show_macos_dialog(outcome: &UpdateOutcome) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSAlertStyle};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    match outcome {
        UpdateOutcome::Available {
            current,
            latest,
            url,
        } => {
            alert.setAlertStyle(NSAlertStyle::Informational);
            alert.setMessageText(&NSString::from_str(&tr!(
                "发现新版本 {latest}",
                "New version available: {latest}"
            )));
            alert.setInformativeText(&NSString::from_str(&tr!(
                "当前版本为 v{current}。可以前往 GitHub Releases 页面下载最新版 Airhand。",
                "You are currently running v{current}. Visit GitHub Releases to download the latest Airhand."
            )));
            alert.addButtonWithTitle(&NSString::from_str(&tr!("前往下载", "Download")));
            alert.addButtonWithTitle(&NSString::from_str(&tr!("取消", "Cancel")));
            crate::tray::front_panel(mtm, &alert.window());
            if alert.runModal() == NSAlertFirstButtonReturn {
                open_url(url);
            }
        }
        UpdateOutcome::UpToDate { current } => {
            alert.setAlertStyle(NSAlertStyle::Informational);
            alert.setMessageText(&NSString::from_str(&tr!(
                "当前已是最新版本",
                "You're up to date"
            )));
            alert.setInformativeText(&NSString::from_str(&tr!(
                "当前已是最新版本（v{current}）。",
                "Airhand v{current} is already the latest version."
            )));
            alert.addButtonWithTitle(&NSString::from_str(&tr!("好", "OK")));
            crate::tray::front_panel(mtm, &alert.window());
            alert.runModal();
        }
        UpdateOutcome::Failed(reason) => {
            alert.setAlertStyle(NSAlertStyle::Warning);
            alert.setMessageText(&NSString::from_str(&tr!(
                "检查更新失败",
                "Update check failed"
            )));
            alert.setInformativeText(&NSString::from_str(&tr!(
                "无法从 GitHub 获取最新版本信息（{reason}）。请检查网络连接后重试。",
                "Couldn't check GitHub for the latest release ({reason}). Please check your network connection and try again."
            )));
            alert.addButtonWithTitle(&NSString::from_str(&tr!("好", "OK")));
            crate::tray::front_panel(mtm, &alert.window());
            alert.runModal();
        }
    }
}

#[cfg(windows)]
fn present_outcome(_app: &AppHandle, outcome: UpdateOutcome, _guard: CheckGuard) {
    use windows::Win32::UI::WindowsAndMessaging::{
        IDOK, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND, MB_TOPMOST,
        MessageBoxW,
    };
    use windows::core::HSTRING;

    let title = HSTRING::from(tr!("Airhand 更新", "Airhand Update"));
    match outcome {
        UpdateOutcome::Available {
            current,
            latest,
            url,
        } => {
            let text = HSTRING::from(tr!(
                "发现新版本 {latest}（当前版本 v{current}）。\n\n点击“确定”前往 GitHub Releases 页面下载。",
                "New version {latest} is available (current: v{current}).\n\nClick OK to open the GitHub Releases page."
            ));
            let res = unsafe {
                MessageBoxW(
                    None,
                    &text,
                    &title,
                    MB_OKCANCEL | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
                )
            };
            if res == IDOK {
                open_url(&url);
            }
        }
        UpdateOutcome::UpToDate { current } => {
            let text = HSTRING::from(tr!(
                "当前已是最新版本（v{current}）。",
                "Airhand v{current} is already the latest version."
            ));
            unsafe {
                MessageBoxW(
                    None,
                    &text,
                    &title,
                    MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
                );
            }
        }
        UpdateOutcome::Failed(reason) => {
            let text = HSTRING::from(tr!(
                "无法从 GitHub 获取最新版本信息（{reason}）。\n\n请检查网络连接后重试。",
                "Couldn't check GitHub for the latest release ({reason}).\n\nPlease check your network connection and try again."
            ));
            unsafe {
                MessageBoxW(
                    None,
                    &text,
                    &title,
                    MB_OK | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
                );
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn present_outcome(_app: &AppHandle, outcome: UpdateOutcome, _guard: CheckGuard) {
    match outcome {
        UpdateOutcome::Available {
            current,
            latest,
            url,
        } => {
            let text = tr!(
                "发现新版本 {latest}（当前版本 v{current}）。是否前往 GitHub Releases 页面下载？",
                "New version {latest} is available (current: v{current}). Open GitHub Releases?"
            );
            let title = tr!("Airhand 更新", "Airhand Update");
            if let Ok(status) = std::process::Command::new("zenity")
                .args(["--question", "--title", &title, "--text", &text])
                .status()
            {
                if status.success() {
                    open_url(&url);
                }
            } else {
                let _ = std::process::Command::new("notify-send")
                    .args([&title, &text])
                    .spawn();
            }
        }
        UpdateOutcome::UpToDate { current } => {
            let title = tr!("Airhand 更新", "Airhand Update");
            let text = tr!(
                "当前已是最新版本（v{current}）。",
                "Airhand v{current} is already the latest version."
            );
            let _ = std::process::Command::new("zenity")
                .args(["--info", "--title", &title, "--text", &text])
                .status()
                .or_else(|_| {
                    std::process::Command::new("notify-send")
                        .args([&title, &text])
                        .status()
                });
        }
        UpdateOutcome::Failed(reason) => {
            let title = tr!("Airhand 更新", "Airhand Update");
            let text = tr!(
                "检查更新失败（{reason}）。",
                "Update check failed ({reason})."
            );
            let _ = std::process::Command::new("zenity")
                .args(["--warning", "--title", &title, "--text", &text])
                .status()
                .or_else(|_| {
                    std::process::Command::new("notify-send")
                        .args([&title, &text])
                        .status()
                });
        }
    }
}

fn open_url(url: &str) {
    let target = resolve_release_url(url);
    #[cfg(target_os = "macos")]
    {
        if let Err(e) = std::process::Command::new("/usr/bin/open")
            .arg(&target)
            .spawn()
        {
            warn!("can't open release URL {target}: {e}");
        }
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{HSTRING, PCWSTR, w};

        let file = HSTRING::from(target.as_str());
        let res = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &file,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if (res.0 as isize) <= 32 {
            warn!(
                "ShellExecuteW failed to open release URL {target}: {:?}",
                res.0
            );
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if let Err(e) = std::process::Command::new("xdg-open").arg(&target).spawn() {
            warn!("can't open release URL {target}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_and_custom_tags() {
        // 基本主/次/修订版本比较
        assert!(!is_newer("0.3.1", "v0.3.1"));
        assert!(!is_newer("0.3.1", "0.3.1"));
        assert!(!is_newer("0.3.1", "V0.3.1"));
        assert!(is_newer("0.3.1", "v0.3.2"));
        assert!(is_newer("0.3.1", "v0.4.0"));
        assert!(is_newer("0.3.1", "v1.0.0"));
        assert!(is_newer("0.3.1", "v0.4"));
        assert!(!is_newer("0.3.2", "v0.3.1"));
        assert!(!is_newer("1.0.0", "v0.9.9"));

        // 本仓库自定义发行标签：0.3.1 < v0.3.1-custom.1 < v0.3.1-custom.2 < v0.3.1-custom.10 < v0.3.2
        assert!(is_newer("0.3.1", "v0.3.1-custom.1"));
        assert!(is_newer("0.3.1-custom.1", "v0.3.1-custom.2"));
        assert!(is_newer("0.3.1-custom.2", "v0.3.1-custom.10"));
        assert!(is_newer("0.3.1-custom.2", "v0.3.2"));
        assert!(!is_newer("0.3.1-custom.2", "v0.3.1-custom.2"));
        assert!(!is_newer("0.3.1-custom.2", "v0.3.1-custom.1"));
        assert!(!is_newer("0.3.1-custom.1", "v0.3.1"));
        assert!(!is_newer("0.3.2", "v0.3.1-custom.99"));
    }

    #[test]
    fn compares_prerelease_and_build_metadata() {
        // 标准 SemVer 预发布版排在同版本正式版之前
        assert!(!is_newer("0.3.1", "v0.3.1-alpha.1"));
        assert!(!is_newer("0.3.1", "v0.3.1-beta.2"));
        assert!(!is_newer("0.3.1", "v0.3.1-rc.1"));
        assert!(!is_newer("0.3.1", "v0.3.1-rc1"));
        assert!(is_newer("0.3.1-alpha.1", "v0.3.1-beta.1"));
        assert!(is_newer("0.3.1-rc.1", "v0.3.1-rc.2"));
        assert!(is_newer("0.3.1-rc.2", "v0.3.1"));
        assert!(is_newer("0.3.1-rc.2", "v0.3.1-custom.1"));
        assert!(is_newer("0.3.1", "v0.3.2-rc.1"));

        // 忽略 +build 元数据
        assert!(!is_newer("0.3.1", "v0.3.1+20261130"));
        assert!(is_newer("0.3.1+abc", "v0.3.2+def"));
    }

    #[test]
    fn rejects_malformed_version_tags() {
        assert!(!is_newer("0.3.1", ""));
        assert!(!is_newer("0.3.1", "latest"));
        assert!(!is_newer("0.3.1", "v0.3.1.4"));
        assert!(!is_newer("0.3.1", "v0.3.1-"));
        assert!(!is_newer("0.3.1", "v0.3.1-custom..1"));
        assert!(!is_newer("bad", "v0.3.2"));
    }

    #[test]
    fn parses_release_json_and_sanitizes_url() {
        let ok = parse_release_json(
            br#"{"tag_name":"v0.3.1-custom.2","html_url":"https://github.com/starlitxiling/airhand/releases/tag/v0.3.1-custom.2"}"#,
        )
        .unwrap();
        assert_eq!(ok.tag_name, "v0.3.1-custom.2");
        assert_eq!(
            ok.html_url,
            "https://github.com/starlitxiling/airhand/releases/tag/v0.3.1-custom.2"
        );

        // 非 GitHub HTTPS 链接或缺失 html_url 时安全回退到官方 Releases 页
        let fallback =
            parse_release_json(br#"{"tag_name":"v0.3.2","html_url":"javascript:alert(1)"}"#)
                .unwrap();
        assert_eq!(fallback.html_url, RELEASES_PAGE_URL);

        let missing_url = parse_release_json(br#"{"tag_name":"v0.3.2"}"#).unwrap();
        assert_eq!(missing_url.html_url, RELEASES_PAGE_URL);

        assert!(parse_release_json(br#"{"tag_name":"   "}"#).is_err());
        assert!(parse_release_json(b"not json").is_err());
    }

    #[test]
    fn evaluates_update_outcomes() {
        let rel = ReleaseInfo {
            tag_name: "v0.3.2".into(),
            html_url: "https://github.com/starlitxiling/airhand/releases/tag/v0.3.2".into(),
        };
        assert_eq!(
            evaluate_release("0.3.1", Ok(rel.clone())),
            UpdateOutcome::Available {
                current: "0.3.1".into(),
                latest: "v0.3.2".into(),
                url: "https://github.com/starlitxiling/airhand/releases/tag/v0.3.2".into(),
            }
        );
        assert_eq!(
            evaluate_release("0.3.2", Ok(rel)),
            UpdateOutcome::UpToDate {
                current: "0.3.2".into(),
            }
        );
        assert_eq!(
            evaluate_release("0.3.1", Err("timeout".into())),
            UpdateOutcome::Failed("timeout".into())
        );
    }
}
