//! 配置。
//!
//! * 中转服务器地址和证书指纹的**默认值编译进程序**：构建时用环境变量覆盖，或者修改下面的默认值：
//!
//!   ```powershell
//!   $env:AIRHAND_SERVER="relay.example.com:4433"
//!   $env:AIRHAND_SERVER_FP="<服务器日志中打印的证书 SHA-256 指纹>"
//!   npm run tauri build
//!   ```
//!
//! * **配置文件 `config.toml`**（见 [`Settings`]）：可以手动改服务器地址和指纹；还保存着服务器分配的控制码
//!   （固定不变，见 `airhand_proto::signal` 的"固定控制码"）、控制台的"我的设备"（见 [`crate::devices`]），
//!   Windows 上还有开机自动启动（macOS 上是登录时自动启动的记录，见 [`autostart_default_pending`]），
//!   托盘菜单、控制台里选的界面语言（`language`，见 [`crate::i18n`]）。所有数据都只在这一个文件里。位置（见 [`path`]）：
//!   * Windows：程序所在目录（安装目录）。文件由系统服务里的被控端维护（见 [`crate::winsvc`]），
//!     托盘进程没有写权限，控制台保存设备时经命名管道交给它写；
//!   * macOS：`~/Library/Application Support/app.airhand.client/`；Linux：`~/.config/airhand/`。只有本账户能读写（600）。
//! * 文件由 Airhand 维护，手动修改的内容和注释都会保留；改了设置要重新启动 Airhand 才生效。
//! * 文件不存在时（第一次运行、被删掉了）按默认配置重新生成：启动时检查一次，运行中每隔几秒检查一次（[`keep_file`]），
//!   控制码、开机自动启动、界面语言、我的设备、记下的服务器指纹从删掉之前的内容接着用，不会丢。
//! * 没有设置服务器证书指纹时，第一次连上服务器时记下它的指纹（`[server_trust]`，见 [`FileTrust`]），
//!   之后证书变了就拒绝连接。
//! * 端到端加密（见 `airhand_proto::handshake`）：本机作为被控端的身份密钥和配对码（`[host]`）、配对过的控制端
//!   （`[[paired]]`）、控制台的身份密钥（`[controller]`，Windows 上每个账户一把），也都在这个文件里，
//!   密钥和配对码加密保存（见 [`secret`]）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use airhand_link::LinkConfig;
use airhand_link::net::{MemoryTrust, Trust, TrustStore, format_fingerprint, parse_fingerprint};
use airhand_link::secure::Identity;
use airhand_proto::signal::Reclaim;
use anyhow::Result;
use toml_edit::{DocumentMut, Item};
use tracing::{error, info, warn};

use crate::i18n::Lang;

/// 编译进程序的中转服务器地址 `host:port`（UDP），`config.toml` 里没有设置时使用。
pub const DEFAULT_SERVER: &str = match option_env!("AIRHAND_SERVER") {
    Some(v) => v,
    None => "127.0.0.1:4433",
};

/// 编译进程序的服务器证书 SHA-256 指纹（64 位十六进制，允许用 `:` 或空白分隔），`config.toml` 里没有设置时使用。
///
/// * 非空：严格校验，指纹不符直接拒绝连接（防中间人）。
/// * 为空：第一次连上服务器时记下它的指纹（`[server_trust]`），之后只认它。
pub const DEFAULT_SERVER_FP: &str = match option_env!("AIRHAND_SERVER_FP") {
    Some(v) => v,
    None => "",
};

// 指纹写错了在编译时就报错，而不是等到运行时连不上服务器（规则与 airhand_link::net::parse_fingerprint 相同）
const _: () = assert!(
    fingerprint_is_valid(DEFAULT_SERVER_FP),
    "AIRHAND_SERVER_FP must be the 64 hex digit fingerprint printed in the server log (`:` and spaces are allowed)"
);

const fn fingerprint_is_valid(s: &str) -> bool {
    let b = s.as_bytes();
    let (mut i, mut digits) = (0, 0);
    while i < b.len() {
        if b[i].is_ascii_hexdigit() {
            digits += 1;
        } else if !(b[i] == b':' || b[i].is_ascii_whitespace()) {
            return false;
        }
        i += 1;
    }
    digits == 0 || digits == 64
}

/// 产品版本
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 隐私屏历史壁纸最多保存条数（最近使用在前）
pub const MAX_PRIVACY_WALLPAPER_HISTORY: usize = 10;

/// 配置文件名
#[cfg_attr(test, allow(dead_code))]
pub const FILE_NAME: &str = "config.toml";

/// 与 tauri.conf.json 的 `identifier` 相同：macOS 上配置目录以它命名（Apple 的建议）
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const BUNDLE_ID: &str = "app.airhand.client";

/// 卸载中（见 [`freeze`]）：不再写配置文件，删掉了也不再重新生成
static FROZEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 运行中多久检查一次配置文件还在不在
const KEEP_CHECK: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(3)
};

/// 进程启动时读到的配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// 中转服务器地址（`server`）
    pub server: String,
    /// 中转服务器证书指纹（`server_fp`），空字符串表示第一次连接时记下（见 [`FileTrust`]）
    pub server_fp: String,
    /// 开机自动启动（`autostart`，Windows 安装版）。macOS 上以系统设置为准，这一项只是记录（见 [`autostart_default_pending`]）
    pub autostart: bool,
    /// 界面语言（`language`）：托盘菜单、控制台里选过的。`None`：没选过，跟随系统语言
    pub language: Option<Lang>,
    /// 隐私屏自定义壁纸路径（`privacy_wallpaper`）：`None` 表示纯黑屏
    pub privacy_wallpaper: Option<String>,
    /// 隐私屏历史壁纸路径列表（`privacy_wallpaper_history`，最近使用在前，最多 10 张）
    pub privacy_wallpaper_history: Vec<String>,
    /// macOS 被控端自动接收文件的目标目录（`auto_receive_dir`）：`None` 表示手动点击托盘接收
    pub auto_receive_dir: Option<String>,
    /// 物理副屏息屏待命模式（`secondary_standby`）：保持扩展拓扑不拆，闲时黑幕降背光并锁大屏鼠标边缘，借屏时零黑屏秒切
    pub secondary_standby: bool,
    /// iPad / 虚拟扩展副屏热待命模式（`ipad_warm_standby`）：后台保持虚拟副屏挂载，闲时锁鼠标边缘，扫码秒连且主屏零闪烁
    pub ipad_warm_standby: bool,
    /// 物理副屏相对于主大屏的排列位置（`secondary_placement`，如 `"bottom:0.50"`）
    pub secondary_placement: Option<String>,
    /// iPad / 虚拟扩展副屏相对于主大屏的排列位置（`ipad_placement`，如 `"bottom:0.50"`）
    pub ipad_placement: Option<String>,
    /// Windows 多屏缩放比例自动对齐主屏（`match_primary_dpi`，默认 `true`）：解决 4K 大屏与 1080p 副屏 / iPad 虚拟屏混排时跨屏截图截不全与跨屏窗口缩放跳变
    pub match_primary_dpi: bool,
    /// 启动 Airhand 时自动在后台开启 iPad 无线副屏局域网服务（`ipad_display_autostart`，默认未显式配置时在已有持久令牌后自动保持开启），iPad 主屏幕图标随时一键直连免重新扫码
    pub ipad_display_autostart: bool,
    /// `config.toml` 中是否显式配置了 `ipad_display_autostart`（显式设为 `false` 时即使已有持久令牌也不自动启动）
    ipad_display_autostart_explicit: bool,
    /// 服务器分配的控制码和加密过的密钥（`[code]`），用 [`Settings::code`] 解开
    saved_code: Option<(i64, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: DEFAULT_SERVER.to_string(),
            server_fp: DEFAULT_SERVER_FP.to_string(),
            autostart: true,
            language: None,
            privacy_wallpaper: None,
            privacy_wallpaper_history: Vec::new(),
            auto_receive_dir: None,
            secondary_standby: false,
            ipad_warm_standby: false,
            secondary_placement: None,
            ipad_placement: None,
            match_primary_dpi: true,
            ipad_display_autostart: false,
            ipad_display_autostart_explicit: false,
            saved_code: None,
        }
    }
}

impl Settings {
    /// 保存的控制码和取回它用的密钥。密钥只有保存它的账户（安装版是服务里的被控端，SYSTEM）解得开，
    /// 解不开（例如配置文件是从别的电脑拷来的）时返回 `None`：让服务器重新分配一个
    pub fn code(&self) -> Option<Reclaim> {
        let (code, secret) = self.saved_code.as_ref()?;
        match (u32::try_from(*code), secret::open(secret)) {
            (Ok(code), Ok(secret)) => Some(Reclaim { code, secret }),
            (_, Err(e)) => {
                warn!("can't use the saved control code ({e:#}), getting a new one");
                None
            }
            _ => {
                warn!("invalid saved control code {code}, getting a new one");
                None
            }
        }
    }
}

/// 配置文件的路径：
/// * Windows：程序所在目录（安装目录）下的 `config.toml`，被控端（系统服务）和所有账户共用；
/// * macOS：`~/Library/Application Support/app.airhand.client/config.toml`（Apple 的建议：
///   Application Support 下以 bundle ID 命名的目录）；
/// * Linux：`$XDG_CONFIG_HOME/airhand/config.toml`，默认 `~/.config/airhand/config.toml`（XDG 基础目录规范）。
///
/// 找不到用户目录时（极少见）返回 `None`：这次运行不保存任何东西
pub fn path() -> Option<PathBuf> {
    #[cfg(all(windows, not(test)))]
    {
        let exe = std::env::current_exe().ok()?;
        Some(exe.parent()?.join(FILE_NAME))
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let base = dirs::config_dir()?;
        #[cfg(target_os = "macos")]
        let dir = base.join(BUNDLE_ID);
        #[cfg(not(target_os = "macos"))]
        let dir = base.join("airhand");
        Some(dir.join(FILE_NAME))
    }
    // 测试默认不读写配置文件（每次都是新的控制码）；测试配置文件本身时在那个测试的线程里指定一个临时路径
    #[cfg(test)]
    TEST_PATH.with(|p| p.borrow().clone())
}

#[cfg(test)]
thread_local! {
    static TEST_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_path(p: Option<PathBuf>) {
    TEST_PATH.with(|cell| *cell.borrow_mut() = p);
}
/// 测试结束时让 [`keep_file`] 的线程退出
#[cfg(test)]
static STOP_KEEPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 配置文件所在目录（找不到或测试未配置路径时返回 `None`）
pub(crate) fn dir() -> Option<PathBuf> {
    path()?.parent().map(Path::to_path_buf)
}

/// 规范化隐私屏历史壁纸列表：去空白、去重（保留靠前的最新项）、截断至 [`MAX_PRIVACY_WALLPAPER_HISTORY`]。
/// 若 `active` 为 `Some(p)`，保证 `p` 位于列表首位，确保老版本配置迁移或切换纯黑息屏时零丢失。
pub(crate) fn normalize_privacy_wallpaper_history(
    active: Option<&str>,
    raw_history: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(MAX_PRIVACY_WALLPAPER_HISTORY);
    let mut push_unique = |item: &str| {
        let trimmed = item.trim();
        if trimmed.is_empty() || out.len() >= MAX_PRIVACY_WALLPAPER_HISTORY {
            return;
        }
        if !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    };
    if let Some(p) = active {
        push_unique(p);
    }
    for entry in raw_history {
        push_unique(&entry);
    }
    out
}

fn read_privacy_wallpaper_history(doc: &DocumentMut) -> Vec<String> {
    doc.get("privacy_wallpaper_history")
        .and_then(Item::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 配置文件现在的内容（不存在、读不了时为 `None`）
pub fn read_text() -> Option<String> {
    std::fs::read_to_string(path()?).ok()
}

/// 控制码会不会保存下来（有配置文件）：保存的话，注册时请服务器一直为它保留（`Register::keep`）
pub fn persistent() -> bool {
    path().is_some()
}

/// 进程启动时读到的配置（之后的修改，例如更换控制码，由各自的模块记在内存里）。
///
/// 第一次用到界面语言时也会读它（[`crate::i18n::current`]），所以读配置时不能用 `tr!`
pub fn settings() -> &'static Settings {
    static SETTINGS: LazyLock<Settings> = LazyLock::new(|| {
        let Some(path) = path() else {
            return Settings::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => parse(&text).unwrap_or_else(|e| {
                error!("{}: {e:#}; using the defaults", path.display());
                Settings::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => {
                error!("can't read {}: {e}; using the defaults", path.display());
                Settings::default()
            }
        }
    });
    &SETTINGS
}

fn parse(text: &str) -> Result<Settings> {
    let doc: DocumentMut = text.parse()?;
    let mut s = Settings::default();
    if let Some(v) = doc.get("server").and_then(|v| v.as_str())
        && !v.trim().is_empty()
    {
        s.server = v.trim().to_string();
    }
    if let Some(v) = doc.get("server_fp").and_then(|v| v.as_str()) {
        s.server_fp = v.to_string();
    }
    if let Some(v) = doc.get("autostart").and_then(|v| v.as_bool()) {
        s.autostart = v;
    }
    if let Some(v) = doc.get("language").and_then(|v| v.as_str()) {
        s.language = Lang::from_code(v);
        if s.language.is_none() {
            warn!("config.toml: unknown language {v:?}, following the system language");
        }
    }
    if let Some(v) = doc.get("privacy_wallpaper").and_then(|v| v.as_str()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            s.privacy_wallpaper = Some(trimmed.to_string());
        }
    }
    s.privacy_wallpaper_history = normalize_privacy_wallpaper_history(
        s.privacy_wallpaper.as_deref(),
        read_privacy_wallpaper_history(&doc),
    );
    if let Some(v) = doc.get("auto_receive_dir").and_then(|v| v.as_str()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            s.auto_receive_dir = Some(trimmed.to_string());
        }
    }
    if let Some(v) = doc.get("secondary_standby").and_then(|v| v.as_bool()) {
        s.secondary_standby = v;
    }
    if let Some(v) = doc.get("ipad_warm_standby").and_then(|v| v.as_bool()) {
        s.ipad_warm_standby = v;
    }
    if let Some(v) = doc.get("secondary_placement").and_then(|v| v.as_str()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            s.secondary_placement = Some(trimmed.to_string());
        }
    }
    if let Some(v) = doc.get("ipad_placement").and_then(|v| v.as_str()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            s.ipad_placement = Some(trimmed.to_string());
        }
    }
    if let Some(v) = doc.get("match_primary_dpi").and_then(|v| v.as_bool()) {
        s.match_primary_dpi = v;
    }
    if let Some(v) = doc.get("ipad_display_autostart").and_then(|v| v.as_bool()) {
        s.ipad_display_autostart = v;
        s.ipad_display_autostart_explicit = true;
    }
    if let Some(t) = doc.get("code").and_then(|v| v.as_table_like()) {
        let code = t.get("code").and_then(|v| v.as_integer());
        let secret = t.get("secret").and_then(|v| v.as_str());
        if let (Some(code), Some(secret)) = (code, secret) {
            s.saved_code = Some((code, secret.to_string()));
        }
    }
    Ok(s)
}

/// 连接中转服务器用的配置：服务器地址与指纹，加上本机名称（被控端和控制端共用）
pub fn link() -> Arc<LinkConfig> {
    static LINK: LazyLock<Arc<LinkConfig>> = LazyLock::new(|| {
        let s = settings();
        let (name, os) = crate::sysinfo::host_identity();
        Arc::new(
            LinkConfig::new(s.server.clone(), &s.server_fp, name.clone(), os.clone())
                .map(|l| l.with_store(Arc::new(FileTrust::default())))
                .unwrap_or_else(|e| {
                    // 指纹写错了：不能因此就不校验证书。用一个不可能对得上的指纹，连接时报"证书指纹不匹配"
                    error!("config.toml: invalid server_fp ({e:#}), refusing to connect");
                    LinkConfig {
                        server: s.server.clone(),
                        trust: Trust::Pinned([0; 32]),
                        name,
                        os,
                    }
                }),
        )
    });
    LINK.clone()
}

/// 为 MCP 控制端生成带 ` (MCP)` 后缀的展示名称（预截断主机名至 58 字符，确保总长严格不超过协议 64 字符上限）。
pub(crate) fn mcp_display_name(raw_name: &str) -> String {
    const SUFFIX: &str = " (MCP)";
    const MAX_BASE_CHARS: usize = 64 - 6;
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return "MCP".to_string();
    }
    if trimmed.ends_with(SUFFIX) {
        return trimmed.chars().take(64).collect();
    }
    let base: String = trimmed.chars().take(MAX_BASE_CHARS).collect();
    format!("{base}{SUFFIX}")
}

/// 只读模式的中转连接配置（MCP 辅助进程用：读取已保存的 `[server_trust]`，新指纹只记在内存里，不与后台主程序争抢写 `config.toml`）
pub fn link_readonly() -> Arc<LinkConfig> {
    let s = read_text()
        .and_then(|t| parse(&t).ok())
        .unwrap_or_else(|| settings().clone());
    let (raw_name, os) = crate::sysinfo::host_identity();
    let name = mcp_display_name(&raw_name);
    Arc::new(
        LinkConfig::new(s.server.clone(), &s.server_fp, name.clone(), os.clone())
            .map(|l| l.with_store(Arc::new(ReadOnlyFileTrust::default())))
            .unwrap_or_else(|e| {
                error!("config.toml: invalid server_fp ({e:#}), refusing to connect");
                LinkConfig {
                    server: s.server.clone(),
                    trust: Trust::Pinned([0; 32]),
                    name,
                    os,
                }
            }),
    )
}

#[derive(Default)]
struct ReadOnlyFileTrust(MemoryTrust);

impl TrustStore for ReadOnlyFileTrust {
    fn load(&self, server: &str) -> Option<[u8; 32]> {
        let fp = read_text()
            .as_deref()
            .and_then(|t| saved_trust(t, server))
            .or_else(|| self.0.load(server))?;
        self.0.save(server, fp);
        Some(fp)
    }

    fn save(&self, server: &str, fp: [u8; 32]) {
        self.0.save(server, fp);
    }
}

/// 是否配置了固定的服务器证书指纹（否则第一次连接时记下，控制台据此说明）
pub fn pinned() -> bool {
    link().pinned()
}

/// 第一次连上服务器时记下的证书指纹：存在 config.toml 的 `[server_trust]` 里（服务器地址 + 指纹，
/// 换了服务器就重新记）。每次连接前重新读文件：Windows 上配置文件由系统服务里的被控端维护，
/// 控制台（用户进程）写不进去，它自己记下的只在内存里，之后用被控端记下的那一个
#[derive(Default)]
struct FileTrust(MemoryTrust);

impl TrustStore for FileTrust {
    fn load(&self, server: &str) -> Option<[u8; 32]> {
        let fp = read_text()
            .as_deref()
            .and_then(|t| saved_trust(t, server))
            .or_else(|| self.0.load(server))?;
        self.0.save(server, fp);
        Some(fp)
    }

    fn save(&self, server: &str, fp: [u8; 32]) {
        self.0.save(server, fp);
        if let Err(e) = edit(|doc| {
            put_trust(doc, server, &fp);
            Ok(())
        }) {
            // Windows 的控制台进程：配置文件在安装目录里，由服务里的被控端记下
            info!("can't save the server certificate fingerprint ({e:#}), keeping it in memory");
        }
    }
}

/// `[server_trust]` 里为 `server` 记下的指纹
fn saved_trust(text: &str, server: &str) -> Option<[u8; 32]> {
    let doc: DocumentMut = text.parse().ok()?;
    let t = doc.get("server_trust")?.as_table_like()?;
    if t.get("server")?.as_str()?.trim() != server {
        return None;
    }
    parse_fingerprint(t.get("fp")?.as_str()?).ok()?
}

fn put_trust(doc: &mut DocumentMut, server: &str, fp: &[u8; 32]) {
    let item = doc.entry("server_trust").or_insert_with(|| {
        let mut t = toml_edit::Table::new();
        t.decor_mut().set_prefix(format!("\n{}", trust_comment()));
        Item::Table(t)
    });
    if !item.is_table() {
        *item = Item::Table(toml_edit::Table::new());
    }
    item["server"] = toml_edit::value(server);
    item["fp"] = toml_edit::value(format_fingerprint(fp));
}

/// 写在 `[server_trust]` 前面的说明
fn trust_comment() -> String {
    tr!(
        "# 第一次连上中转服务器时记下的证书指纹（没有设置 server_fp 时使用）：之后服务器的证书变了就拒绝连接，防止有人冒充服务器。\n# 服务器确实换了证书时，删掉这一段（或者写上新的 server_fp），然后重新启动 Airhand\n",
        "# Certificate fingerprint remembered on the first connection to the relay server (used when server_fp isn't set): if the server's certificate changes later, Airhand refuses to connect, so nobody can impersonate the server.\n# If the server really got a new certificate, delete this section (or set the new server_fp) and restart Airhand\n"
    )
}

// ───────────────────────────── 写配置 ─────────────────────────────

/// 新建配置文件时的内容（按系统语言写注释）
fn template() -> String {
    let fp = if DEFAULT_SERVER_FP.is_empty() {
        tr!(
            "（未设置，第一次连接时记住服务器的证书）",
            "(none, the server's certificate is remembered on the first connection)"
        )
    } else {
        DEFAULT_SERVER_FP.to_string()
    };
    let server = DEFAULT_SERVER;
    #[cfg(not(windows))]
    {
        template_user(server, &fp)
    }
    #[cfg(windows)]
    {
        template_windows(server, &fp)
    }
}

/// Windows 的模板：文件在安装目录里，由系统服务维护
#[cfg(windows)]
fn template_windows(server: &str, fp: &str) -> String {
    tr!(
        r#"# Airhand 配置文件。修改后要重新启动 Airhand 才生效（托盘菜单"退出"，然后再打开 Airhand）。
# 这个文件由 Airhand 维护（保存控制码、开机自动启动、界面语言、控制台的"我的设备"），手动修改的内容和注释都会保留。
# 不小心删掉了也没关系：Airhand 会按默认配置重新生成，控制码和我的设备不会丢。

# 中转服务器地址 host:port（UDP）。不设置时使用编译进程序的地址：{server}
# server = "relay.example.com:4433"

# 中转服务器证书的 SHA-256 指纹（服务器日志里打印的 64 位十六进制，可以用 : 或空格分隔）。
# 设为 "" 表示不固定指纹：第一次连接时记住服务器的证书（下面的 [server_trust]），之后证书变了就拒绝连接。不设置时使用编译进程序的指纹：{fp}
# server_fp = ""

# 开机自动启动：开机后被控端服务自动运行（登录之前也能被控制），登录后显示托盘图标。托盘菜单里也可以切换
autostart = true

# 控制码：第一次连上服务器时由服务器分配，之后一直使用同一个（重启、掉线、升级都不变）。
# 托盘菜单"更换控制码"会换一个新的；删掉 code 和 secret 则下次启动时重新分配。
# secret 是取回这个控制码的凭据，用 Windows DPAPI 加密过，只有这台电脑上的 Airhand 能解开
[code]
"#,
        r#"# Airhand configuration. Restart Airhand after editing it (tray menu "Quit", then open Airhand again).
# Airhand maintains this file (it saves the control code, the autostart setting, the UI language and the console's "My devices"); your edits and comments are kept.
# If it gets deleted by accident, Airhand recreates it with the default settings, keeping the control code and your devices.

# Relay server address host:port (UDP). Without it the address built into the program is used: {server}
# server = "relay.example.com:4433"

# SHA-256 fingerprint of the relay server certificate (the 64 hex digits printed in the server log, `:` and spaces are allowed).
# "" means no fixed fingerprint: the server's certificate is remembered on the first connection ([server_trust] below) and a different one is refused later. Without it the built-in fingerprint is used: {fp}
# server_fp = ""

# Start with Windows: the host service runs after boot (the computer can be controlled before anyone signs in),
# and the tray icon shows up after signing in. Can also be changed in the tray menu
autostart = true

# Control code: assigned by the server the first time, then always the same (across restarts, disconnects and upgrades).
# "Change control code" in the tray menu gets a new one; delete code and secret to get a new one at the next start.
# secret proves to the server that this computer owns the code. It's encrypted with Windows DPAPI, only Airhand on this computer can read it
[code]
"#
    )
}

/// macOS / Linux 的模板：文件在用户自己的目录里，没有开机自动启动
#[cfg(not(windows))]
fn template_user(server: &str, fp: &str) -> String {
    let quit = if cfg!(target_os = "macos") {
        tr!(
            "菜单栏图标的菜单里选\"退出\"",
            "\"Quit\" in the menu bar icon's menu"
        )
    } else {
        tr!("托盘菜单\"退出\"", "tray menu \"Quit\"")
    };
    tr!(
        r#"# Airhand 配置文件。修改后要重新启动 Airhand 才生效（{quit}，然后再打开 Airhand）。
# 这个文件由 Airhand 维护（保存控制码、界面语言和控制台的"我的设备"），手动修改的内容和注释都会保留。
# 不小心删掉了也没关系：Airhand 会按默认配置重新生成，控制码和我的设备不会丢。
# 里面的控制码能用来控制电脑，所以只有你的账户能读写这个文件（权限 600），不要发给别人。

# 中转服务器地址 host:port（UDP）。不设置时使用编译进程序的地址：{server}
# server = "relay.example.com:4433"

# 中转服务器证书的 SHA-256 指纹（服务器日志里打印的 64 位十六进制，可以用 : 或空格分隔）。
# 设为 "" 表示不固定指纹：第一次连接时记住服务器的证书（下面的 [server_trust]），之后证书变了就拒绝连接。不设置时使用编译进程序的指纹：{fp}
# server_fp = ""

# 本机的控制码：第一次连上服务器时由服务器分配，之后一直使用同一个（重启、掉线、升级都不变）。
# 菜单里"更换控制码"会换一个新的；删掉 code 和 secret 则下次启动时重新分配。
# secret 是取回这个控制码的凭据
[code]
"#,
        r#"# Airhand configuration. Restart Airhand after editing it ({quit}, then open Airhand again).
# Airhand maintains this file (it saves the control code, the UI language and the console's "My devices"); your edits and comments are kept.
# If it gets deleted by accident, Airhand recreates it with the default settings, keeping the control code and your devices.
# The control codes in it can be used to control computers, so only your account can read and write it (mode 600). Don't share it.

# Relay server address host:port (UDP). Without it the address built into the program is used: {server}
# server = "relay.example.com:4433"

# SHA-256 fingerprint of the relay server certificate (the 64 hex digits printed in the server log, `:` and spaces are allowed).
# "" means no fixed fingerprint: the server's certificate is remembered on the first connection ([server_trust] below) and a different one is refused later. Without it the built-in fingerprint is used: {fp}
# server_fp = ""

# This computer's control code: assigned by the server the first time, then always the same (across restarts, disconnects and upgrades).
# "Change control code" in the menu gets a new one; delete code and secret to get a new one at the next start.
# secret proves to the server that this computer owns the code
[code]
"#
    )
}

/// 写在第一台设备前面的说明
fn devices_comment() -> String {
    #[cfg(windows)]
    let how = tr!(
        "code 用你的 Windows 账户加密过，别的账户、别的电脑解不开；手动添加时直接写 6 位数字。",
        "code is encrypted with your Windows account; other accounts and computers can't read it. To add one by hand, just write the 6 digits."
    );
    #[cfg(not(windows))]
    let how = tr!(
        "code 是对方的控制码，有了它就能控制那台电脑。",
        "code is the remote computer's control code: anyone who has it can control that computer."
    );
    tr!(
        "# 我的设备：控制台连接过的电脑，连上时自动保存（\"新建连接\"页里的\"我的设备\"，最多 50 台）。\n# {how}\n",
        "# My devices: computers the console has connected to, saved automatically (\"My devices\" on the New connection page, up to 50).\n# {how}\n"
    )
}

/// 本进程最近一次读到 / 写入的配置文件内容。文件被删掉时从这里接着用控制码、开机自动启动、我的设备（见 [`regenerate`]）。
/// 同时也是读改写配置文件的锁：被控端保存控制码、控制台保存设备可能同时发生
static LAST: Mutex<Option<String>> = Mutex::new(None);

fn last() -> MutexGuard<'static, Option<String>> {
    LAST.lock().unwrap_or_else(|e| e.into_inner())
}

/// 按模板（默认配置）生成配置文件的内容。`before` 是文件被删掉之前的内容：服务器等设置回到默认，
/// 状态接着用——开机自动启动（Windows）、选过的界面语言、本机的控制码、我的设备。只搬值，模板里的说明和顺序不动
fn regenerate(before: Option<&str>) -> Result<DocumentMut> {
    let mut doc: DocumentMut = template().parse()?;
    let Some(old) = before.and_then(|t| t.parse::<DocumentMut>().ok()) else {
        return Ok(doc);
    };
    // Windows 的模板里有；macOS 的模板里没有，之前有的话（已经按默认打开过登录时自动启动）照样加上
    if let Some(on) = old.get("autostart").and_then(Item::as_bool)
        && (doc.contains_key("autostart") || cfg!(target_os = "macos"))
    {
        put_autostart(&mut doc, on);
    }
    if let Some(lang) = old
        .get("language")
        .and_then(Item::as_str)
        .and_then(Lang::from_code)
    {
        put_language(&mut doc, lang);
    }
    let old_wp = old
        .get("privacy_wallpaper")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(wp) = old_wp {
        put_privacy_wallpaper(&mut doc, wp);
    }
    let old_wp_history =
        normalize_privacy_wallpaper_history(old_wp, read_privacy_wallpaper_history(&old));
    if !old_wp_history.is_empty() {
        put_privacy_wallpaper_history(&mut doc, &old_wp_history);
    }
    if let Some(dir) = old
        .get("auto_receive_dir")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put_auto_receive_dir(&mut doc, dir);
    }
    if old.get("secondary_standby").and_then(Item::as_bool) == Some(true) {
        put_secondary_standby(&mut doc, true);
    }
    if old.get("ipad_warm_standby").and_then(Item::as_bool) == Some(true) {
        put_ipad_warm_standby(&mut doc, true);
    }
    if let Some(sp) = old
        .get("secondary_placement")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put_secondary_placement(&mut doc, sp);
    }
    if let Some(ip) = old
        .get("ipad_placement")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put_ipad_placement(&mut doc, ip);
    }
    if old.get("match_primary_dpi").and_then(Item::as_bool) == Some(false) {
        put_match_primary_dpi(&mut doc, false);
    }
    if let Some(on) = old.get("ipad_display_autostart").and_then(Item::as_bool) {
        put_ipad_display_autostart(&mut doc, on);
    }
    if let (Some(from), Some(to)) = (
        old.get("code").and_then(Item::as_table_like),
        doc.get_mut("code").and_then(Item::as_table_like_mut),
    ) {
        for (k, v) in from.iter() {
            to.insert(k, v.clone());
        }
    }
    // 记下的服务器指纹：不重新记（重新记的话，那一次连接就防不了中间人）
    if let Some((server, fp)) = old.get("server_trust").and_then(|t| {
        let server = t.get("server")?.as_str()?.to_string();
        let fp = parse_fingerprint(t.get("fp")?.as_str()?).ok()??;
        Some((server, fp))
    }) {
        put_trust(&mut doc, &server, &fp);
    }
    // 端到端加密的身份、配对码、配对过的控制端与按设备记忆的虚拟屏配置
    for key in ["host", "controller", "vdisplay_profiles"] {
        if let Some(item) = old.get(key).filter(|i| i.is_table()) {
            doc[key] = item.clone();
        }
    }
    if let Some(item) = old.get("paired").filter(|i| i.is_array_of_tables()) {
        doc["paired"] = item.clone();
    }
    // 设备写在最后，前面有自己的说明
    if let Some(item) = old.get("device").filter(|i| i.is_array_of_tables()) {
        doc["device"] = item.clone();
    }
    Ok(doc)
}

/// 修改配置文件（不存在时按默认配置重新生成）。没有配置文件时什么也不做
fn edit(f: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    match path() {
        Some(path) => edit_at(&path, f),
        None => Ok(()),
    }
}

fn edit_at(path: &Path, f: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    let mut last = last();
    if FROZEN.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }
    let mut doc = match std::fs::read_to_string(path) {
        // 用户写坏了的文件不覆盖：这次就不保存了
        Ok(text) => text.parse::<DocumentMut>().map_err(|e| {
            anyhow::anyhow!("{} isn't valid TOML, leaving it alone: {e}", path.display())
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => regenerate(last.as_deref())?,
        Err(e) => return Err(e.into()),
    };
    f(&mut doc)?;
    let text = doc.to_string();
    write(path, &text)?;
    *last = Some(text);
    Ok(())
}

/// 先写临时文件再改名：写到一半断电也不会把配置文件弄坏。目录不存在时创建（macOS / Linux 第一次运行、
/// 整个目录被删掉了）；macOS / Linux 上目录只有本账户能进（700），文件只有本账户能读写（600）
fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        // umask 只会去掉权限，这里再明确设一次
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 配置文件不存在时按默认配置新建，存在时记下它的内容（见 [`keep_file`]）。
/// 维护配置文件的进程启动时调用（Windows 安装版是服务里的被控端，其它情况是托盘进程），安装时也调用
pub fn ensure_file() -> Result<()> {
    let Some(path) = path() else {
        return Ok(());
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            if text.parse::<DocumentMut>().is_ok() {
                *last() = Some(text);
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            edit(|_| Ok(()))?;
            info!("created {}", path.display());
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// 运行中配置文件被删掉了（文件或者整个目录）：几秒之内按默认配置重新生成，控制码、开机自动启动、
/// 我的设备从删掉之前的内容接着用。只在维护配置文件的进程里调用（见 [`ensure_file`]）
pub fn keep_file() {
    let Some(path) = path() else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("airhand-config".into())
        .spawn(move || {
            let mut seen = None;
            loop {
                std::thread::sleep(KEEP_CHECK);
                #[cfg(test)]
                if STOP_KEEPING.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                if FROZEN.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                match std::fs::metadata(&path) {
                    Ok(m) => {
                        // 文件变了（包括手动修改）：记下新的内容，删掉之后接着用的是最新的
                        let modified = m.modified().ok();
                        if modified != seen {
                            seen = modified;
                            let mut last = last();
                            if let Ok(text) = std::fs::read_to_string(&path)
                                && text.parse::<DocumentMut>().is_ok()
                            {
                                *last = Some(text);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        seen = None;
                        match edit_at(&path, |_| Ok(())) {
                            Ok(()) => info!("{} was deleted, recreated it", path.display()),
                            Err(e) => warn!("can't recreate {}: {e:#}", path.display()),
                        }
                    }
                    Err(_) => {}
                }
            }
        });
    if let Err(e) = spawned {
        warn!("can't watch the configuration file: {e}");
    }
}

/// 卸载（macOS 菜单里的"卸载 Airhand…"）：从现在起不再写配置文件，配置文件被删掉也不再重新生成。
/// 还在运行的东西（例如正在停下来的被控端保存控制码）也写不回去。返回时，正在写的那一次已经写完
#[cfg(target_os = "macos")]
pub fn freeze() {
    let _wait = last();
    FROZEN.store(true, std::sync::atomic::Ordering::Release);
}

/// 保存服务器分配的控制码；`None` 表示放弃了原来的控制码（下次启动时重新分配）
pub fn save_code(code: Option<Reclaim>) -> Result<()> {
    edit(|doc| {
        let table = doc
            .entry("code")
            .or_insert(toml_edit::table())
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("`code` in config.toml must be a table"))?;
        match code {
            Some(r) => {
                table["code"] = toml_edit::value(i64::from(r.code));
                table["secret"] = toml_edit::value(secret::seal(&r.secret)?);
            }
            None => {
                table.remove("code");
                table.remove("secret");
            }
        }
        Ok(())
    })
}

/// 保存开机自动启动的设置（macOS：登录时自动启动的记录）
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn save_autostart(on: bool) -> Result<()> {
    edit(|doc| {
        put_autostart(doc, on);
        Ok(())
    })
}

/// macOS：还没有按默认打开过登录时自动启动（配置文件里还没有 `autostart`）。
///
/// macOS 的模板里没有这一项：第一次从"应用程序"文件夹运行时，Airhand 和 Windows 一样默认打开登录时自动启动，
/// 然后记下 `autostart`，之后再也不会自己打开——用户关掉了就一直关着（见 [`crate::login_item`]）。
/// 配置文件不存在、写坏了时返回 `false`：判断不了，宁可不打开
#[cfg(target_os = "macos")]
pub fn autostart_default_pending() -> bool {
    read_text()
        .and_then(|t| t.parse::<DocumentMut>().ok())
        .is_some_and(|doc| !doc.contains_key("autostart"))
}

/// 写入 `autostart`（macOS 的模板里没有，加上时带一段说明）
fn put_autostart(doc: &mut DocumentMut, on: bool) {
    put_setting(doc, "autostart", toml_edit::value(on), autostart_note);
}

/// 保存选的界面语言（托盘菜单、控制台里切换的）
pub fn save_language(lang: Lang) -> Result<()> {
    edit(|doc| {
        put_language(doc, lang);
        Ok(())
    })
}

/// 写入 `language`（模板里没有：没选过就跟随系统语言。加上时带一段说明）
fn put_language(doc: &mut DocumentMut, lang: Lang) {
    put_setting(
        doc,
        "language",
        toml_edit::value(lang.code()),
        language_note,
    );
}

/// `language` 前面的说明
fn language_note() -> String {
    tr!(
        "# 界面语言：\"zh\"（简体中文）或 \"en\"（English），在托盘菜单或控制台里切换时记下。删掉这一项就跟随系统语言\n",
        "# UI language: \"zh\" (Simplified Chinese) or \"en\" (English), saved when you switch it in the tray menu or the console. Delete this line to follow the system language\n"
    )
}

/// 保存隐私屏自定义壁纸路径（`None` 或空串表示切回纯黑息屏，同时零丢失保留之前的壁纸到 `privacy_wallpaper_history`）
#[cfg_attr(not(test), allow(dead_code))]
pub fn save_privacy_wallpaper(path: Option<&str>) -> Result<()> {
    edit(|doc| {
        apply_privacy_wallpaper(doc, path);
        Ok(())
    })
}

/// 一次性保存隐私屏当前壁纸与历史列表（供归档迁移、切换壁纸与清空历史使用）
pub fn save_privacy_wallpaper_state(active: Option<&str>, history: &[String]) -> Result<()> {
    edit(|doc| {
        apply_privacy_wallpaper_state(doc, active, history);
        Ok(())
    })
}

/// 从配置中移除单条隐私屏历史壁纸；若该路径为当前生效壁纸，则同时切回纯黑息屏。
#[cfg_attr(not(test), allow(dead_code))]
pub fn remove_privacy_wallpaper_item(path: &str) -> Result<()> {
    edit(|doc| {
        apply_remove_privacy_wallpaper_item(doc, path);
        Ok(())
    })
}

fn apply_remove_privacy_wallpaper_item(doc: &mut DocumentMut, path: &str) {
    let target = path.trim();
    if target.is_empty() {
        return;
    }
    let prev_active = doc
        .get("privacy_wallpaper")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let prev_history = normalize_privacy_wallpaper_history(
        prev_active.as_deref(),
        read_privacy_wallpaper_history(doc),
    );
    let next_active = prev_active.filter(|a| a != target);
    let next_history: Vec<String> = prev_history
        .into_iter()
        .filter(|entry| entry != target)
        .collect();
    apply_privacy_wallpaper_state(doc, next_active.as_deref(), &next_history);
}

fn apply_privacy_wallpaper(doc: &mut DocumentMut, path: Option<&str>) {
    let prev_active = doc
        .get("privacy_wallpaper")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let prev_history = normalize_privacy_wallpaper_history(
        prev_active.as_deref(),
        read_privacy_wallpaper_history(doc),
    );
    apply_privacy_wallpaper_state(doc, path, &prev_history);
}

fn apply_privacy_wallpaper_state(doc: &mut DocumentMut, active: Option<&str>, history: &[String]) {
    let clean_active = active.map(str::trim).filter(|s| !s.is_empty());
    let clean_history =
        normalize_privacy_wallpaper_history(clean_active, history.iter().cloned());
    match clean_active {
        Some(p) => put_privacy_wallpaper(doc, p),
        None => {
            doc.remove("privacy_wallpaper");
        }
    }
    if clean_history.is_empty() {
        doc.remove("privacy_wallpaper_history");
    } else {
        put_privacy_wallpaper_history(doc, &clean_history);
    }
}

/// 写入 `privacy_wallpaper`（模板里没有：未设置时使用纯黑屏，加上时带一段说明）
fn put_privacy_wallpaper(doc: &mut DocumentMut, path: &str) {
    put_setting(
        doc,
        "privacy_wallpaper",
        toml_edit::value(path),
        privacy_wallpaper_note,
    );
}

/// 写入 `privacy_wallpaper_history`（模板里没有：加上时带一段说明）
fn put_privacy_wallpaper_history(doc: &mut DocumentMut, history: &[String]) {
    let mut arr = toml_edit::Array::new();
    for entry in history {
        arr.push(entry.as_str());
    }
    put_setting(
        doc,
        "privacy_wallpaper_history",
        toml_edit::value(arr),
        privacy_wallpaper_history_note,
    );
}

/// `privacy_wallpaper` 前面的说明
fn privacy_wallpaper_note() -> String {
    tr!(
        "# 隐私屏自定义壁纸图片路径（PNG/JPEG/WebP/BMP 等）：在托盘菜单里设置；删掉这一项恢复默认纯黑屏\n",
        "# Custom privacy screen wallpaper image path (PNG/JPEG/WebP/BMP, etc.), set from the tray menu. Delete this line to use the default black screen\n"
    )
}

/// `privacy_wallpaper_history` 前面的说明
fn privacy_wallpaper_history_note() -> String {
    tr!(
        "# 隐私屏历史壁纸列表（最近使用在前，最多保留 10 张；切回纯黑息屏时保留历史，可在托盘菜单一键切回）\n",
        "# Privacy screen wallpaper history (most recent first, up to 10; kept when switching to Pure Black so you can switch back from the tray menu)\n"
    )
}

/// 保存 macOS 自动接收文件目录（`None` 或空串表示关闭自动接收，恢复手动点击托盘接收）
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn save_auto_receive_dir(path: Option<&str>) -> Result<()> {
    edit(|doc| {
        apply_auto_receive_dir(doc, path);
        Ok(())
    })
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn apply_auto_receive_dir(doc: &mut DocumentMut, path: Option<&str>) {
    match path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => put_auto_receive_dir(doc, p),
        None => {
            doc.remove("auto_receive_dir");
        }
    }
}

/// 写入 `auto_receive_dir`（模板里没有：未设置时手动点击托盘接收，加上时带一段说明）
fn put_auto_receive_dir(doc: &mut DocumentMut, path: &str) {
    put_setting(
        doc,
        "auto_receive_dir",
        toml_edit::value(path),
        auto_receive_dir_note,
    );
}

/// `auto_receive_dir` 前面的说明
fn auto_receive_dir_note() -> String {
    tr!(
        "# macOS 自动接收远程剪贴板文件的保存目录：在托盘菜单里设置；删掉这一项恢复手动选择保存目录\n",
        "# Folder for automatically receiving remote clipboard files on macOS, set from the tray menu. Delete this line to pick a folder manually\n"
    )
}

/// 保存物理副屏相对位置（`None` 或默认 `"right:0.50"` 时从文件中移除）
pub fn save_secondary_placement(val: Option<&str>) -> Result<()> {
    edit(|doc| {
        match val.map(str::trim).filter(|s| !s.is_empty()) {
            Some(v) => put_secondary_placement(doc, v),
            None => {
                doc.remove("secondary_placement");
            }
        }
        Ok(())
    })
}

fn put_secondary_placement(doc: &mut DocumentMut, val: &str) {
    put_setting(
        doc,
        "secondary_placement",
        toml_edit::value(val),
        || {
            tr!(
                "# 物理副屏相对于主大屏的排列位置（edge:align，如 bottom:0.50）\n",
                "# Physical secondary display placement relative to primary (edge:align, e.g. bottom:0.50)\n"
            )
            .to_string()
        },
    );
}

/// Per-controller persisted virtual display resolution & DPI memory (Carbon C4),
/// keyed by the 16-char lowercase hex prefix of `admitted.key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDisplayMemory {
    pub width: u32,
    pub height: u32,
    pub hi_dpi: bool,
    pub refresh_hz: u16,
}

const MAX_VDISPLAY_PROFILES: usize = 32;

/// Derive the stable 16-char lowercase hex controller ID prefix (`hex(&admitted.key)[..16]`).
pub fn controller_key_prefix(key: &[u8; 32]) -> String {
    let mut out = String::with_capacity(16);
    for b in &key[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn is_valid_controller_prefix(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_vdisplay_memory_val(raw: &str) -> Option<VirtualDisplayMemory> {
    let (res_hz, dpi_part) = raw.trim().split_once(',')?;
    let (res, hz_str) = res_hz.split_once('@')?;
    let (w_str, h_str) = res.split_once('x')?;
    let width: u32 = w_str.parse().ok()?;
    let height: u32 = h_str.parse().ok()?;
    let refresh_hz: u16 = hz_str.parse().ok()?;
    let hi_dpi = match dpi_part.trim() {
        "hidpi" => true,
        "1x" => false,
        _ => return None,
    };
    if !(640..=7680).contains(&width)
        || !(480..=4320).contains(&height)
        || !(24..=240).contains(&refresh_hz)
    {
        return None;
    }
    Some(VirtualDisplayMemory {
        width,
        height,
        hi_dpi,
        refresh_hz,
    })
}

fn format_vdisplay_memory_val(mem: VirtualDisplayMemory) -> String {
    let dpi = if mem.hi_dpi { "hidpi" } else { "1x" };
    format!(
        "{}x{}@{},{}",
        mem.width.clamp(640, 7680),
        mem.height.clamp(480, 4320),
        mem.refresh_hz.clamp(24, 240),
        dpi
    )
}

fn load_vdisplay_profile_in(text: &str, controller_id: &str) -> Option<VirtualDisplayMemory> {
    if !is_valid_controller_prefix(controller_id) {
        return None;
    }
    let doc: DocumentMut = text.parse().ok()?;
    let val = doc
        .get("vdisplay_profiles")?
        .as_table_like()?
        .get(controller_id)?
        .as_str()?;
    parse_vdisplay_memory_val(val)
}

fn put_vdisplay_profile(doc: &mut DocumentMut, controller_id: &str, mem: VirtualDisplayMemory) {
    if !is_valid_controller_prefix(controller_id) {
        return;
    }
    if !doc.contains_key("vdisplay_profiles") || !doc["vdisplay_profiles"].is_table() {
        let mut t = toml_edit::Table::new();
        t.decor_mut().set_prefix(
            "\n# Per-controller virtual display resolution/DPI memory (keyed by controller key prefix)\n",
        );
        doc["vdisplay_profiles"] = Item::Table(t);
    }
    if let Some(table) = doc["vdisplay_profiles"].as_table_mut() {
        if !table.contains_key(controller_id) && table.len() >= MAX_VDISPLAY_PROFILES {
            let oldest = table.iter().next().map(|(k, _)| k.to_string());
            if let Some(oldest) = oldest {
                table.remove(&oldest);
            }
        }
        table[controller_id] = toml_edit::value(format_vdisplay_memory_val(mem));
    }
}

/// Load the remembered virtual display resolution/DPI profile for `controller_id` (`hex(key)[..16]`).
pub fn load_vdisplay_profile(controller_id: &str) -> Option<VirtualDisplayMemory> {
    let text = read_text()?;
    load_vdisplay_profile_in(&text, controller_id)
}

/// Save the remembered virtual display resolution/DPI profile for `controller_id` (`hex(key)[..16]`).
pub fn save_vdisplay_profile(controller_id: &str, mem: VirtualDisplayMemory) -> Result<()> {
    if !is_valid_controller_prefix(controller_id)
        || !(640..=7680).contains(&mem.width)
        || !(480..=4320).contains(&mem.height)
    {
        return Ok(());
    }
    edit(|doc| {
        put_vdisplay_profile(doc, controller_id, mem);
        Ok(())
    })
}

/// 保存 iPad / 虚拟扩展副屏相对位置（`None` 或默认 `"right:0.50"` 时从文件中移除）
pub fn save_ipad_placement(val: Option<&str>) -> Result<()> {
    edit(|doc| {
        match val.map(str::trim).filter(|s| !s.is_empty()) {
            Some(v) => put_ipad_placement(doc, v),
            None => {
                doc.remove("ipad_placement");
            }
        }
        Ok(())
    })
}

fn put_ipad_placement(doc: &mut DocumentMut, val: &str) {
    put_setting(
        doc,
        "ipad_placement",
        toml_edit::value(val),
        || {
            tr!(
                "# iPad 无线扩展副屏相对于主大屏的排列位置（edge:align，如 bottom:0.50）\n",
                "# iPad virtual extended display placement relative to primary (edge:align, e.g. bottom:0.50)\n"
            )
            .to_string()
        },
    );
}

/// 保存物理副屏息屏待命开关（`false` 时从文件中移除该项，保持默认简洁）
pub fn save_secondary_standby(enabled: bool) -> Result<()> {
    edit(|doc| {
        if enabled {
            put_secondary_standby(doc, true);
        } else {
            doc.remove("secondary_standby");
        }
        Ok(())
    })
}

fn put_secondary_standby(doc: &mut DocumentMut, enabled: bool) {
    put_setting(
        doc,
        "secondary_standby",
        toml_edit::value(enabled),
        secondary_standby_note,
    );
}

fn secondary_standby_note() -> String {
    tr!(
        "# 副屏息屏待命模式：开启后保持双屏扩展拓扑不拆，闲时为副屏盖黑幕降背光并锁住主屏鼠标边缘，借屏时零黑屏秒切\n",
        "# Secondary display blank-standby mode: keeps extended topology active, dims/blanks idle secondary screen with a cursor edge barrier for zero-flicker instant switching\n"
    )
}

/// 保存 iPad / 虚拟扩展副屏热待命开关（`false` 时从文件中移除该项）
pub fn save_ipad_warm_standby(enabled: bool) -> Result<()> {
    edit(|doc| {
        if enabled {
            put_ipad_warm_standby(doc, true);
        } else {
            doc.remove("ipad_warm_standby");
        }
        Ok(())
    })
}

fn put_ipad_warm_standby(doc: &mut DocumentMut, enabled: bool) {
    put_setting(
        doc,
        "ipad_warm_standby",
        toml_edit::value(enabled),
        ipad_warm_standby_note,
    );
}

fn ipad_warm_standby_note() -> String {
    tr!(
        "# iPad 无线扩展副屏热待命：后台保持虚拟副屏挂载并在未连接时锁住主屏鼠标边缘，扫码秒连且主屏零闪烁\n",
        "# iPad virtual display warm-standby: keeps the virtual extended display mounted with an idle cursor barrier for zero-flicker instant QR connection\n"
    )
}

static MATCH_PRIMARY_DPI_CACHE: std::sync::OnceLock<std::sync::atomic::AtomicBool> =
    std::sync::OnceLock::new();
static IPAD_AUTOSTART_CACHE: std::sync::OnceLock<std::sync::atomic::AtomicBool> =
    std::sync::OnceLock::new();
static IPAD_AUTOSTART_EXPLICIT: std::sync::OnceLock<std::sync::atomic::AtomicBool> =
    std::sync::OnceLock::new();

pub fn is_match_primary_dpi_enabled() -> bool {
    MATCH_PRIMARY_DPI_CACHE
        .get_or_init(|| std::sync::atomic::AtomicBool::new(settings().match_primary_dpi))
        .load(std::sync::atomic::Ordering::Acquire)
}

pub fn set_match_primary_dpi_cached(enabled: bool) {
    MATCH_PRIMARY_DPI_CACHE
        .get_or_init(|| std::sync::atomic::AtomicBool::new(settings().match_primary_dpi))
        .store(enabled, std::sync::atomic::Ordering::Release);
}

fn resolve_effective_ipad_autostart(s: &Settings, has_saved_token: bool) -> bool {
    if s.ipad_display_autostart_explicit {
        s.ipad_display_autostart
    } else {
        has_saved_token
    }
}

pub(crate) fn is_ipad_display_autostart_explicit() -> bool {
    IPAD_AUTOSTART_EXPLICIT
        .get_or_init(|| {
            std::sync::atomic::AtomicBool::new(settings().ipad_display_autostart_explicit)
        })
        .load(std::sync::atomic::Ordering::Acquire)
}

pub fn is_ipad_display_autostart_enabled() -> bool {
    IPAD_AUTOSTART_CACHE
        .get_or_init(|| {
            let s = settings();
            let enabled = resolve_effective_ipad_autostart(
                s,
                crate::ipad_display::has_saved_ipad_token(),
            );
            std::sync::atomic::AtomicBool::new(enabled)
        })
        .load(std::sync::atomic::Ordering::Acquire)
}

pub fn set_ipad_display_autostart_cached(enabled: bool) {
    IPAD_AUTOSTART_EXPLICIT
        .get_or_init(|| {
            std::sync::atomic::AtomicBool::new(settings().ipad_display_autostart_explicit)
        })
        .store(true, std::sync::atomic::Ordering::Release);
    IPAD_AUTOSTART_CACHE
        .get_or_init(|| std::sync::atomic::AtomicBool::new(enabled))
        .store(enabled, std::sync::atomic::Ordering::Release);
}

/// 保存 Windows 多屏 DPI 缩放自动对齐主屏开关（默认 true，true 时移除配置项保持简洁）
pub fn save_match_primary_dpi(enabled: bool) -> Result<()> {
    set_match_primary_dpi_cached(enabled);
    edit(|doc| {
        if enabled {
            doc.remove("match_primary_dpi");
        } else {
            put_match_primary_dpi(doc, false);
        }
        Ok(())
    })
}

fn put_match_primary_dpi(doc: &mut DocumentMut, enabled: bool) {
    put_setting(
        doc,
        "match_primary_dpi",
        toml_edit::value(enabled),
        match_primary_dpi_note,
    );
}

fn match_primary_dpi_note() -> String {
    tr!(
        "# Windows 多屏自动对齐主屏缩放比例（默认开启）：避免 4K 主屏与 1080p 副屏 / iPad 扩展屏混排时跨屏截图截不全\n",
        "# Windows multi-display primary DPI alignment (enabled by default): prevents mixed-DPI partial screenshots and scaling jumps across 4K primary and secondary/iPad displays\n"
    )
}

/// 保存随 Airhand 自动启动 iPad 无线副屏服务开关（显式写入 `true` 或 `false`，避免手动关闭后因已有持久令牌再次自动拉起）
pub fn save_ipad_display_autostart(enabled: bool) -> Result<()> {
    set_ipad_display_autostart_cached(enabled);
    edit(|doc| {
        put_ipad_display_autostart(doc, enabled);
        Ok(())
    })
}

fn put_ipad_display_autostart(doc: &mut DocumentMut, enabled: bool) {
    put_setting(
        doc,
        "ipad_display_autostart",
        toml_edit::value(enabled),
        ipad_display_autostart_note,
    );
}

fn ipad_display_autostart_note() -> String {
    tr!(
        "# 随 Airhand 启动自动保持 iPad 无线副屏服务就绪：iPad 主屏幕图标随时一键重连，无需每次重新扫码\n",
        "# Keep the iPad wireless display server ready on Airhand startup so Home Screen icons reconnect with one tap without rescanning\n"
    )
}

/// 写入文件开头的一项设置（`key = value`）。已经有了就只改值；没有（模板里没有）时加上 `note()` 这段说明，
/// 排在已有的设置后面；一项设置都没有时放在文件开头的说明后面
/// （直接插入的话 toml_edit 会把它排在整个文件的第一行，开头的说明前面）
fn put_setting(doc: &mut DocumentMut, key: &str, value: Item, note: fn() -> String) {
    if let Some(item) = doc.get_mut(key) {
        *item = value;
        return;
    }
    let note = note();
    // 文件开头的说明属于排在最前面的那一项：已经有别的值（例如用户写了 server）时是那个值，
    // 否则是第一个表（模板里的 [code]），这时在最后一个空行处分开，前半段（开头的说明）移到这一项前面
    let has_values = doc.iter().any(|(_, item)| item.is_value());
    let mut prefix = format!("\n{note}");
    if !has_values
        && let Some((_, item)) = doc.iter_mut().find(|(_, item)| item.is_table())
        && let Some(table) = item.as_table_mut()
    {
        let old = table
            .decor()
            .prefix()
            .and_then(|p| p.as_str())
            .unwrap_or_default()
            .to_string();
        let (head, tail) = old
            .rfind("\n\n")
            .map_or((old.as_str(), ""), |i| old.split_at(i + 1));
        prefix = format!("{head}\n{note}");
        table
            .decor_mut()
            .set_prefix(format!("\n{}", tail.trim_start_matches('\n')));
    }
    doc.insert(key, value);
    if let Some(mut key) = doc.as_table_mut().key_mut(key) {
        key.leaf_decor_mut().set_prefix(prefix);
    }
}

/// macOS 上 `autostart` 前面的说明
fn autostart_note() -> String {
    tr!(
        "# 登录时自动启动（\"系统设置 → 通用 → 登录项\"里的\"登录时打开\"）。第一次从\"应用程序\"文件夹运行时默认打开。\n# 以系统设置为准：在菜单栏图标的菜单里切换、或者在系统设置里改，这里都会跟着更新；只改这一项不起作用\n",
        "# Open at login (\"Open at Login\" in System Settings → General → Login Items). Turned on the first time Airhand runs from the Applications folder.\n# System Settings is what counts: switch it in the menu bar icon's menu or in System Settings and this line follows; editing only this line has no effect\n"
    )
}

/// 保存控制台的"我的设备"：整个列表换成 `list`（[`crate::devices::for_file`] 整理过的，`code` 已经加密）
pub fn save_devices(list: &[crate::devices::Device]) -> Result<()> {
    edit(|doc| {
        put_devices(doc, list);
        Ok(())
    })
}

fn put_devices(doc: &mut DocumentMut, list: &[crate::devices::Device]) {
    let mut arr = toml_edit::ArrayOfTables::new();
    for t in list
        .iter()
        .take(crate::devices::MAX_IN_FILE)
        .filter_map(crate::devices::to_table)
    {
        arr.push(t);
    }
    if let Some(first) = arr.get_mut(0) {
        first
            .decor_mut()
            .set_prefix(format!("\n{}", devices_comment()));
    }
    doc.remove("device");
    if !arr.is_empty() {
        doc.insert("device", Item::ArrayOfTables(arr));
    }
}

// ───────────────────────────── 端到端加密的身份和配对 ─────────────────────────────

pub use airhand_link::host::{Paired, PairingState};

/// 本机作为被控端的端到端状态（`[host]` 和 `[[paired]]`）
#[derive(Debug, Default)]
pub struct HostSecurity {
    /// 身份密钥（私钥）；没有、解不开时为 `None`
    pub key: Option<[u8; 32]>,
    /// 配对码（没有、解不开时是空的：换一个新的，配对过的控制端照样记得）、有没有暂停、配对过的控制端
    pub pairing: PairingState,
}
/// 写在 `[host]` 前面的说明
fn host_comment() -> String {
    tr!(
        "# 本机作为被控端的端到端加密身份（key）和配对码（pairing），由 Airhand 维护，都是加密保存的。\n# 删掉 key 会生成新的身份：连过本机的控制端会提示本机的身份变了\n",
        "# This computer's end-to-end encryption identity as a host (key) and its pairing code (pairing). Maintained by Airhand, stored encrypted.\n# Deleting key creates a new identity: controllers that connected before will warn that this computer's identity changed\n"
    )
}

/// 写在第一个 `[[paired]]` 前面的说明
fn paired_comment() -> String {
    tr!(
        "# 配对过的控制端（它们的公钥）：不用配对码就能连本机。删掉一项就是忘掉那个控制端\n",
        "# Paired controllers (their public keys): they can connect without the pairing code. Delete an entry to forget that controller\n"
    )
}

/// 实时读取 `config.toml` 里 `[code].code` 的明文 6 位控制码，不解密 `[code].secret`。
///
/// 供本机 MCP 回环识别自己使用：
/// * 避免 `settings()` `LazyLock` 在更换控制码或后台 `Airhand.app` 晚启动后永久陈旧；
/// * 避免 Windows 普通用户进程尝试解密 `SYSTEM` 的 DPAPI `secret` 而失败。
pub(crate) fn current_local_code() -> Option<u32> {
    let text = read_text()?;
    current_local_code_in(&text)
}

fn current_local_code_in(text: &str) -> Option<u32> {
    let doc = text.parse::<DocumentMut>().ok()?;
    let n = doc.get("code")?.as_table_like()?.get("code")?.as_integer()?;
    let code = u32::try_from(n).ok()?;
    (100_000..=999_999).contains(&code).then_some(code)
}

/// 仅检查 `config.toml` 的 `[[paired]]` 列表里是否已包含指定控制端公钥（64 位十六进制），
/// 不触碰 `[host].key` / `[host].pairing` 密文（避免 Windows 普通用户进程触发无效 DPAPI 警告）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_paired_controller(pub_hex: &str) -> bool {
    let Some(text) = read_text() else {
        return false;
    };
    is_paired_controller_in(&text, pub_hex)
}

fn is_paired_controller_in(text: &str, pub_hex: &str) -> bool {
    let Ok(doc) = text.parse::<DocumentMut>() else {
        return false;
    };
    let Some(arr) = doc.get("paired").and_then(Item::as_array_of_tables) else {
        return false;
    };
    arr.iter().any(|t| {
        t.get("key")
            .and_then(Item::as_str)
            .is_some_and(|k| k.trim().eq_ignore_ascii_case(pub_hex))
    })
}

/// 本机作为被控端的端到端状态（每次重新读文件）。密钥解不开（例如配置文件是从别的电脑拷来的）当作没有
pub fn host_security() -> HostSecurity {
    let Some(doc) = read_text().and_then(|t| t.parse::<DocumentMut>().ok()) else {
        return HostSecurity::default();
    };
    host_security_in(&doc)
}

fn host_security_in(doc: &DocumentMut) -> HostSecurity {
    let mut s = HostSecurity::default();
    if let Some(t) = doc.get("host").and_then(Item::as_table_like) {
        let open = |k: &str, kind| {
            let text = t.get(k)?.as_str()?;
            match secret::open_bytes(text, kind) {
                Ok(b) => Some(b),
                Err(e) => {
                    warn!("config.toml: can't read [host] {k} ({e:#})");
                    None
                }
            }
        };
        s.key = open("key", secret::Kind::HostKey).and_then(|b| <[u8; 32]>::try_from(b).ok());
        s.pairing.code = open("pairing", secret::Kind::Pairing)
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|p| airhand_proto::parse_pairing(&p))
            .unwrap_or_default();
        s.pairing.locked = t
            .get("pairing_locked")
            .and_then(Item::as_bool)
            .unwrap_or(false);
    }
    if let Some(arr) = doc.get("paired").and_then(Item::as_array_of_tables) {
        s.pairing.paired = arr
            .iter()
            .filter_map(|t| {
                let key = t.get("key")?.as_str()?.trim().to_ascii_lowercase();
                airhand_link::secure::unhex32(&key)?;
                Some(Paired {
                    key,
                    name: t
                        .get("name")
                        .and_then(Item::as_str)
                        .unwrap_or_default()
                        .chars()
                        .take(64)
                        .collect(),
                    since: match t.get("since") {
                        Some(Item::Value(toml_edit::Value::Datetime(d))) => {
                            crate::devices::to_millis(d.value()).unwrap_or(0)
                        }
                        _ => 0,
                    },
                })
            })
            .collect();
    }
    s
}

/// 保存本机作为被控端的身份密钥
pub fn save_host_key(key: &[u8; 32]) -> Result<()> {
    let sealed = secret::seal_bytes(key, secret::Kind::HostKey)?;
    edit(|doc| {
        host_table(doc)?["key"] = toml_edit::value(sealed);
        Ok(())
    })
}

/// 保存配对状态：配对码和它有没有暂停（`[host]`），配对过的控制端（`[[paired]]`，整个换掉）
pub fn save_pairing_state(s: &PairingState) -> Result<()> {
    let sealed = secret::seal_bytes(s.code.as_bytes(), secret::Kind::Pairing)?;
    edit(|doc| {
        let t = host_table(doc)?;
        t["pairing"] = toml_edit::value(sealed);
        t["pairing_locked"] = toml_edit::value(s.locked);
        put_paired(doc, &s.paired);
        Ok(())
    })
}

fn put_paired(doc: &mut DocumentMut, list: &[Paired]) {
    let mut arr = toml_edit::ArrayOfTables::new();
    for p in list.iter().take(airhand_link::host::pairing::MAX_PAIRED) {
        let mut t = toml_edit::Table::new();
        t["key"] = toml_edit::value(&p.key);
        t["name"] = toml_edit::value(&p.name);
        if let Some(dt) = crate::devices::from_millis(p.since) {
            t["since"] = toml_edit::value(dt);
        }
        arr.push(t);
    }
    if let Some(first) = arr.get_mut(0) {
        first
            .decor_mut()
            .set_prefix(format!("\n{}", paired_comment()));
    }
    doc.remove("paired");
    if !arr.is_empty() {
        doc.insert("paired", Item::ArrayOfTables(arr));
    }
}

fn host_table(doc: &mut DocumentMut) -> Result<&mut toml_edit::Table> {
    let item = doc.entry("host").or_insert_with(|| {
        let mut t = toml_edit::Table::new();
        t.decor_mut().set_prefix(format!("\n{}", host_comment()));
        Item::Table(t)
    });
    item.as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("`host` in config.toml must be a table"))
}

pub(crate) fn persisted_controller_identity() -> Option<Identity> {
    let doc = read_text().and_then(|t| t.parse::<DocumentMut>().ok());
    let found = doc.as_ref().and_then(|doc| {
        doc.get("controller")?
            .get("keys")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str())
            .find_map(|s| secret::open_bytes(s, secret::Kind::ControllerKey).ok())
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
    });
    found.map(Identity::from_private)
}

/// 控制台的身份（端到端握手里的静态密钥）：`[controller]` 里这个账户解得开的那一把。
///
/// Windows 上配置文件是所有账户共用的，每个账户一把，用各自的 DPAPI 加密（和我的设备里的控制码一样）。
/// 没有就生成一把，返回要保存的那一项（加密过的）：调用方自己写进去（[`save_controller_key`]），
/// Windows 安装版经命名管道交给服务里的被控端写
pub fn controller_identity() -> (Identity, Option<String>) {
    if let Some(id) = persisted_controller_identity() {
        return (id, None);
    }
    let id = Identity::generate();
    let sealed = match secret::seal_bytes(id.private(), secret::Kind::ControllerKey) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("can't encrypt the console's identity ({e:#}), it's only kept until restart");
            None
        }
    };
    (id, sealed)
}

/// `[controller]` 里最多这么多把（Windows 上每个账户一把）
const MAX_CONTROLLER_KEYS: usize = 32;

/// 记下控制台的身份（[`controller_identity`] 返回的那一项）。别的账户的原样保留
pub fn save_controller_key(sealed: &str) -> Result<()> {
    let sealed = sealed.trim();
    anyhow::ensure!(
        !sealed.is_empty() && sealed.len() <= 1024 && !sealed.contains(['\n', '\r']),
        "invalid controller key"
    );
    edit(|doc| {
        let item = doc.entry("controller").or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.decor_mut()
                .set_prefix(format!("\n{}", controller_comment()));
            Item::Table(t)
        });
        let t = item
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("`controller` in config.toml must be a table"))?;
        let mut keys = t
            .get("keys")
            .and_then(Item::as_array)
            .cloned()
            .unwrap_or_default();
        if !keys.iter().any(|v| v.as_str() == Some(sealed)) {
            keys.push(sealed);
        }
        while keys.len() > MAX_CONTROLLER_KEYS {
            keys.remove(0);
        }
        t["keys"] = toml_edit::value(keys);
        Ok(())
    })
}

/// 写在 `[controller]` 前面的说明
fn controller_comment() -> String {
    tr!(
        "# 控制台的端到端加密身份（加密保存，Windows 上每个账户一把）。配对过的电脑靠它认出这个控制台；删掉了就要重新配对\n",
        "# The console's end-to-end encryption identity (stored encrypted, one per account on Windows). Paired computers recognize this console by it; delete it and you'll have to pair again\n"
    )
}

/// 加密保存的东西：取回控制码用的密钥、"我的设备"里的控制码、端到端加密的身份密钥和配对码。
///
/// Windows：config.toml 在安装目录里，本机所有账户都能读，所以用 DPAPI 加密（只有同一个账户能解开：
/// 被控端的密钥是 SYSTEM，设备的控制码是保存它的用户），配置文件被别人读到、拷走也没用。
/// macOS / Linux：文件只有本账户能读（600），不加密。
pub(crate) mod secret {
    use anyhow::{Result, bail};
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    #[cfg(windows)]
    const ENTROPY: &[u8] = b"airhand control code secret v1";
    #[cfg(windows)]
    const DEVICE_ENTROPY: &[u8] = b"airhand saved device code v1";

    /// 端到端加密用到的密文：各用各的 DPAPI 熵，不能互相冒充
    #[derive(Debug, Clone, Copy)]
    pub enum Kind {
        /// 本机作为被控端的身份密钥（Windows：SYSTEM 的 DPAPI）
        HostKey,
        /// 配对码（同上）
        Pairing,
        /// 控制台的身份密钥（Windows：用户的 DPAPI）
        ControllerKey,
    }

    #[cfg(windows)]
    fn entropy(kind: Kind) -> &'static [u8] {
        match kind {
            Kind::HostKey => b"airhand host identity v1",
            Kind::Pairing => b"airhand pairing code v1",
            Kind::ControllerKey => b"airhand console identity v1",
        }
    }

    /// 加密保存一段字节（Windows：DPAPI；macOS / Linux：文件只有本账户能读，只是 base64）
    pub fn seal_bytes(data: &[u8], kind: Kind) -> Result<String> {
        #[cfg(windows)]
        {
            Ok(STANDARD.encode(dpapi(data, entropy(kind), true)?))
        }
        #[cfg(not(windows))]
        {
            let _ = kind;
            Ok(STANDARD.encode(data))
        }
    }

    pub fn open_bytes(text: &str, kind: Kind) -> Result<Vec<u8>> {
        let raw = STANDARD.decode(text.trim())?;
        #[cfg(windows)]
        let raw = dpapi(&raw, entropy(kind), false)?;
        #[cfg(not(windows))]
        let _ = kind;
        Ok(raw)
    }

    pub fn seal(secret: &[u8; 16]) -> Result<String> {
        #[cfg(windows)]
        {
            Ok(STANDARD.encode(dpapi(secret, ENTROPY, true)?))
        }
        #[cfg(not(windows))]
        {
            Ok(STANDARD.encode(secret))
        }
    }

    pub fn open(text: &str) -> Result<[u8; 16]> {
        let raw = STANDARD.decode(text.trim())?;
        #[cfg(windows)]
        let raw = dpapi(&raw, ENTROPY, false)?;
        match <[u8; 16]>::try_from(raw.as_slice()) {
            Ok(s) => Ok(s),
            Err(_) => bail!("the secret has the wrong length"),
        }
    }

    /// "我的设备"里的控制码写进文件之前（macOS / Linux 原样）
    pub fn seal_device_code(code: &str) -> Result<String> {
        #[cfg(windows)]
        {
            Ok(STANDARD.encode(dpapi(code.as_bytes(), DEVICE_ENTROPY, true)?))
        }
        #[cfg(not(windows))]
        {
            Ok(code.to_string())
        }
    }

    /// 解开加密过的控制码（6 位数字的不用解，调用方直接用）。macOS / Linux 不加密，这里总是失败
    pub fn open_device_code(text: &str) -> Result<String> {
        #[cfg(windows)]
        {
            let raw = dpapi(&STANDARD.decode(text.trim())?, DEVICE_ENTROPY, false)?;
            Ok(String::from_utf8(raw)?)
        }
        #[cfg(not(windows))]
        {
            bail!("{text:?} isn't a control code")
        }
    }

    #[cfg(windows)]
    fn dpapi(data: &[u8], entropy: &[u8], protect: bool) -> Result<Vec<u8>> {
        use anyhow::Context;
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        };

        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let entropy = CRYPT_INTEGER_BLOB {
            cbData: entropy.len() as u32,
            pbData: entropy.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            if protect {
                CryptProtectData(
                    &input,
                    windows::core::w!("Airhand"),
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
                .context("CryptProtectData")?;
            } else {
                CryptUnprotectData(
                    &input,
                    None,
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
                .context("CryptUnprotectData (was config.toml copied from another computer?)")?;
            }
            let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(Some(HLOCAL(out.pbData.cast())));
            Ok(bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 第一次连上服务器时记下的指纹：跟着服务器地址走，再记只改值，文件被删掉重新生成时接着用
    #[test]
    fn server_trust_roundtrip_and_survives_regeneration() {
        let mut doc: DocumentMut = template().parse().unwrap();
        put_trust(&mut doc, "relay.example.com:4433", &[0xab; 32]);
        let text = doc.to_string();
        assert!(text.contains(&trust_comment()));
        assert_eq!(
            saved_trust(&text, "relay.example.com:4433"),
            Some([0xab; 32])
        );
        assert_eq!(saved_trust(&text, "other:4433"), None);
        put_trust(&mut doc, "other:4433", &[1; 32]);
        let text = doc.to_string();
        assert_eq!(text.lines().filter(|l| *l == "[server_trust]").count(), 1);
        assert_eq!(text.matches(trust_comment().as_str()).count(), 1);
        assert_eq!(saved_trust(&text, "other:4433"), Some([1; 32]));
        let again = regenerate(Some(&text)).unwrap().to_string();
        assert_eq!(saved_trust(&again, "other:4433"), Some([1; 32]));
        assert!(parse(&again).is_ok());
    }

    #[test]
    fn fingerprint_check_matches_the_parser() {
        let hex = "ab".repeat(32);
        for s in [
            String::new(),
            hex.clone(),
            ["AB"; 32].join(":"),
            format!(" {hex}\n"),
            "ab".repeat(31),
            format!("sha256: {hex}"),
            "é".into(),
        ] {
            assert_eq!(
                super::fingerprint_is_valid(&s),
                airhand_link::net::parse_fingerprint(&s).is_ok(),
                "{s:?}"
            );
        }
    }

    /// 模板就是默认配置；保存控制码、开关自动启动之后能读回来，用户的修改和注释都还在
    #[test]
    fn template_and_edits_roundtrip() {
        let mut text = template();
        assert_eq!(parse(&text).unwrap(), Settings::default());

        // 用户改了服务器地址，加了自己的注释
        text = text.replacen(
            "# server = \"relay.example.com:4433\"",
            "# 我的服务器\nserver = \"relay.example.com:4433\"",
            1,
        );
        let edit = |text: &str, f: &dyn Fn(&mut DocumentMut) -> Result<()>| {
            let mut doc: DocumentMut = text.parse().unwrap();
            f(&mut doc).unwrap();
            doc.to_string()
        };
        let code = Reclaim {
            code: 123_456,
            secret: [7; 16],
        };
        text = edit(&text, &|doc| {
            let t = doc["code"].as_table_mut().unwrap();
            t["code"] = toml_edit::value(i64::from(code.code));
            t["secret"] = toml_edit::value(secret::seal(&code.secret)?);
            doc["autostart"] = toml_edit::value(false);
            Ok(())
        });
        let s = parse(&text).unwrap();
        assert_eq!(s.server, "relay.example.com:4433");
        assert_eq!(s.code(), Some(code));
        assert!(!s.autostart);
        assert!(text.contains("# 我的服务器"));

        // 放弃控制码：表还在（注释也在），只是没有内容
        text = edit(&text, &|doc| {
            let t = doc["code"].as_table_mut().unwrap();
            t.remove("code");
            t.remove("secret");
            Ok(())
        });
        assert_eq!(parse(&text).unwrap().code(), None);
        assert!(text.contains("[code]"));

        // 别的账户 / 别的电脑加密的密钥打不开：当作没有控制码
        let foreign = "[code]\ncode = 123456\nsecret = \"AAAA\"\n";
        assert_eq!(parse(foreign).unwrap().code(), None);

        assert_eq!(super::mcp_display_name(""), "MCP");
        assert_eq!(super::mcp_display_name("mac-wujie"), "mac-wujie (MCP)");
        let long_host = "张".repeat(70);
        let tagged = super::mcp_display_name(&long_host);
        assert_eq!(tagged.chars().count(), 64);
        assert!(tagged.ends_with(" (MCP)"));
    }

    fn device(code: &str) -> crate::devices::Device {
        crate::devices::Device {
            code: code.into(),
            alias: None,
            name: format!("PC-{code}"),
            os: "macOS 15.3".into(),
            resume: None,
            last_used: 1_762_597_230_000,
            quality: None,
            mouse: None,
            swap_ctrl_command: None,
            invert_scroll: None,
            auto_privacy: None,
            lock_on_disconnect: None,
            mute_host_audio: None,
            auto_unlock: None,
            mac: None,
            host_key: None,
        }
    }

    /// 被控端的身份、配对码、配对过的控制端、控制台的身份：保存之后读得回来，文件被删掉重新生成时接着用
    #[test]
    fn security_state_roundtrip_and_survives_regeneration() {
        let mut doc: DocumentMut = template().parse().unwrap();
        let key = [9u8; 32];
        host_table(&mut doc).unwrap()["key"] =
            toml_edit::value(secret::seal_bytes(&key, secret::Kind::HostKey).unwrap());
        let t = host_table(&mut doc).unwrap();
        t["pairing"] =
            toml_edit::value(secret::seal_bytes(b"482913", secret::Kind::Pairing).unwrap());
        t["pairing_locked"] = toml_edit::value(true);
        let paired = vec![Paired {
            key: "cd".repeat(32),
            name: "DESIGN-PC".into(),
            since: 1_762_597_230_000,
        }];
        put_paired(&mut doc, &paired);
        let text = doc.to_string();
        assert!(text.contains(&host_comment()));
        assert!(text.contains(&paired_comment()));
        let s = host_security_in(&text.parse().unwrap());
        assert_eq!(s.key, Some(key));
        let state = PairingState {
            code: "482913".into(),
            locked: true,
            paired: paired.clone(),
        };
        assert_eq!(s.pairing, state);
        // 设置不受影响
        assert_eq!(parse(&text).unwrap(), Settings::default());
        // 文件被删掉之后重新生成：身份和配对都还在
        let again = regenerate(Some(&text)).unwrap();
        let s = host_security_in(&again);
        assert_eq!(s.key, Some(key));
        assert_eq!(s.pairing, state);

        // 一次保存整个配对状态：更换控制码之后没有配对过的了，[[paired]] 也没了，身份不动
        let mut doc = again;
        let next = PairingState {
            code: "731205".into(),
            locked: false,
            paired: Vec::new(),
        };
        let sealed = secret::seal_bytes(next.code.as_bytes(), secret::Kind::Pairing).unwrap();
        let t = host_table(&mut doc).unwrap();
        t["pairing"] = toml_edit::value(sealed);
        t["pairing_locked"] = toml_edit::value(next.locked);
        put_paired(&mut doc, &next.paired);
        let text = doc.to_string();
        assert!(!text.contains("[[paired]]"));
        let s = host_security_in(&text.parse().unwrap());
        assert_eq!((s.key, s.pairing), (Some(key), next));
    }

    /// 选过的界面语言：写在设置后面、带一段说明，再选只改值；文件被删掉重新生成时接着用；没写、写错了就跟随系统语言
    #[test]
    fn language_is_saved() {
        assert_eq!(parse("").unwrap().language, None);
        assert_eq!(parse("language = \"en\"").unwrap().language, Some(Lang::En));
        assert_eq!(
            parse("language = \" zh \"").unwrap().language,
            Some(Lang::Zh)
        );
        assert_eq!(parse("language = \"fr\"").unwrap().language, None);

        let tpl = template();
        let mut doc: DocumentMut = tpl.parse().unwrap();
        put_language(&mut doc, Lang::En);
        let text = doc.to_string();
        let note = language_note();
        let note = note.lines().next().unwrap();
        let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
        assert!(
            text.starts_with(tpl.lines().next().unwrap()),
            "开头的说明不在第一行了"
        );
        assert!(at(note) < at("language = \"en\""));
        assert!(at("language = \"en\"") < at("[code]"));
        // Windows 的模板里有 autostart：排在它后面
        #[cfg(windows)]
        assert!(at("autostart = true") < at(note));
        for line in tpl.lines().filter(|l| !l.is_empty()) {
            assert!(text.contains(line), "少了 {line:?}");
        }
        assert_eq!(parse(&text).unwrap().language, Some(Lang::En));

        put_language(&mut doc, Lang::Zh);
        let text = doc.to_string();
        assert_eq!(text.matches(note).count(), 1);
        assert_eq!(text.matches("language = ").count(), 1);
        let s = parse(&text).unwrap();
        assert_eq!(s.language, Some(Lang::Zh));
        assert_eq!(
            s,
            Settings {
                language: Some(Lang::Zh),
                ..Settings::default()
            }
        );

        let again = regenerate(Some(&text)).unwrap().to_string();
        assert_eq!(parse(&again).unwrap().language, Some(Lang::Zh));
        assert_eq!(again.matches("language = ").count(), 1);
    }

    /// 我的设备写在 [code] 后面，带一段说明；再次保存时整个换掉，说明只有一份；删光了就没有 [[device]]
    #[test]
    fn devices_in_the_file() {
        let mut doc: DocumentMut = template().parse().unwrap();
        put_devices(&mut doc, &[device("482913"), device("731205")]);
        let text = doc.to_string();
        assert_eq!(text.matches("[[device]]").count(), 2);
        assert!(text.find("[code]").unwrap() < text.find("[[device]]").unwrap());
        let comment = devices_comment();
        let first_line = comment.lines().next().unwrap();
        assert!(text.contains(first_line));
        let reread: DocumentMut = text.parse().unwrap();
        assert_eq!(
            crate::devices::entries(&reread),
            vec![device("482913"), device("731205")]
        );
        // 设置不受影响
        assert_eq!(parse(&text).unwrap(), Settings::default());

        let mut doc = reread;
        put_devices(&mut doc, &[device("731205")]);
        let text = doc.to_string();
        assert_eq!(text.matches("[[device]]").count(), 1);
        assert_eq!(text.matches(first_line).count(), 1);

        let mut doc: DocumentMut = text.parse().unwrap();
        put_devices(&mut doc, &[]);
        assert!(!doc.to_string().contains("[[device]]"));
        assert!(doc.to_string().contains("[code]"));
    }

    /// 文件被删掉后重新生成：服务器等设置回到默认，控制码、开机自动启动、我的设备接着用
    #[test]
    fn regenerate_keeps_state() {
        let mut doc: DocumentMut = template().parse().unwrap();
        doc["server"] = toml_edit::value("relay.example.com:4433");
        doc["autostart"] = toml_edit::value(false);
        let code = Reclaim {
            code: 654_321,
            secret: [9; 16],
        };
        let t = doc["code"].as_table_mut().unwrap();
        t["code"] = toml_edit::value(i64::from(code.code));
        t["secret"] = toml_edit::value(secret::seal(&code.secret).unwrap());
        put_devices(&mut doc, &[device("482913")]);
        let before = doc.to_string();

        let after = regenerate(Some(&before)).unwrap().to_string();
        let s = parse(&after).unwrap();
        assert_eq!(s.server, DEFAULT_SERVER);
        assert_eq!(s.code(), Some(code));
        // 开机自动启动（Windows）、登录时自动启动的记录（macOS）接着用；Linux 没有这一项，是默认值
        assert_eq!(s.autostart, cfg!(target_os = "linux"));
        assert_eq!(
            crate::devices::entries(&after.parse().unwrap()),
            vec![device("482913")]
        );
        // 模板的注释都还在，而且在原来的位置
        let tpl = template();
        let secret_note = tpl.lines().find(|l| l.starts_with("# secret")).unwrap();
        assert!(after.lines().next().unwrap().starts_with("# Airhand"));
        assert!(after.find(secret_note).unwrap() < after.find("[code]").unwrap());

        // 之前的文件是手写的、没有注释：生成的文件照样有说明
        let bare = format!(
            "[code]\ncode = 654321\nsecret = \"{}\"\n",
            secret::seal(&code.secret).unwrap()
        );
        let after = regenerate(Some(&bare)).unwrap().to_string();
        assert!(after.contains(secret_note));
        assert_eq!(parse(&after).unwrap().code(), Some(code));

        // 不知道之前的内容（或者之前的内容坏了）：就是默认配置
        assert_eq!(regenerate(None).unwrap().to_string(), template());
        assert_eq!(regenerate(Some("[code")).unwrap().to_string(), template());
    }

    /// macOS / Linux 的模板里没有 autostart（macOS 上有没有它表示是否已经按默认打开过登录时自动启动）。
    /// 加上时带一段说明，排在文件开头的说明后面、[code] 的说明前面；之后只改值
    #[test]
    #[cfg(not(windows))]
    fn autostart_goes_after_the_header() {
        let tpl = template();
        let mut doc: DocumentMut = tpl.parse().unwrap();
        assert!(!doc.contains_key("autostart"));
        put_autostart(&mut doc, true);
        let text = doc.to_string();
        println!("{text}");
        let note = autostart_note();
        let note = note.lines().next().unwrap();
        let first_line = tpl.lines().next().unwrap();
        let fp_line = tpl.lines().find(|l| l.starts_with("# server_fp")).unwrap();
        let code_note = tpl
            .lines()
            .rev()
            .skip_while(|l| !l.starts_with("[code]"))
            .skip(1)
            .take_while(|l| l.starts_with('#'))
            .last()
            .unwrap();
        let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("missing {s:?}"));
        assert!(text.starts_with(first_line), "开头的说明不在第一行了");
        assert!(at(fp_line) < at(note));
        assert!(at(note) < at("autostart = true"));
        assert!(at("autostart = true") < at(code_note));
        assert!(at(code_note) < at("[code]"));
        // 空行隔开，不和前后的说明挤在一起
        assert!(text.contains(&format!("\n\n{note}")));
        assert!(text.contains(&format!("autostart = true\n\n{code_note}")));
        // 模板里原有的说明一行都不少
        for line in tpl.lines().filter(|l| !l.is_empty()) {
            assert!(text.contains(line), "少了 {line:?}");
        }
        assert!(parse(&text).unwrap().autostart);

        // 再改只改值，说明只有一份
        put_autostart(&mut doc, false);
        let text = doc.to_string();
        assert_eq!(text.matches(note).count(), 1);
        assert!(!parse(&text).unwrap().autostart);

        // 用户自己写了 server：加在它后面，开头的说明不动
        let mine = tpl.replacen(
            "# server = \"relay.example.com:4433\"",
            "server = \"relay.example.com:4433\"",
            1,
        );
        let mut doc: DocumentMut = mine.parse().unwrap();
        put_autostart(&mut doc, true);
        let text = doc.to_string();
        assert!(text.starts_with(first_line));
        assert!(text.find("server = ").unwrap() < text.find("autostart = true").unwrap());
        let s = parse(&text).unwrap();
        assert!(s.autostart);
        assert_eq!(s.server, "relay.example.com:4433");
    }

    /// 真正的文件：
    /// * 没有时按默认配置生成（macOS / Linux：目录 700、文件 600），保存的控制码和设备读得回来；
    /// * 运行中文件、或者整个目录被删掉，很快就按默认配置重新生成，控制码和设备还在，删之前手动改过的也在
    #[test]
    fn file_lifecycle() {
        use std::time::Instant;
        let root = std::env::temp_dir().join(format!(
            "airhand-config-test-{:016x}",
            rand::random::<u64>()
        ));
        let dir = root.join("airhand");
        let file = dir.join(FILE_NAME);
        TEST_PATH.with(|p| *p.borrow_mut() = Some(file.clone()));
        let wait_for = |what: &str, ok: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ok() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        #[cfg(unix)]
        let mode = |p: &Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).unwrap().permissions().mode() & 0o777
        };

        // 第一次运行：目录和文件都没有
        ensure_file().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), template());
        #[cfg(unix)]
        {
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }

        let code = Reclaim {
            code: 654_321,
            secret: [3; 16],
        };
        save_code(Some(code)).unwrap();
        let mut d = device("482913");
        save_devices(&crate::devices::for_file(vec![d.clone()]).unwrap()).unwrap();
        assert_eq!(crate::devices::load(), vec![d.clone()]);
        assert_eq!(parse(&read_text().unwrap()).unwrap().code(), Some(code));
        // Windows：文件里没有明文的控制码
        #[cfg(windows)]
        assert!(!read_text().unwrap().contains("code = \"482913\""));
        #[cfg(not(windows))]
        assert!(read_text().unwrap().contains("code = \"482913\""));

        keep_file();
        std::fs::remove_file(&file).unwrap();
        wait_for("the file to be recreated", &|| file.exists());
        let text = read_text().unwrap();
        assert!(text.starts_with("# Airhand"));
        assert_eq!(parse(&text).unwrap().code(), Some(code));
        assert_eq!(crate::devices::load(), vec![d.clone()]);

        // 手动给设备起了个名字，然后整个目录被删掉
        let edited = text.replace(
            "name = \"PC-482913\"",
            "name = \"PC-482913\"\nalias = \"书房\"",
        );
        assert_ne!(edited, text);
        std::fs::write(&file, edited).unwrap();
        d.alias = Some("书房".into());
        wait_for("the edit to be noticed", &|| {
            last().as_deref().is_some_and(|t| t.contains("书房"))
        });
        std::fs::remove_dir_all(&dir).unwrap();
        wait_for("the directory to be recreated", &|| file.exists());
        assert_eq!(crate::devices::load(), vec![d]);
        assert_eq!(parse(&read_text().unwrap()).unwrap().code(), Some(code));
        #[cfg(unix)]
        {
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }

        STOP_KEEPING.store(true, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(KEEP_CHECK * 4);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// macOS 的配置目录以 bundle ID 命名，要和 tauri.conf.json 一致
    #[test]
    fn bundle_id_matches_tauri_conf() {
        let conf = include_str!("../tauri.conf.json");
        assert!(conf.contains(&format!("\"identifier\": \"{BUNDLE_ID}\"")));
    }

    #[test]
    fn privacy_wallpaper_is_saved() {
        assert_eq!(parse("").unwrap().privacy_wallpaper, None);
        assert_eq!(
            parse("privacy_wallpaper = \"  \"")
                .unwrap()
                .privacy_wallpaper,
            None
        );
        assert_eq!(
            parse("privacy_wallpaper = \"/Users/alice/wall.png\"")
                .unwrap()
                .privacy_wallpaper
                .as_deref(),
            Some("/Users/alice/wall.png")
        );

        let tpl = template();
        let mut doc: DocumentMut = tpl.parse().unwrap();
        apply_privacy_wallpaper(&mut doc, Some("  /tmp/wall-1.png  "));
        let text = doc.to_string();
        let note = privacy_wallpaper_note();
        let note_line = note.lines().next().unwrap();
        assert!(text.starts_with(tpl.lines().next().unwrap()));
        assert!(text.contains(note_line));
        assert!(text.find(note_line).unwrap() < text.find("privacy_wallpaper").unwrap());
        assert!(text.find("privacy_wallpaper").unwrap() < text.find("[code]").unwrap());
        for line in tpl.lines().filter(|l| !l.is_empty()) {
            assert!(text.contains(line), "missing template line {line:?}");
        }
        assert_eq!(
            parse(&text).unwrap().privacy_wallpaper.as_deref(),
            Some("/tmp/wall-1.png")
        );

        // 更新路径：只改值，注释保留一份
        apply_privacy_wallpaper(&mut doc, Some("/tmp/wall-2.jpg"));
        let text = doc.to_string();
        assert_eq!(text.matches(note_line).count(), 1);
        assert_eq!(
            parse(&text).unwrap().privacy_wallpaper.as_deref(),
            Some("/tmp/wall-2.jpg")
        );

        // 文件被删后重新生成也保留壁纸设置
        let regen = regenerate(Some(&text)).unwrap().to_string();
        assert_eq!(
            parse(&regen).unwrap().privacy_wallpaper.as_deref(),
            Some("/tmp/wall-2.jpg")
        );

        // 清除当前壁纸切回纯黑（None 或空白字符串均移除 privacy_wallpaper，同时保留历史）
        apply_privacy_wallpaper(&mut doc, None);
        let cleared = doc.to_string();
        let parsed_cleared = parse(&cleared).unwrap();
        assert_eq!(parsed_cleared.privacy_wallpaper, None);
        assert_eq!(
            parsed_cleared.privacy_wallpaper_history,
            vec!["/tmp/wall-2.jpg", "/tmp/wall-1.png"]
        );
        assert!(!cleared.contains("privacy_wallpaper ="));

        apply_privacy_wallpaper(&mut doc, Some("/tmp/wall-3.webp"));
        apply_privacy_wallpaper(&mut doc, Some("   "));
        let parsed_after_blank = parse(&doc.to_string()).unwrap();
        assert_eq!(parsed_after_blank.privacy_wallpaper, None);
        assert_eq!(
            parsed_after_blank.privacy_wallpaper_history,
            vec!["/tmp/wall-3.webp", "/tmp/wall-2.jpg", "/tmp/wall-1.png"]
        );
    }

    #[test]
    fn privacy_wallpaper_legacy_migration_history_cap_and_regenerate() {
        // Legacy <= v0.5.5 config: only `privacy_wallpaper`, no `privacy_wallpaper_history`
        let legacy = "privacy_wallpaper = \"/Users/alice/legacy.png\"\n[code]\n";
        let parsed = parse(legacy).unwrap();
        assert_eq!(
            parsed.privacy_wallpaper.as_deref(),
            Some("/Users/alice/legacy.png")
        );
        assert_eq!(
            parsed.privacy_wallpaper_history,
            vec!["/Users/alice/legacy.png"]
        );

        // Switching legacy config to Pure Black (None) MUST preserve legacy wallpaper in history!
        let mut doc: DocumentMut = legacy.parse().unwrap();
        apply_privacy_wallpaper(&mut doc, None);
        let after_black = doc.to_string();
        let s = parse(&after_black).unwrap();
        assert_eq!(s.privacy_wallpaper, None);
        assert_eq!(s.privacy_wallpaper_history, vec!["/Users/alice/legacy.png"]);
        assert!(!after_black.contains("privacy_wallpaper ="));
        assert!(after_black.contains("privacy_wallpaper_history"));

        // Regenerate preserves history even while active wallpaper is Pure Black (None)
        let regen = regenerate(Some(&after_black)).unwrap().to_string();
        let s_regen = parse(&regen).unwrap();
        assert_eq!(s_regen.privacy_wallpaper, None);
        assert_eq!(
            s_regen.privacy_wallpaper_history,
            vec!["/Users/alice/legacy.png"]
        );

        // Deduplication (most-recent-first) and 10-item cap
        let mut doc: DocumentMut = template().parse().unwrap();
        for i in 1..=12 {
            apply_privacy_wallpaper(&mut doc, Some(&format!("/tmp/wp-{i}.png")));
        }
        // Re-selecting an existing wallpaper moves it to index 0 without duplication
        apply_privacy_wallpaper(&mut doc, Some("/tmp/wp-5.png"));
        let s = parse(&doc.to_string()).unwrap();
        assert_eq!(s.privacy_wallpaper.as_deref(), Some("/tmp/wp-5.png"));
        assert_eq!(
            s.privacy_wallpaper_history.len(),
            MAX_PRIVACY_WALLPAPER_HISTORY
        );
        assert_eq!(s.privacy_wallpaper_history[0], "/tmp/wp-5.png");
        assert_eq!(s.privacy_wallpaper_history[1], "/tmp/wp-12.png");
        assert_eq!(
            s.privacy_wallpaper_history
                .iter()
                .filter(|p| p.as_str() == "/tmp/wp-5.png")
                .count(),
            1
        );
        // Oldest entries (wp-1, wp-2) were evicted by the 10-item cap
        assert!(!s.privacy_wallpaper_history.contains(&"/tmp/wp-1.png".to_string()));
        assert!(!s.privacy_wallpaper_history.contains(&"/tmp/wp-2.png".to_string()));

        // Explicit state write: clearing all history when on Pure Black removes both keys
        apply_privacy_wallpaper_state(&mut doc, None, &[]);
        let emptied = doc.to_string();
        let s_empty = parse(&emptied).unwrap();
        assert_eq!(s_empty.privacy_wallpaper, None);
        assert!(s_empty.privacy_wallpaper_history.is_empty());
        assert!(!emptied.contains("privacy_wallpaper_history"));

        // End-to-end file test for save_privacy_wallpaper(None) on a legacy config.toml
        let root = std::env::temp_dir().join(format!(
            "airhand-wp-cfg-{:016x}",
            rand::random::<u64>()
        ));
        let cfg_file = root.join(FILE_NAME);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&cfg_file, legacy).unwrap();
        set_test_path(Some(cfg_file.clone()));
        save_privacy_wallpaper(None).unwrap();
        let saved_text = read_text().unwrap();
        set_test_path(None);
        let _ = std::fs::remove_dir_all(&root);

        let saved_parsed = parse(&saved_text).unwrap();
        assert_eq!(saved_parsed.privacy_wallpaper, None);
        assert_eq!(
            saved_parsed.privacy_wallpaper_history,
            vec!["/Users/alice/legacy.png"]
        );
    }

    #[test]
    fn remove_privacy_wallpaper_item_handles_inactive_and_active_fallback_to_pure_black() {
        let mut doc: DocumentMut = template().parse().unwrap();
        apply_privacy_wallpaper(&mut doc, Some("/tmp/wp-a.png"));
        apply_privacy_wallpaper(&mut doc, Some("/tmp/wp-b.png"));
        apply_privacy_wallpaper(&mut doc, Some("/tmp/wp-c.png"));

        // 1. Removing an inactive item keeps current active intact
        apply_remove_privacy_wallpaper_item(&mut doc, "/tmp/wp-b.png");
        let s1 = parse(&doc.to_string()).unwrap();
        assert_eq!(s1.privacy_wallpaper.as_deref(), Some("/tmp/wp-c.png"));
        assert_eq!(
            s1.privacy_wallpaper_history,
            vec!["/tmp/wp-c.png", "/tmp/wp-a.png"]
        );

        // 2. Removing the currently active item switches active back to Pure Black (None) while preserving other history
        apply_remove_privacy_wallpaper_item(&mut doc, "  /tmp/wp-c.png  ");
        let after_active_removed = doc.to_string();
        let s2 = parse(&after_active_removed).unwrap();
        assert_eq!(s2.privacy_wallpaper, None);
        assert_eq!(s2.privacy_wallpaper_history, vec!["/tmp/wp-a.png"]);
        assert!(!after_active_removed.contains("privacy_wallpaper ="));

        // 3. Removing a non-existent or blank item is a safe no-op
        apply_remove_privacy_wallpaper_item(&mut doc, "/tmp/not-present.png");
        apply_remove_privacy_wallpaper_item(&mut doc, "   ");
        let s3 = parse(&doc.to_string()).unwrap();
        assert_eq!(s3.privacy_wallpaper, None);
        assert_eq!(s3.privacy_wallpaper_history, vec!["/tmp/wp-a.png"]);

        // 4. Removing the last remaining item via remove_privacy_wallpaper_item clears both keys cleanly
        let root = std::env::temp_dir().join(format!(
            "airhand-wp-rm-{:016x}",
            rand::random::<u64>()
        ));
        let cfg_file = root.join(FILE_NAME);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&cfg_file, doc.to_string()).unwrap();
        set_test_path(Some(cfg_file.clone()));
        remove_privacy_wallpaper_item("/tmp/wp-a.png").unwrap();
        let final_text = read_text().unwrap();
        set_test_path(None);
        let _ = std::fs::remove_dir_all(&root);

        let s4 = parse(&final_text).unwrap();
        assert_eq!(s4.privacy_wallpaper, None);
        assert!(s4.privacy_wallpaper_history.is_empty());
        assert!(!final_text.contains("privacy_wallpaper_history"));
    }

    #[test]
    fn auto_receive_dir_is_saved() {
        assert_eq!(parse("").unwrap().auto_receive_dir, None);
        assert_eq!(
            parse("auto_receive_dir = \"  \"").unwrap().auto_receive_dir,
            None
        );
        assert_eq!(
            parse("auto_receive_dir = \"/Users/alice/Downloads\"")
                .unwrap()
                .auto_receive_dir
                .as_deref(),
            Some("/Users/alice/Downloads")
        );

        let tpl = template();
        let mut doc: DocumentMut = tpl.parse().unwrap();
        apply_auto_receive_dir(&mut doc, Some("  /tmp/airhand-recv-1  "));
        let text = doc.to_string();
        let note = auto_receive_dir_note();
        let note_line = note.lines().next().unwrap();
        assert!(text.starts_with(tpl.lines().next().unwrap()));
        assert!(text.contains(note_line));
        assert!(text.find(note_line).unwrap() < text.find("auto_receive_dir").unwrap());
        assert!(text.find("auto_receive_dir").unwrap() < text.find("[code]").unwrap());
        assert_eq!(
            parse(&text).unwrap().auto_receive_dir.as_deref(),
            Some("/tmp/airhand-recv-1")
        );

        // 更新路径：只改值，注释保留一份
        apply_auto_receive_dir(&mut doc, Some("/tmp/airhand-recv-2"));
        let text = doc.to_string();
        assert_eq!(text.matches(note_line).count(), 1);
        assert_eq!(
            parse(&text).unwrap().auto_receive_dir.as_deref(),
            Some("/tmp/airhand-recv-2")
        );

        // 文件被删后重新生成也保留自动接收目录设置
        let regen = regenerate(Some(&text)).unwrap().to_string();
        assert_eq!(
            parse(&regen).unwrap().auto_receive_dir.as_deref(),
            Some("/tmp/airhand-recv-2")
        );

        // 清除（None 或空白字符串均移除该键）
        apply_auto_receive_dir(&mut doc, None);
        let cleared = doc.to_string();
        assert_eq!(parse(&cleared).unwrap().auto_receive_dir, None);
        assert!(!cleared.contains("auto_receive_dir ="));

        apply_auto_receive_dir(&mut doc, Some("/tmp/airhand-recv-3"));
        apply_auto_receive_dir(&mut doc, Some("   "));
        assert_eq!(parse(&doc.to_string()).unwrap().auto_receive_dir, None);
    }

    #[test]
    fn current_local_code_and_paired_controller_read_plaintext_without_dpapi() {
        let toml = r#"
[code]
code = 931258
secret = "not-decryptable-by-other-user"

[host]
key = "not-decryptable"
pairing = "not-decryptable"

[[paired]]
key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
name = "mac-xiling (MCP)"
"#;
        assert_eq!(current_local_code_in(toml), Some(931258));
        assert!(is_paired_controller_in(
            toml,
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF"
        ));
        assert!(!is_paired_controller_in(toml, "ffffffff"));
        assert_eq!(current_local_code_in("[code]\ncode = 42\n"), None);
        assert_eq!(current_local_code_in(""), None);
    }

    #[test]
    fn vdisplay_profiles_roundtrip_per_controller_and_survive_regenerate() {
        let mut key_a = [0u8; 32];
        key_a[0] = 0xab;
        key_a[7] = 0x0f;
        let id_a = controller_key_prefix(&key_a);
        assert_eq!(id_a, "ab0000000000000f");

        let mut key_b = [0x11u8; 32];
        key_b[0] = 0x22;
        let id_b = controller_key_prefix(&key_b);
        assert_eq!(id_b, "2211111111111111");

        let mut doc: DocumentMut = template().parse().unwrap();
        let prof_a = VirtualDisplayMemory {
            width: 1194,
            height: 834,
            hi_dpi: true,
            refresh_hz: 60,
        };
        let prof_b = VirtualDisplayMemory {
            width: 2560,
            height: 1440,
            hi_dpi: false,
            refresh_hz: 120,
        };
        put_vdisplay_profile(&mut doc, &id_a, prof_a);
        put_vdisplay_profile(&mut doc, &id_b, prof_b);
        let text = doc.to_string();

        assert_eq!(load_vdisplay_profile_in(&text, &id_a), Some(prof_a));
        assert_eq!(load_vdisplay_profile_in(&text, &id_b), Some(prof_b));
        assert_eq!(load_vdisplay_profile_in(&text, "not-valid"), None);

        let regen = regenerate(Some(&text)).unwrap().to_string();
        assert_eq!(load_vdisplay_profile_in(&regen, &id_a), Some(prof_a));
        assert_eq!(load_vdisplay_profile_in(&regen, &id_b), Some(prof_b));
    }

    #[test]
    fn ipad_display_autostart_defaults_to_token_presence_and_preserves_explicit_false() {
        let unset = parse("").unwrap();
        assert!(!unset.ipad_display_autostart);
        assert!(!unset.ipad_display_autostart_explicit);
        assert!(!resolve_effective_ipad_autostart(&unset, false));
        assert!(resolve_effective_ipad_autostart(&unset, true));

        let explicit_true = parse("ipad_display_autostart = true\n").unwrap();
        assert!(explicit_true.ipad_display_autostart);
        assert!(explicit_true.ipad_display_autostart_explicit);
        assert!(resolve_effective_ipad_autostart(&explicit_true, false));

        let explicit_false = parse("ipad_display_autostart = false\n").unwrap();
        assert!(!explicit_false.ipad_display_autostart);
        assert!(explicit_false.ipad_display_autostart_explicit);
        assert!(!resolve_effective_ipad_autostart(&explicit_false, true));

        // Writing true and false persists `ipad_display_autostart = true/false` explicitly and survives regenerate().
        let tpl = template();
        let mut doc: DocumentMut = tpl.parse().unwrap();
        put_ipad_display_autostart(&mut doc, true);
        let saved_on = doc.to_string();
        let note = ipad_display_autostart_note();
        let note_line = note.lines().next().unwrap();
        assert!(saved_on.contains(note_line));
        assert!(saved_on.contains("ipad_display_autostart = true"));
        let parsed_on = parse(&saved_on).unwrap();
        assert!(parsed_on.ipad_display_autostart_explicit);
        assert!(parsed_on.ipad_display_autostart);

        put_ipad_display_autostart(&mut doc, false);
        let saved_off = doc.to_string();
        assert_eq!(saved_off.matches(note_line).count(), 1);
        assert!(saved_off.contains("ipad_display_autostart = false"));
        let parsed_off = parse(&saved_off).unwrap();
        assert!(parsed_off.ipad_display_autostart_explicit);
        assert!(!parsed_off.ipad_display_autostart);
        assert!(!resolve_effective_ipad_autostart(&parsed_off, true));

        let regen_off = regenerate(Some(&saved_off)).unwrap().to_string();
        let parsed_regen_off = parse(&regen_off).unwrap();
        assert!(parsed_regen_off.ipad_display_autostart_explicit);
        assert!(!parsed_regen_off.ipad_display_autostart);
        assert!(!resolve_effective_ipad_autostart(&parsed_regen_off, true));
    }
}
