//! macOS system-level virtual microphone HAL driver (`AirhandAudio.driver`) status, secure
//! root installation/uninstallation/reload, and Seed-driven DST for the production C11 HAL core.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use airhand_proto::session::MicDriverState;
use anyhow::{Result, bail};
use serde::Serialize;

use super::native::HalLoadState;

const APP_BUNDLE_ID: &str = "app.airhand.client";
const DRIVER_NAME: &str = "AirhandAudio.driver";
const DRIVER_BUNDLE_ID: &str = "app.airhand.audio.driver";
const INSTALLED_DRIVER_PATH: &str = "/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver";

/// Minimum `AirhandAudio.driver` version compatible with macOS `HALS_IOEngine2`
/// (`kAudioServerPlugInHostClientID == 0` on device-level `StartIO` / `StopIO` / `WriteMix`).
/// `v1.0.0` rejects `StartIO(inClientID=0)` with `Core Audio 2003329396` ('what').
pub(super) const MIN_COMPATIBLE_DRIVER_VERSION: (u32, u32, u32) = (1, 0, 1);
pub(super) const MIN_COMPATIBLE_DRIVER_VERSION_STR: &str = "1.0.1";

pub(super) fn parse_driver_version(raw: &str) -> Option<(u32, u32, u32)> {
    let core = raw.trim().split(['-', '+']).next()?;
    if core.is_empty() {
        return None;
    }
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub(super) fn is_hal_version_compatible(ver: &str) -> bool {
    parse_driver_version(ver).is_some_and(|v| v >= MIN_COMPATIBLE_DRIVER_VERSION)
}

fn is_bundled_newer_than_installed(bundled: &str, installed: &str) -> bool {
    match (parse_driver_version(bundled), parse_driver_version(installed)) {
        (Some(b), Some(i)) => b > i,
        _ => bundled != installed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayDriverHint {
    None,
    NeedsUpgrade { can_install: bool, mic_active: bool },
    NeedsReload { mic_active: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MacMicDriverStatus {
    /// One of: "ready" | "missing" | "outdated" | "pending_restart"
    pub state: String,
    pub bundled_version: Option<String>,
    pub installed_version: Option<String>,
    pub loaded_version: Option<String>,
    pub can_install: bool,
    pub mic_active: bool,
    pub reason: Option<String>,
}

/// Locates `AirhandAudio.driver` exclusively from the running `Airhand.app/Contents/PlugIns/`.
fn bundled_driver_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?; // Contents/MacOS/airhand -> Contents
    let candidate = contents.join("PlugIns").join(DRIVER_NAME);
    if candidate.is_dir() && !candidate.is_symlink() {
        Some(candidate)
    } else {
        None
    }
}

fn app_bundle_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?.parent()?.parent()?; // .../Airhand.app
    if app.extension().and_then(|e| e.to_str()) == Some("app") && app.is_dir() {
        Some(app.to_path_buf())
    } else {
        None
    }
}

fn plist_string(bundle: &Path, key: &str) -> Option<String> {
    let plist = bundle.join("Contents").join("Info.plist");
    if !plist.is_file() {
        return None;
    }
    let out = Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", &format!("Print :{key}")])
        .arg(&plist)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn verify_bundle_signature(path: &Path) -> bool {
    Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "--verbose=2"])
        .arg(path)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Extracts the exact SHA-256 fingerprint of the leaf signing certificate embedded in `path`.
/// Returns `None` for ad-hoc or unsigned bundles (which have no signing certificate chain),
/// preventing same-CN different-key certificate spoofing.
fn leaf_cert_sha256(path: &Path) -> Option<String> {
    let tmp = std::env::temp_dir().join(format!(
        "airhand-cert-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&tmp).ok()?;
    let prefix = tmp.join("cert");
    let extract_arg = format!("--extract-certificates={}", prefix.display());
    let cs = Command::new("/usr/bin/codesign")
        .args(["-dv", &extract_arg])
        .arg(path)
        .output()
        .ok();
    let leaf = tmp.join("cert0");
    let fp = if cs.is_some_and(|o| o.status.success()) && leaf.is_file() {
        Command::new("/usr/bin/openssl")
            .args(["x509", "-inform", "DER", "-in"])
            .arg(&leaf)
            .args(["-noout", "-fingerprint", "-sha256"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_openssl_sha256_fingerprint(&String::from_utf8_lossy(&o.stdout)))
    } else {
        None
    };
    let _ = std::fs::remove_dir_all(&tmp);
    fp
}

fn parse_openssl_sha256_fingerprint(raw: &str) -> Option<String> {
    let (_, rhs) = raw.trim().split_once('=')?;
    let hex: String = rhs
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (hex.len() == 64).then_some(hex)
}

fn verify_cert_fingerprint_match(
    app_fp: Option<&str>,
    driver_fp: Option<&str>,
) -> std::result::Result<String, String> {
    let Some(app) = app_fp else {
        return Err("Airhand.app has no leaf signing certificate (ad-hoc/unsigned)".into());
    };
    let Some(drv) = driver_fp else {
        return Err("AirhandAudio.driver has no leaf signing certificate (ad-hoc/unsigned)".into());
    };
    if app != drv {
        return Err(
            "leaf signing certificate SHA-256 mismatch between Airhand.app and AirhandAudio.driver"
                .into(),
        );
    }
    Ok(app.to_string())
}

/// Strictly validates BOTH the running `Airhand.app` AND its bundled `AirhandAudio.driver`
/// before prompting for admin elevation (bundle ID, strict signature, and exact leaf cert SHA-256).
fn validate_bundled_driver() -> std::result::Result<(PathBuf, String, String), String> {
    let Some(driver) = bundled_driver_path() else {
        return Err("bundled AirhandAudio.driver not found in Airhand.app/Contents/PlugIns".into());
    };
    let Some(app) = app_bundle_path() else {
        return Err("Airhand is not running from a signed .app bundle".into());
    };
    if plist_string(&app, "CFBundleIdentifier").as_deref() != Some(APP_BUNDLE_ID) {
        return Err("unexpected host app bundle identifier".into());
    }
    if !verify_bundle_signature(&app) {
        return Err("Airhand.app failed strict codesign verification".into());
    }
    let Some(bid) = plist_string(&driver, "CFBundleIdentifier") else {
        return Err("bundled AirhandAudio.driver is missing CFBundleIdentifier".into());
    };
    if bid != DRIVER_BUNDLE_ID {
        return Err(format!("unexpected driver bundle identifier: {bid}"));
    }
    let Some(ver) = plist_string(&driver, "CFBundleShortVersionString") else {
        return Err("bundled AirhandAudio.driver is missing CFBundleShortVersionString".into());
    };
    if !verify_bundle_signature(&driver) {
        return Err("bundled AirhandAudio.driver failed strict codesign verification".into());
    }
    let app_fp = leaf_cert_sha256(&app);
    let drv_fp = leaf_cert_sha256(&driver);
    let fp = verify_cert_fingerprint_match(app_fp.as_deref(), drv_fp.as_deref())?;
    Ok((driver, ver, fp))
}

/// Pure status derivation helper decoupled from filesystem/CoreAudio for deterministic testing.
fn derive_driver_state(
    bundled_ver: Option<&str>,
    installed_ver: Option<&str>,
    load_state: &HalLoadState,
) -> (&'static str, Option<String>) {
    if let Some(inst) = installed_ver
        && !is_hal_version_compatible(inst)
    {
        return (
            "outdated",
            Some(format!(
                "installed AirhandAudio.driver v{inst} is older than v{MIN_COMPATIBLE_DRIVER_VERSION_STR} required by macOS CoreAudio HALS_IOEngine2; upgrade to enable automatic default input switching"
            )),
        );
    }
    match (installed_ver, load_state) {
        (None, HalLoadState::Absent) => ("missing", None),
        (None, HalLoadState::Loaded(_)) => ("pending_restart", None),
        (None, HalLoadState::Unreadable(err)) => (
            "pending_restart",
            Some(format!(
                "loaded driver version property is unreadable (OSStatus {err}); reload CoreAudio"
            )),
        ),
        (None, HalLoadState::QueryFailed(err)) => (
            "pending_restart",
            Some(format!("CoreAudio query failed (OSStatus {err})")),
        ),
        (Some(inst), HalLoadState::Absent) => {
            if bundled_ver.is_some_and(|b| is_bundled_newer_than_installed(b, inst)) {
                ("outdated", None)
            } else {
                ("pending_restart", None)
            }
        }
        (Some(inst), HalLoadState::Unreadable(err)) => {
            if bundled_ver.is_some_and(|b| is_bundled_newer_than_installed(b, inst)) {
                (
                    "outdated",
                    Some(format!(
                        "loaded driver version property is unreadable (OSStatus {err}); upgrade recommended"
                    )),
                )
            } else {
                (
                    "pending_restart",
                    Some(format!(
                        "loaded driver version property is unreadable (OSStatus {err}); reload CoreAudio"
                    )),
                )
            }
        }
        (Some(_), HalLoadState::QueryFailed(err)) => (
            "pending_restart",
            Some(format!("CoreAudio query failed (OSStatus {err})")),
        ),
        (Some(inst), HalLoadState::Loaded(loaded)) => {
            if bundled_ver.is_some_and(|b| is_bundled_newer_than_installed(b, inst)) {
                ("outdated", None)
            } else if inst != loaded || !is_hal_version_compatible(loaded) {
                ("pending_restart", None)
            } else {
                ("ready", None)
            }
        }
    }
}

static BUNDLED_TRAY_VER: OnceLock<Option<String>> = OnceLock::new();
static BUNDLED_INSTALLABLE: OnceLock<(Option<String>, bool)> = OnceLock::new();
static INSTALLED_VER_CACHE: Mutex<Option<(Option<SystemTime>, Option<String>)>> = Mutex::new(None);
static TRAY_STATE_CACHE: Mutex<Option<(Instant, &'static str)>> = Mutex::new(None);

fn cached_bundled_installable() -> (Option<&'static str>, bool) {
    let (ver, can_install) = BUNDLED_INSTALLABLE.get_or_init(|| match validate_bundled_driver() {
        Ok((_, ver, _)) => (Some(ver), true),
        Err(_) => (
            bundled_driver_path().and_then(|p| plist_string(&p, "CFBundleShortVersionString")),
            false,
        ),
    });
    (ver.as_deref(), *can_install)
}

pub(super) fn warm_bundled_driver_cache() {
    let _ = cached_bundled_installable();
}

/// Pure derivation of remote-session `MicDriverState` including `hal_client_eligible` so dev/ad-hoc
/// builds or certificate-mismatched installs never falsely advertise automatic default-mic switching.
fn derive_session_driver_state(
    bundled_ver: Option<&str>,
    can_install: bool,
    installed_ver: Option<&str>,
    load_state: &HalLoadState,
    hal_eligible: bool,
) -> MicDriverState {
    match derive_driver_state(bundled_ver, installed_ver, load_state).0 {
        "outdated" => MicDriverState::Outdated,
        "pending_restart" => MicDriverState::PendingReload,
        "ready" => {
            if hal_eligible {
                MicDriverState::Ready
            } else if can_install {
                // Installed driver version is >= 1.0.1, but its leaf signing certificate does not
                // match the running signed Airhand.app; reinstalling aligns the cert for HAL use.
                MicDriverState::Outdated
            } else {
                // Running from an unsigned/ad-hoc binary that cannot attach to AirhandAudio.driver.
                MicDriverState::NotInstalled
            }
        }
        _ => MicDriverState::NotInstalled,
    }
}

/// Fast (zero subprocesses after one-time warm-up) remote-session macOS HAL driver status snapshot.
pub(super) fn session_driver_info() -> (MicDriverState, bool) {
    let (bundled, can_install) = cached_bundled_installable();
    let inst = cached_installed_version_for_tray();
    let load = super::native::hal_load_state();
    let eligible = super::native::hal_client_eligible();
    let state = derive_session_driver_state(
        bundled,
        can_install,
        inst.as_deref(),
        &load,
        eligible,
    );
    (state, can_install)
}

pub(super) fn invalidate_tray_cache() {
    if let Ok(mut g) = INSTALLED_VER_CACHE.lock() {
        *g = None;
    }
    if let Ok(mut g) = TRAY_STATE_CACHE.lock() {
        *g = None;
    }
}

fn cached_installed_version_for_tray() -> Option<String> {
    let plist = Path::new(INSTALLED_DRIVER_PATH)
        .join("Contents")
        .join("Info.plist");
    let mtime = std::fs::symlink_metadata(&plist)
        .ok()
        .and_then(|m| m.modified().ok());
    if let Ok(guard) = INSTALLED_VER_CACHE.lock()
        && let Some((cached_mtime, ref ver)) = *guard
        && cached_mtime == mtime
    {
        return ver.clone();
    }
    let ver = if mtime.is_some() {
        read_installed_version()
    } else {
        None
    };
    if let Ok(mut guard) = INSTALLED_VER_CACHE.lock() {
        *guard = Some((mtime, ver.clone()));
    }
    ver
}

/// Fast, cached (5s TTL, zero `codesign`/`openssl` subprocesses) driver health hint for the macOS
/// menu bar tray so Host-mode users immediately see when an installed `AirhandAudio.driver` needs
/// a 1-click upgrade (`1.0.0` -> `1.0.1+`) or CoreAudio reload.
pub(crate) fn tray_hint() -> TrayDriverHint {
    let bundled = BUNDLED_TRAY_VER
        .get_or_init(|| {
            let _ = app_bundle_path()?;
            let drv = bundled_driver_path()?;
            plist_string(&drv, "CFBundleShortVersionString")
        })
        .as_deref();
    let now = Instant::now();
    let state = if let Ok(guard) = TRAY_STATE_CACHE.lock()
        && let Some((at, st)) = *guard
        && now.duration_since(at) < Duration::from_secs(5)
    {
        st
    } else {
        let inst = cached_installed_version_for_tray();
        let load = super::native::hal_load_state();
        let (st, _) = derive_driver_state(bundled, inst.as_deref(), &load);
        if let Ok(mut guard) = TRAY_STATE_CACHE.lock() {
            *guard = Some((now, st));
        }
        st
    };
    let mic_active = super::has_active_mic_session();
    match state {
        "outdated" => TrayDriverHint::NeedsUpgrade {
            can_install: bundled.is_some(),
            mic_active,
        },
        "pending_restart" => TrayDriverHint::NeedsReload { mic_active },
        _ => TrayDriverHint::None,
    }
}

fn read_installed_version() -> Option<String> {
    let installed_path = Path::new(INSTALLED_DRIVER_PATH);
    if installed_path.is_dir()
        && !installed_path.is_symlink()
        && plist_string(installed_path, "CFBundleIdentifier").as_deref() == Some(DRIVER_BUNDLE_ID)
    {
        plist_string(installed_path, "CFBundleShortVersionString")
    } else {
        None
    }
}

pub(crate) fn status() -> MacMicDriverStatus {
    let installed_version = read_installed_version();
    let load_state = super::native::hal_load_state();
    let loaded_version = match &load_state {
        HalLoadState::Loaded(v) => Some(v.clone()),
        HalLoadState::Absent | HalLoadState::Unreadable(_) | HalLoadState::QueryFailed(_) => None,
    };
    let (bundled_version, can_install, bundle_reason) = match validate_bundled_driver() {
        Ok((_, ver, _)) => (Some(ver), true, None),
        Err(err) => (
            bundled_driver_path().and_then(|p| plist_string(&p, "CFBundleShortVersionString")),
            false,
            Some(err),
        ),
    };
    let (state, load_reason) = derive_driver_state(
        bundled_version.as_deref(),
        installed_version.as_deref(),
        &load_state,
    );

    MacMicDriverStatus {
        state: state.to_string(),
        bundled_version,
        installed_version,
        loaded_version,
        can_install,
        mic_active: super::has_active_mic_session(),
        reason: load_reason.or(bundle_reason),
    }
}

/// Runs a fixed root shell script via `osascript` `on run argv` using `quoted form of` so NO
/// paths or arguments are ever interpolated into AppleScript source. Returns captured stdout.
fn run_elevated_script(script_body: &str, args: &[&str]) -> Result<String> {
    let applescript = r#"
on run argv
    set scriptBody to item 1 of argv
    set cmd to "/bin/sh -c " & quoted form of scriptBody & " --"
    repeat with i from 2 to count of argv
        set cmd to cmd & " " & quoted form of (item i of argv)
    end repeat
    do shell script cmd with administrator privileges
end run
"#;
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.arg("-e").arg(applescript).arg("--").arg(script_body);
    for a in args {
        cmd.arg(a);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.contains("-128") || stderr.to_lowercase().contains("user canceled") {
            bail!("cancelled");
        }
        bail!("privileged helper failed: {stderr}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

const BACKUP_PRESERVED_PREFIX: &str = "AIRHAND_BACKUP_PRESERVED=";

/// SIP-compatible `coreaudiod` reload helper for macOS 13–27.
/// Starting with macOS 14.4+, `launchctl kickstart -kp system/com.apple.audio.coreaudiod` fails
/// with exit 150 ("Operation not permitted while System Integrity Protection is engaged").
/// Terminating `coreaudiod` via `killall -9` (with fallback `kill -9 $OLD_PID`) is permitted
/// under SIP and triggers immediate `launchd` respawn with refreshed `/Library/Audio/Plug-Ins/HAL/`.
const RELOAD_COREAUDIOD_FN: &str = r#"
reload_coreaudiod() {
    OLD_PID="$(/usr/bin/pgrep -x coreaudiod 2>/dev/null | /usr/bin/head -n1 || true)"
    if [ -z "$OLD_PID" ]; then
        return 0
    fi
    if ! /usr/bin/killall -9 coreaudiod 2>/dev/null; then
        /bin/kill -9 "$OLD_PID" 2>/dev/null || true
    fi
    I=0
    while [ "$I" -lt 20 ]; do
        CUR_PID="$(/usr/bin/pgrep -x coreaudiod 2>/dev/null | /usr/bin/head -n1 || true)"
        if [ "$CUR_PID" != "$OLD_PID" ]; then
            return 0
        fi
        /bin/sleep 0.1
        I=$((I + 1))
    done
    echo "coreaudiod (pid $OLD_PID) did not exit within 2s" >&2
    return 1
}
"#;

fn parse_backup_preserved_marker(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        line.trim()
            .strip_prefix(BACKUP_PRESERVED_PREFIX)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InstalledMatch {
    Absent,
    MatchesExpected,
    Different,
    CheckFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallAction {
    WriteAndReload,
    WriteOnly,
    ReloadOnlyPreserveBackup,
    NoopAlreadyInstalled,
}

fn decide_install_action(
    installed: &InstalledMatch,
    restart_coreaudiod: bool,
) -> std::result::Result<InstallAction, String> {
    match (installed, restart_coreaudiod) {
        (InstalledMatch::CheckFailed(reason), _) => Err(reason.clone()),
        (InstalledMatch::MatchesExpected, true) => Ok(InstallAction::ReloadOnlyPreserveBackup),
        (InstalledMatch::MatchesExpected, false) => Ok(InstallAction::NoopAlreadyInstalled),
        (InstalledMatch::Absent | InstalledMatch::Different, true) => {
            Ok(InstallAction::WriteAndReload)
        }
        (InstalledMatch::Absent | InstalledMatch::Different, false) => Ok(InstallAction::WriteOnly),
    }
}

/// Three-way inspection of `/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver` BEFORE deciding
/// whether to mutate disk/backup. Distinguishes confirmed absence, confirmed match, confirmed
/// different version, and inspection failures (stopping instead of risking backup overwrite).
fn inspect_installed_driver(expected_ver: &str, expected_cert_sha256: &str) -> InstalledMatch {
    let installed = Path::new(INSTALLED_DRIVER_PATH);
    let meta = match std::fs::symlink_metadata(installed) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return InstalledMatch::Absent,
        Err(e) => {
            return InstalledMatch::CheckFailed(format!(
                "unable to inspect existing {INSTALLED_DRIVER_PATH}: {e}"
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        // Privileged script will explicitly reject symlinks / non-directories without overwriting.
        return InstalledMatch::Different;
    }
    let Some(bid) = plist_string(installed, "CFBundleIdentifier") else {
        return InstalledMatch::CheckFailed(format!(
            "unable to read CFBundleIdentifier from existing {INSTALLED_DRIVER_PATH}"
        ));
    };
    if bid != DRIVER_BUNDLE_ID {
        return InstalledMatch::Different;
    }
    let Some(ver) = plist_string(installed, "CFBundleShortVersionString") else {
        return InstalledMatch::CheckFailed(format!(
            "unable to read CFBundleShortVersionString from existing {INSTALLED_DRIVER_PATH}"
        ));
    };
    if ver != expected_ver {
        return InstalledMatch::Different;
    }
    if !verify_bundle_signature(installed) {
        return InstalledMatch::CheckFailed(format!(
            "existing {INSTALLED_DRIVER_PATH} v{ver} failed codesign verification; refusing to overwrite rollback backup"
        ));
    }
    match leaf_cert_sha256(installed) {
        Some(fp) if fp == expected_cert_sha256 => InstalledMatch::MatchesExpected,
        Some(_) => InstalledMatch::Different,
        None => InstalledMatch::CheckFailed(format!(
            "unable to extract leaf signing certificate from existing {INSTALLED_DRIVER_PATH} v{ver}; refusing to overwrite rollback backup"
        )),
    }
}

/// Installs or upgrades `/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver` from the verified
/// bundled payload inside `Airhand.app/Contents/PlugIns/` under an atomic maintenance reservation
/// (`DriverMaintenanceGuard`).
///
/// Transaction semantics:
/// - Idempotent on retry: distinguishes confirmed match, confirmed different version, and check
///   errors (`InstalledMatch`). When `$TARGET` already holds the verified target version + cert,
///   skips disk mutation and backup overwrite and only reloads `coreaudiod`, preserving backup A.
/// - Validates `$TARGET`, every backup parent component (`stat` owner BEFORE mutating mode/owner),
///   same-volume device ID (`stat -f '%d'`), and existing backup bundle ID BEFORE touching `$TARGET`.
/// - Verifies strict `codesign` + exact leaf cert SHA-256 on the root-owned staging copy.
/// - All permission/ownership operations run BEFORE publishing so ZERO unprotected post-publish
///   operations can exit via `set -e` without entering rollback.
/// - Reports preserved backup path via elevated stdout (`AIRHAND_BACKUP_PRESERVED=...`) so the
///   unprivileged app never relies on `Path::exists()` inside the `0700` backup directory.
pub(crate) fn install(restart_coreaudiod: bool) -> Result<MacMicDriverStatus> {
    let maint = super::try_begin_driver_maintenance()?;
    let (src_driver, expected_ver, expected_cert_sha256) =
        validate_bundled_driver().map_err(|e| anyhow::anyhow!(e))?;
    let src_str = src_driver
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 driver bundle path"))?;

    let installed_state = inspect_installed_driver(&expected_ver, &expected_cert_sha256);
    let action = decide_install_action(&installed_state, restart_coreaudiod)
        .map_err(|e| anyhow::anyhow!(e))?;
    if action == InstallAction::NoopAlreadyInstalled {
        drop(maint);
        return Ok(status());
    }

    let preserved_backup = if action == InstallAction::ReloadOnlyPreserveBackup {
        let reload_only_script = format!(
            r#"
set -eu
{RELOAD_COREAUDIOD_FN}
BACKUP_DRV="/Library/Application Support/Airhand/HALBackup/AirhandAudio.driver"
if [ -d "$BACKUP_DRV" ] && [ ! -L "$BACKUP_DRV" ]; then
    echo "AIRHAND_BACKUP_PRESERVED=$BACKUP_DRV"
fi
reload_coreaudiod
"#
        );
        let out = run_elevated_script(&reload_only_script, &[])?;
        parse_backup_preserved_marker(&out)
    } else {
        let script = format!(
            r#"
set -eu
{RELOAD_COREAUDIOD_FN}
SRC="$1"
EXPECTED_BID="$2"
EXPECTED_VER="$3"
EXPECTED_SHA256="$4"
DO_RESTART="$5"
HAL_DIR="/Library/Audio/Plug-Ins/HAL"
TARGET="$HAL_DIR/AirhandAudio.driver"
APP_SUPPORT="/Library/Application Support"
AIRHAND_SUPPORT="$APP_SUPPORT/Airhand"
BACKUP_DIR="$AIRHAND_SUPPORT/HALBackup"
BACKUP_DRV="$BACKUP_DIR/AirhandAudio.driver"

/bin/mkdir -p "$HAL_DIR"

# Reject symlinks, non-directories, or foreign bundles already occupying $TARGET.
if [ -L "$TARGET" ]; then
    echo "refusing to overwrite symlink at $TARGET" >&2
    exit 1
fi
HAD_PREV=0
EXISTING_VER=""
if [ -e "$TARGET" ]; then
    if [ ! -d "$TARGET" ]; then
        echo "refusing to overwrite non-directory at $TARGET" >&2
        exit 1
    fi
    EXISTING_BID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$TARGET/Contents/Info.plist" 2>/dev/null || true)"
    if [ "$EXISTING_BID" != "$EXPECTED_BID" ]; then
        echo "refusing to overwrite foreign bundle at $TARGET ($EXISTING_BID)" >&2
        exit 1
    fi
    EXISTING_VER="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$TARGET/Contents/Info.plist" 2>/dev/null || true)"
    if [ -z "$EXISTING_VER" ]; then
        echo "unable to determine version of existing $TARGET" >&2
        exit 1
    fi
    HAD_PREV=1
fi

# Root-side defense-in-depth idempotency check BEFORE touching $TARGET or $BACKUP_DRV:
# never overwrite a known-good backup with an already-installed identical target version.
if [ "$HAD_PREV" = "1" ] && [ "$EXISTING_VER" = "$EXPECTED_VER" ]; then
    CHK_DIR="$(/usr/bin/mktemp -d "$HAL_DIR/.airhand-chk-XXXXXX")"
    /bin/chmod 700 "$CHK_DIR"
    EXISTING_SHA=""
    if /usr/bin/codesign --verify --strict --verbose=2 "$TARGET" >/dev/null 2>&1 && \
       /usr/bin/codesign -dv "--extract-certificates=$CHK_DIR/cert" "$TARGET" >/dev/null 2>&1 && \
       [ -f "$CHK_DIR/cert0" ]; then
        EXISTING_SHA="$(/usr/bin/openssl x509 -inform DER -in "$CHK_DIR/cert0" -noout -fingerprint -sha256 | /usr/bin/sed 's/^.*=//;s/://g' | /usr/bin/tr 'a-f' 'A-F')"
    fi
    /bin/rm -rf "$CHK_DIR"
    if [ "$EXISTING_SHA" = "$EXPECTED_SHA256" ]; then
        if [ -d "$BACKUP_DRV" ] && [ ! -L "$BACKUP_DRV" ]; then
            echo "AIRHAND_BACKUP_PRESERVED=$BACKUP_DRV"
        fi
        if [ "$DO_RESTART" = "1" ]; then
            reload_coreaudiod
        fi
        exit 0
    fi
fi

# Validate backup hierarchy, ownership, same-volume device ID, and existing backup bundle ID
# BEFORE changing any permissions or mutating $TARGET.
if [ "$HAD_PREV" = "1" ]; then
    # Shared system directory: verify non-symlink directory owned by uid 0 (do NOT chmod/chown).
    if [ -L "$APP_SUPPORT" ] || [ ! -d "$APP_SUPPORT" ]; then
        echo "invalid system directory: $APP_SUPPORT" >&2
        exit 1
    fi
    APP_SUP_UID="$(/usr/bin/stat -f '%u' "$APP_SUPPORT")"
    if [ "$APP_SUP_UID" != "0" ]; then
        echo "unexpected owner on $APP_SUPPORT (uid=$APP_SUP_UID)" >&2
        exit 1
    fi

    # Own parent directory: verify ownership BEFORE touching if it already exists.
    if [ -L "$AIRHAND_SUPPORT" ]; then
        echo "refusing symlink at $AIRHAND_SUPPORT" >&2
        exit 1
    fi
    if [ -e "$AIRHAND_SUPPORT" ]; then
        if [ ! -d "$AIRHAND_SUPPORT" ]; then
            echo "refusing non-directory at $AIRHAND_SUPPORT" >&2
            exit 1
        fi
        AIRHAND_UID="$(/usr/bin/stat -f '%u' "$AIRHAND_SUPPORT")"
        if [ "$AIRHAND_UID" != "0" ]; then
            echo "refusing untrusted owner on $AIRHAND_SUPPORT (uid=$AIRHAND_UID)" >&2
            exit 1
        fi
    else
        /bin/mkdir "$AIRHAND_SUPPORT"
        /usr/sbin/chown root:wheel "$AIRHAND_SUPPORT"
        /bin/chmod 755 "$AIRHAND_SUPPORT"
    fi

    # Backup directory: verify root:wheel ownership BEFORE touching if it already exists.
    if [ -L "$BACKUP_DIR" ]; then
        echo "refusing symlink at $BACKUP_DIR" >&2
        exit 1
    fi
    if [ -e "$BACKUP_DIR" ]; then
        if [ ! -d "$BACKUP_DIR" ]; then
            echo "refusing non-directory at $BACKUP_DIR" >&2
            exit 1
        fi
        OWNER_UG="$(/usr/bin/stat -f '%u:%g' "$BACKUP_DIR")"
        if [ "$OWNER_UG" != "0:0" ]; then
            echo "refusing untrusted owner on $BACKUP_DIR ($OWNER_UG)" >&2
            exit 1
        fi
        /bin/chmod 700 "$BACKUP_DIR"
    else
        /bin/mkdir "$BACKUP_DIR"
        /usr/sbin/chown root:wheel "$BACKUP_DIR"
        /bin/chmod 700 "$BACKUP_DIR"
    fi

    # Confirm HAL_DIR and BACKUP_DIR reside on the exact same APFS/filesystem volume.
    HAL_DEV="$(/usr/bin/stat -f '%d' "$HAL_DIR")"
    BACKUP_DEV="$(/usr/bin/stat -f '%d' "$BACKUP_DIR")"
    if [ "$HAL_DEV" != "$BACKUP_DEV" ]; then
        echo "backup directory $BACKUP_DIR is on a different volume ($BACKUP_DEV != $HAL_DEV)" >&2
        exit 1
    fi

    # Verify any existing backup target is a real directory owned by AirhandAudio.driver.
    if [ -L "$BACKUP_DRV" ]; then
        echo "refusing symlink at backup target $BACKUP_DRV" >&2
        exit 1
    fi
    if [ -e "$BACKUP_DRV" ]; then
        if [ ! -d "$BACKUP_DRV" ]; then
            echo "refusing non-directory at backup target $BACKUP_DRV" >&2
            exit 1
        fi
        EXISTING_BACKUP_BID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$BACKUP_DRV/Contents/Info.plist" 2>/dev/null || true)"
        if [ "$EXISTING_BACKUP_BID" != "$EXPECTED_BID" ]; then
            echo "refusing to overwrite unverified foreign backup at $BACKUP_DRV ($EXISTING_BACKUP_BID)" >&2
            exit 1
        fi
    fi

    # Probe writability inside $BACKUP_DIR before mutating $TARGET.
    PROBE_FILE="$BACKUP_DIR/.probe-$(/usr/bin/uuidgen)"
    : > "$PROBE_FILE"
    /bin/rm -f "$PROBE_FILE"
fi

STAGE="$(/usr/bin/mktemp -d "$HAL_DIR/.airhand-stage-XXXXXX")"
cleanup() {{
    if [ -n "$STAGE" ] && [ -d "$STAGE" ]; then
        /bin/rm -rf "$STAGE" || true
    fi
}}
trap cleanup EXIT

/bin/chmod 700 "$STAGE"
/usr/sbin/chown root:wheel "$STAGE"
STAGED_DRV="$STAGE/AirhandAudio.driver"
/usr/bin/ditto --noextattr "$SRC" "$STAGED_DRV"
/usr/sbin/chown -R root:wheel "$STAGED_DRV"
/bin/chmod -R go-w "$STAGED_DRV"

# Reject symlinks inside the staged driver bundle.
if /usr/bin/find "$STAGED_DRV" -type l | /usr/bin/grep -q .; then
    echo "rejected symlink inside AirhandAudio.driver" >&2
    exit 1
fi

# Verify bundle ID, version, strict signature, and exact leaf cert SHA-256 on the root-owned copy.
BID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$STAGED_DRV/Contents/Info.plist")"
VER="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$STAGED_DRV/Contents/Info.plist")"
if [ "$BID" != "$EXPECTED_BID" ] || [ "$VER" != "$EXPECTED_VER" ]; then
    echo "driver metadata mismatch: $BID $VER" >&2
    exit 1
fi
if ! CS_OUT="$(/usr/bin/codesign --verify --strict --verbose=2 "$STAGED_DRV" 2>&1)"; then
    echo "staged driver codesign verification failed: $CS_OUT" >&2
    exit 1
fi

CERT_DIR="$STAGE/certs"
/bin/mkdir -p "$CERT_DIR"
/bin/chmod 700 "$CERT_DIR"
/usr/bin/codesign -dv "--extract-certificates=$CERT_DIR/cert" "$STAGED_DRV" 2>/dev/null
if [ ! -f "$CERT_DIR/cert0" ]; then
    echo "staged driver has no leaf signing certificate" >&2
    exit 1
fi
STAGED_SHA256="$(/usr/bin/openssl x509 -inform DER -in "$CERT_DIR/cert0" -noout -fingerprint -sha256 | /usr/bin/sed 's/^.*=//;s/://g' | /usr/bin/tr 'a-f' 'A-F')"
if [ "$STAGED_SHA256" != "$EXPECTED_SHA256" ]; then
    echo "staged driver leaf certificate SHA-256 mismatch" >&2
    exit 1
fi

atomic_swap() {{
    /usr/bin/osascript -l JavaScript -e '
ObjC.import("Foundation");
function run(argv) {{
  var fm = $.NSFileManager.defaultManager;
  var dst = $.NSURL.fileURLWithPath(argv[0]);
  var src = $.NSURL.fileURLWithPath(argv[1]);
  var backupName = argv[2];
  var opts = $.NSFileManagerItemReplacementWithoutDeletingBackupItem |
             $.NSFileManagerItemReplacementUsingNewMetadataOnly;
  var err = Ref();
  var ok = fm.replaceItemAtURLWithItemAtURLBackupItemNameOptionsResultingItemURLError(
    dst, src, backupName, opts, null, err
  );
  if (!ok) {{ throw new Error(ObjC.unwrap(err[0].localizedDescription)); }}
}}
' "$1" "$2" "$3"
}}

# All ownership/mode mutations on $STAGED_DRV are complete BEFORE publishing below.
# From atomic_swap onwards, every fallible step is guarded by explicit rollback.
# Separate THIS transaction's rollback source ($TX_ROLLBACK_SRC) from the long-term
# historical backup ($HISTORICAL_BACKUP) so a failed same-version cert-repair rolls back to
# the exact pre-transaction bundle (B) without consuming or disturbing historical backup (A).
TX_ROLLBACK_SRC=""
DISCARD_AFTER_RELOAD=""
HISTORICAL_BACKUP=""
if [ "$HAD_PREV" = "1" ]; then
    TX_ID="$(/usr/bin/uuidgen)"
    SWAP_BACKUP_NAME=".airhand-swap-$TX_ID"
    SWAP_BACKUP_PATH="$HAL_DIR/$SWAP_BACKUP_NAME"
    atomic_swap "$TARGET" "$STAGED_DRV" "$SWAP_BACKUP_NAME"

    # Migrate displaced prior bundle into $BACKUP_DIR WITHOUT deleting any existing $BACKUP_DRV
    # until the new backup has committed. Roll back $TARGET on any migration failure.
    # For same-version repair while a historical $BACKUP_DRV already exists, keep the displaced
    # pre-transaction bundle ($SWAP_BACKUP_PATH) as $TX_ROLLBACK_SRC until reload completes,
    # leaving historical $BACKUP_DRV untouched.
    INCOMING_BACKUP="$BACKUP_DIR/.incoming-$TX_ID"
    MIGRATED=0
    if [ "$EXISTING_VER" = "$EXPECTED_VER" ] && [ -d "$BACKUP_DRV" ]; then
        TX_ROLLBACK_SRC="$SWAP_BACKUP_PATH"
        DISCARD_AFTER_RELOAD="$SWAP_BACKUP_PATH"
        HISTORICAL_BACKUP="$BACKUP_DRV"
        MIGRATED=1
    elif /bin/mv "$SWAP_BACKUP_PATH" "$INCOMING_BACKUP"; then
        if [ -d "$BACKUP_DRV" ]; then
            OLD_BACKUP_NAME=".old-backup-$TX_ID"
            if atomic_swap "$BACKUP_DRV" "$INCOMING_BACKUP" "$OLD_BACKUP_NAME"; then
                /bin/rm -rf "$BACKUP_DIR/$OLD_BACKUP_NAME" || true
                TX_ROLLBACK_SRC="$BACKUP_DRV"
                HISTORICAL_BACKUP="$BACKUP_DRV"
                MIGRATED=1
            fi
        else
            if /bin/mv "$INCOMING_BACKUP" "$BACKUP_DRV"; then
                TX_ROLLBACK_SRC="$BACKUP_DRV"
                HISTORICAL_BACKUP="$BACKUP_DRV"
                MIGRATED=1
            fi
        fi
    fi
    if [ "$MIGRATED" != "1" ]; then
        ROLLBACK_SRC=""
        if [ -d "$INCOMING_BACKUP" ]; then
            ROLLBACK_SRC="$INCOMING_BACKUP"
        elif [ -d "$SWAP_BACKUP_PATH" ]; then
            ROLLBACK_SRC="$SWAP_BACKUP_PATH"
        fi
        if [ -n "$ROLLBACK_SRC" ]; then
            RB_NAME=".airhand-failed-new-$TX_ID"
            if atomic_swap "$TARGET" "$ROLLBACK_SRC" "$RB_NAME"; then
                /bin/rm -rf "$HAL_DIR/$RB_NAME" || true
                echo "backup commit failed; atomically restored previous AirhandAudio.driver" >&2
            else
                echo "backup commit AND rollback failed; previous driver preserved at $ROLLBACK_SRC" >&2
            fi
        else
            echo "backup commit failed and displaced backup was unavailable" >&2
        fi
        exit 1
    fi
else
    /bin/mv "$STAGED_DRV" "$TARGET"
fi

if [ "$DO_RESTART" = "1" ]; then
    if ! reload_coreaudiod; then
        if [ "$HAD_PREV" = "1" ] && [ -n "$TX_ROLLBACK_SRC" ] && [ -d "$TX_ROLLBACK_SRC" ]; then
            ROLLBACK_NAME=".airhand-failed-new-$(/usr/bin/uuidgen)"
            if atomic_swap "$TARGET" "$TX_ROLLBACK_SRC" "$ROLLBACK_NAME"; then
                /bin/rm -rf "$HAL_DIR/$ROLLBACK_NAME" || true
                echo "coreaudiod reload failed; atomically restored previous AirhandAudio.driver" >&2
            else
                echo "coreaudiod reload AND atomic rollback failed; previous driver preserved at $TX_ROLLBACK_SRC" >&2
            fi
        elif [ "$HAD_PREV" = "0" ] && [ -d "$TARGET" ]; then
            /bin/rm -rf "$TARGET" || true
            echo "coreaudiod reload failed; reverted fresh AirhandAudio.driver install" >&2
        fi
        exit 1
    fi
fi

if [ -n "$DISCARD_AFTER_RELOAD" ] && [ -d "$DISCARD_AFTER_RELOAD" ]; then
    /bin/rm -rf "$DISCARD_AFTER_RELOAD" || true
fi

if [ -n "$HISTORICAL_BACKUP" ] && [ -d "$HISTORICAL_BACKUP" ]; then
    echo "AIRHAND_BACKUP_PRESERVED=$HISTORICAL_BACKUP"
fi
"#
        );
        let restart_arg = if restart_coreaudiod { "1" } else { "0" };
        let out = run_elevated_script(
            &script,
            &[
                src_str,
                DRIVER_BUNDLE_ID,
                &expected_ver,
                &expected_cert_sha256,
                restart_arg,
            ],
        )?;
        parse_backup_preserved_marker(&out)
    };

    super::native::invalidate_hal_cache();

    if restart_coreaudiod {
        let mut loaded = false;
        let mut last_state = HalLoadState::QueryFailed(0);
        for _ in 0..35 {
            last_state = super::native::hal_load_state();
            if matches!(&last_state, HalLoadState::Loaded(v) if v == &expected_ver) {
                loaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !loaded {
            let backup_note = match preserved_backup {
                Some(path) => format!("; previous driver backup preserved at {path}"),
                None => String::new(),
            };
            bail!(
                "AirhandAudio.driver v{expected_ver} was installed on disk, but coreaudiod did not load it within 3.5s (last state: {last_state:?}{backup_note})"
            );
        }
    }
    drop(maint);
    Ok(status())
}

/// Reloads `coreaudiod` ONLY — never copies or modifies `/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver`
/// on disk (safe for both post-install and post-uninstall pending reloads).
pub(crate) fn reload() -> Result<MacMicDriverStatus> {
    let maint = super::try_begin_driver_maintenance()?;
    let expected_installed = read_installed_version();

    let script = format!(
        r#"
set -eu
{RELOAD_COREAUDIOD_FN}
BACKUP_DRV="/Library/Application Support/Airhand/HALBackup/AirhandAudio.driver"
if [ -d "$BACKUP_DRV" ] && [ ! -L "$BACKUP_DRV" ]; then
    echo "AIRHAND_BACKUP_PRESERVED=$BACKUP_DRV"
fi
reload_coreaudiod
"#
    );
    let out = run_elevated_script(&script, &[])?;
    let preserved_backup = parse_backup_preserved_marker(&out);
    super::native::invalidate_hal_cache();

    let mut converged = false;
    let mut last_state = HalLoadState::QueryFailed(0);
    for _ in 0..35 {
        last_state = super::native::hal_load_state();
        let matched = match (&expected_installed, &last_state) {
            (None, HalLoadState::Absent) => true,
            (Some(ver), HalLoadState::Loaded(loaded)) if ver == loaded => true,
            _ => false,
        };
        if matched {
            converged = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !converged {
        let backup_note = match preserved_backup {
            Some(path) => format!("; previous driver backup preserved at {path}"),
            None => String::new(),
        };
        bail!(
            "coreaudiod reload did not converge to expected driver state ({expected_installed:?}) within 3.5s (last state: {last_state:?}{backup_note})"
        );
    }
    drop(maint);
    Ok(status())
}

/// Removes `/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver` only after verifying it is a real
/// directory (not a symlink or foreign file/bundle) owned by `app.airhand.audio.driver`.
/// Also safely cleans only the verified `AirhandAudio.driver` backup bundle inside `HALBackup`.
pub(crate) fn uninstall(restart_coreaudiod: bool) -> Result<MacMicDriverStatus> {
    let maint = super::try_begin_driver_maintenance()?;
    let script = format!(
        r#"
set -eu
{RELOAD_COREAUDIOD_FN}
EXPECTED_BID="$1"
DO_RESTART="$2"
TARGET="/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver"
APP_SUPPORT="/Library/Application Support"
AIRHAND_SUPPORT="$APP_SUPPORT/Airhand"
BACKUP_DIR="$AIRHAND_SUPPORT/HALBackup"
BACKUP_DRV="$BACKUP_DIR/AirhandAudio.driver"

if [ -L "$TARGET" ]; then
    echo "refusing to remove symlink at $TARGET" >&2
    exit 1
fi
if [ -e "$TARGET" ]; then
    if [ ! -d "$TARGET" ]; then
        echo "refusing to remove non-directory at $TARGET" >&2
        exit 1
    fi
    BID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$TARGET/Contents/Info.plist" 2>/dev/null || true)"
    if [ "$BID" != "$EXPECTED_BID" ]; then
        echo "refusing to remove unexpected bundle at $TARGET ($BID)" >&2
        exit 1
    fi
    /bin/rm -rf "$TARGET"
fi

# Clean only a verified, non-symlink AirhandAudio.driver backup under root-owned HALBackup.
if [ ! -L "$APP_SUPPORT" ] && [ ! -L "$AIRHAND_SUPPORT" ] && [ ! -L "$BACKUP_DIR" ] && [ -d "$BACKUP_DIR" ]; then
    OWNER_UG="$(/usr/bin/stat -f '%u:%g' "$BACKUP_DIR" 2>/dev/null || true)"
    if [ "$OWNER_UG" = "0:0" ] && [ ! -L "$BACKUP_DRV" ] && [ -d "$BACKUP_DRV" ]; then
        BACKUP_BID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$BACKUP_DRV/Contents/Info.plist" 2>/dev/null || true)"
        if [ "$BACKUP_BID" = "$EXPECTED_BID" ]; then
            /bin/rm -rf "$BACKUP_DRV"
        fi
    fi
    /bin/rmdir "$BACKUP_DIR" 2>/dev/null || true
fi

if [ "$DO_RESTART" = "1" ]; then
    reload_coreaudiod
fi
"#
    );
    let restart_arg = if restart_coreaudiod { "1" } else { "0" };
    let _ = run_elevated_script(&script, &[DRIVER_BUNDLE_ID, restart_arg])?;

    super::native::invalidate_hal_cache();

    if restart_coreaudiod {
        let mut unloaded = false;
        let mut last_state = HalLoadState::QueryFailed(0);
        for _ in 0..35 {
            last_state = super::native::hal_load_state();
            if matches!(last_state, HalLoadState::Absent) {
                unloaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !unloaded {
            bail!(
                "AirhandAudio.driver was removed from disk, but coreaudiod did not confirm unload within 3.5s (last state: {last_state:?})"
            );
        }
    }
    drop(maint);
    Ok(status())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CString, c_char, c_void};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

    // Exact ABI mirror of `AHCoreState` in `AirhandAudioCore.h` for direct production C DST.
    const AH_RING_SLOTS: usize = 4;
    const AH_RING_CAP: usize = 8192;
    const AH_MAX_CLIENTS: usize = 16;
    const AH_OBJ_FEED_DEV: u32 = 2;
    const AH_OBJ_MIC_DEV: u32 = 4;
    const AH_OK: i32 = 0;
    const AH_ERR_UNAUTHORIZED: i32 = 1;
    const AH_ERR_BUSY: i32 = 2;

    #[repr(C)]
    struct AHRingSlot {
        generation: AtomicU64,
        in_flight_readers: AtomicU32,
        write_pos: AtomicU64,
        read_pos: AtomicU64,
        frame_ts: [u64; AH_RING_CAP],
        samples: [f32; AH_RING_CAP],
    }

    #[repr(C)]
    struct AHFeedClient {
        used: AtomicBool,
        client_id: AtomicU32,
        pid: AtomicI32,
        authorized: AtomicBool,
        feed_io_active: bool,
        feed_io_count: u32,
    }

    #[repr(C)]
    struct AHCoreState {
        feed_clients: [AHFeedClient; AH_MAX_CLIENTS],
        active_feed_io_count: u32,
        active_mic_io_count: u32,
        next_gen: u64,
        clock_seq: AtomicU64,
        anchor_host_time: AtomicU64,
        clock_seed: AtomicU64,
        clock_running: AtomicBool,
        active_feed_client_id: AtomicU32,
        active_slot_idx: AtomicU32,
        active_gen: AtomicU64,
        mic_published: AtomicBool,
        total_written_frames: AtomicU64,
        total_dropped_frames: AtomicU64,
        total_stale_resets: AtomicU64,
        slots: [AHRingSlot; AH_RING_SLOTS],
    }

    type AHReadHook = extern "C" fn(*mut c_void);

    unsafe extern "C" {
        fn ah_core_init(core: *mut AHCoreState);
        fn ah_core_can_attach_feed_pid(core: *const AHCoreState, pid: i32) -> bool;
        fn ah_core_add_feed_client(
            core: *mut AHCoreState,
            client_id: u32,
            pid: i32,
            bundle_id: *const c_char,
            allow_unbundled_for_test: bool,
        ) -> i32;
        fn ah_core_remove_feed_client(
            core: *mut AHCoreState,
            client_id: u32,
            device_list_changed: *mut bool,
        );
        fn ah_core_start_feed_io(
            core: *mut AHCoreState,
            client_id: u32,
            now_host_time: u64,
            device_list_changed: *mut bool,
        ) -> i32;
        fn ah_core_stop_feed_io(
            core: *mut AHCoreState,
            client_id: u32,
            device_list_changed: *mut bool,
        );
        fn ah_core_resolve_engine_feed_client(core: *const AHCoreState) -> u32;
        fn ah_core_start_mic_io(core: *mut AHCoreState, now_host_time: u64) -> i32;
        fn ah_core_stop_mic_io(core: *mut AHCoreState);
        fn ah_core_get_device_list(
            core: *const AHCoreState,
            out_ids: *mut u32,
            max_ids: u32,
        ) -> u32;
        fn ah_core_translate_uid(core: *const AHCoreState, uid: *const c_char) -> u32;
        fn ah_core_is_mic_published(core: *const AHCoreState) -> bool;
        fn ah_core_get_zero_timestamp(
            core: *const AHCoreState,
            now_host_time: u64,
            host_ticks_per_frame: f64,
            ring_period_frames: u32,
            out_sample_time: *mut f64,
            out_host_time: *mut u64,
            out_seed: *mut u64,
        ) -> bool;
        fn ah_core_write_mix(
            core: *mut AHCoreState,
            client_id: u32,
            in_samples: *const f32,
            frames: u32,
            now_host_time: u64,
        );
        fn ah_core_read_input(
            core: *mut AHCoreState,
            out_samples: *mut f32,
            frames: u32,
            now_host_time: u64,
            max_stale_host_ticks: u64,
        );
        fn ah_core_read_input_hooked(
            core: *mut AHCoreState,
            out_samples: *mut f32,
            frames: u32,
            now_host_time: u64,
            max_stale_host_ticks: u64,
            on_before_pin: Option<AHReadHook>,
            on_after_copy: Option<AHReadHook>,
            hook_ctx: *mut c_void,
        );
    }

    fn new_core() -> Box<AHCoreState> {
        let mut core: Box<AHCoreState> = unsafe {
            let layout = std::alloc::Layout::new::<AHCoreState>();
            let ptr = std::alloc::alloc_zeroed(layout) as *mut AHCoreState;
            assert!(!ptr.is_null());
            Box::from_raw(ptr)
        };
        unsafe { ah_core_init(&mut *core) };
        core
    }

    struct Rng64(u64);
    impl Rng64 {
        fn new(seed: u64) -> Self {
            Self(seed ^ 0x9E37_79B9_7F4A_7C15)
        }
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn range(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    #[test]
    fn derive_driver_state_distinguishes_disk_loaded_unreadable_and_uninstall() {
        assert_eq!(
            derive_driver_state(Some("1.0.1"), None, &HalLoadState::Absent).0,
            "missing"
        );
        assert_eq!(
            derive_driver_state(Some("1.0.1"), Some("1.0.1"), &HalLoadState::Absent).0,
            "pending_restart"
        );
        assert_eq!(
            derive_driver_state(
                Some("1.0.1"),
                Some("1.0.1"),
                &HalLoadState::Loaded("1.0.1".into())
            )
            .0,
            "ready"
        );
        assert_eq!(
            derive_driver_state(
                Some("1.1.0"),
                Some("1.0.1"),
                &HalLoadState::Loaded("1.0.1".into())
            )
            .0,
            "outdated"
        );
        assert_eq!(
            derive_driver_state(
                Some("1.1.0"),
                Some("1.1.0"),
                &HalLoadState::Loaded("1.0.1".into())
            )
            .0,
            "pending_restart"
        );
        // Newer installed driver (1.0.2) with older bundled driver (1.0.1) must stay "ready" (no downgrade).
        assert_eq!(
            derive_driver_state(
                Some("1.0.1"),
                Some("1.0.2"),
                &HalLoadState::Loaded("1.0.2".into())
            )
            .0,
            "ready"
        );
        // Legacy incompatible v1.0.0 on disk MUST ALWAYS report "outdated" — even when bundled_ver
        // is None (dev/unbundled binary) or Loaded("1.0.0") matches disk!
        for bundled in [None, Some("1.0.0"), Some("1.0.1")] {
            let (st, reason) = derive_driver_state(
                bundled,
                Some("1.0.0"),
                &HalLoadState::Loaded("1.0.0".into()),
            );
            assert_eq!(st, "outdated", "bundled={bundled:?} must mark 1.0.0 outdated");
            assert!(
                reason.as_deref().is_some_and(|r| r.contains("1.0.1")),
                "expected 1.0.1 requirement in reason, got {reason:?}"
            );
        }
        // Upgraded 1.0.1 on disk while coreaudiod still runs legacy 1.0.0 -> pending_restart.
        assert_eq!(
            derive_driver_state(
                Some("1.0.1"),
                Some("1.0.1"),
                &HalLoadState::Loaded("1.0.0".into())
            )
            .0,
            "pending_restart"
        );
        assert!(!is_hal_version_compatible("0.9.9"));
        assert!(!is_hal_version_compatible("1.0.0"));
        assert!(!is_hal_version_compatible("invalid"));
        assert!(is_hal_version_compatible("1.0.1"));
        assert!(is_hal_version_compatible("1.0.2"));
        assert!(is_hal_version_compatible("1.1.0-rc1"));
        // Uninstalled from disk while still loaded in coreaudiod -> pending_restart (reload only).
        assert_eq!(
            derive_driver_state(Some("1.0.1"), None, &HalLoadState::Loaded("1.0.1".into())).0,
            "pending_restart"
        );
        // Unreadable version property surfaces explicit diagnostic reason with OSStatus.
        let (st, reason) =
            derive_driver_state(Some("1.0.1"), Some("1.0.1"), &HalLoadState::Unreadable(-50));
        assert_eq!(st, "pending_restart");
        assert!(reason.as_deref().is_some_and(|r| r.contains("-50")));
        // CoreAudio query error during restart NEVER misreports missing/ready.
        let (st_q, reason_q) =
            derive_driver_state(Some("1.0.1"), None, &HalLoadState::QueryFailed(-10851));
        assert_eq!(st_q, "pending_restart");
        assert!(reason_q.as_deref().is_some_and(|r| r.contains("-10851")));
    }

    /// Regression test (Codex v0.4.20 R2 P1 #1):
    /// 1) 480 stale frames at t=6.0s followed by 480 fresh frames at t=6.4s (non-64-aligned)
    ///    read at t=6.42s MUST skip ALL 480 stale frames with ZERO 32-frame stale leak.
    /// 2) Unaligned wraparound across the 8192-frame ring boundary preserves exact per-frame
    ///    expiry and sample ordering.
    /// 3) Real concurrent reader & writer threads exchanging 480-frame unaligned chunks maintain
    ///    exact monotonic sequence integrity without data races.
    #[test]
    fn unaligned_480_plus_480_stale_expiry_wraparound_and_concurrency() {
        let auth_bid = CString::new("app.airhand.client").unwrap();
        let stale_limit = 250_000_000u64;

        // Part 1: 480 stale + 480 fresh (exact scenario from Codex R2 P1 #1).
        {
            let mut core = new_core();
            let mut changed = false;
            unsafe {
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 10, 1001, auth_bid.as_ptr(), false),
                    AH_OK
                );
                assert_eq!(
                    ah_core_start_feed_io(&mut *core, 10, 1_000_000, &mut changed),
                    AH_OK
                );
                let stale = [0.25f32; 480];
                ah_core_write_mix(&mut *core, 10, stale.as_ptr(), 480, 6_000_000_000);
                let fresh: Vec<f32> = (0..480).map(|i| 0.5 + (i as f32) * 0.0005).collect();
                ah_core_write_mix(&mut *core, 10, fresh.as_ptr(), 480, 6_400_000_000);

                let mut out = [0.0f32; 480];
                ah_core_read_input(&mut *core, out.as_mut_ptr(), 480, 6_420_000_000, stale_limit);
                assert_eq!(
                    out.as_slice(),
                    fresh.as_slice(),
                    "480+480 unaligned write leaked stale tail frames!"
                );
            }
        }

        // Part 2: Unaligned wraparound across AH_RING_CAP (8192).
        {
            let mut core = new_core();
            let mut changed = false;
            unsafe {
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 10, 1001, auth_bid.as_ptr(), false),
                    AH_OK
                );
                assert_eq!(
                    ah_core_start_feed_io(&mut *core, 10, 1_000_000, &mut changed),
                    AH_OK
                );
                // Advance cursor to 7900 (292 frames before wrap boundary 8192) via unaligned writes/reads.
                let mut t = 1_000_000u64;
                let pad = [0.1f32; 395];
                let mut scratch = [0.0f32; 395];
                for _ in 0..20 {
                    t += 5_000_000;
                    ah_core_write_mix(&mut *core, 10, pad.as_ptr(), 395, t);
                    ah_core_read_input(&mut *core, scratch.as_mut_ptr(), 395, t + 1_000_000, stale_limit);
                }
                // Write 480 stale frames straddling the 8192 boundary (7900..8380), then 480 fresh frames.
                let stale = [-0.75f32; 480];
                ah_core_write_mix(&mut *core, 10, stale.as_ptr(), 480, t + 10_000_000);
                let fresh: Vec<f32> = (0..480).map(|i| 0.3 + (i as f32) * 0.001).collect();
                ah_core_write_mix(&mut *core, 10, fresh.as_ptr(), 480, t + 410_000_000);

                let mut out = [0.0f32; 480];
                ah_core_read_input(&mut *core, out.as_mut_ptr(), 480, t + 430_000_000, stale_limit);
                assert_eq!(
                    out.as_slice(),
                    fresh.as_slice(),
                    "unaligned wraparound across 8192 leaked stale frames or misordered samples"
                );
            }
        }

        // Part 3: Concurrent unaligned 480-frame writer + 480-frame reader threads.
        // Uses max_stale_host_ticks = 0 (expiration is deterministically verified in Parts 1 & 2)
        // and a strictly bounded post-write drain so regressions into all-silence fail immediately
        // instead of hanging CI.
        {
            use std::sync::Arc;
            let mut core = new_core();
            let mut changed = false;
            unsafe {
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 10, 1001, auth_bid.as_ptr(), false),
                    AH_OK
                );
                assert_eq!(
                    ah_core_start_feed_io(&mut *core, 10, 1_000_000, &mut changed),
                    AH_OK
                );
            }
            let core_ptr = Box::into_raw(core) as usize;
            let done = Arc::new(AtomicBool::new(false));
            let done_r = Arc::clone(&done);
            let reader = std::thread::spawn(move || {
                let c = core_ptr as *mut AHCoreState;
                let mut out = [0.0f32; 480];
                let mut non_zero_seen = 0usize;
                let mut last_val = 0.0f32;
                let mut drain_iters = 0usize;
                loop {
                    let finished = done_r.load(Ordering::Acquire);
                    unsafe {
                        ah_core_read_input(c, out.as_mut_ptr(), 480, 2_000_000, 0);
                    }
                    let mut batch_non_zero = 0usize;
                    for &s in &out {
                        if s != 0.0 {
                            assert!(
                                s >= last_val,
                                "concurrent 480-frame stream went backwards: {s} < {last_val}"
                            );
                            last_val = s;
                            non_zero_seen += 1;
                            batch_non_zero += 1;
                        }
                    }
                    if finished {
                        drain_iters += 1;
                        // 32 * 480 = 15360 > AH_RING_CAP (8192): bounded complete ring drain.
                        if batch_non_zero == 0 || drain_iters >= 32 {
                            break;
                        }
                    } else if batch_non_zero == 0 {
                        std::thread::yield_now();
                    }
                }
                non_zero_seen
            });

            let c = core_ptr as *mut AHCoreState;
            let mut seq = 1u32;
            let mut buf = [0.0f32; 480];
            for step in 0..120u64 {
                for s in &mut buf {
                    *s = seq as f32;
                    seq += 1;
                }
                unsafe {
                    ah_core_write_mix(c, 10, buf.as_ptr(), 480, 2_000_000 + step * 100_000);
                }
                if step % 10 == 0 {
                    std::thread::yield_now();
                }
            }
            done.store(true, Ordering::Release);
            let seen = reader.join().expect("reader thread panicked");
            assert!(seen > 0, "concurrent reader observed no non-zero samples");
            // Reclaim heap allocation cleanly after reader thread exits.
            let _reclaimed = unsafe { Box::from_raw(core_ptr as *mut AHCoreState) };
        }
    }

    /// Regression test (Codex v0.4.20 R3 P1 #2 + P2 #4):
    /// 1) Retrying install after a post-swap reload timeout (disk already holds target version B)
    ///    chooses `ReloadOnlyPreserveBackup` instead of rewriting disk and clobbering backup A.
    /// 2) Unprivileged code parses the elevated stdout marker `AIRHAND_BACKUP_PRESERVED=...`
    ///    without probing the `root:wheel 0700` backup directory via `Path::exists()`.
    #[test]
    fn idempotent_retry_preserves_backup_and_parses_elevated_stdout_marker() {
        assert_eq!(
            decide_install_action(&InstalledMatch::Absent, true).unwrap(),
            InstallAction::WriteAndReload
        );
        assert_eq!(
            decide_install_action(&InstalledMatch::Different, false).unwrap(),
            InstallAction::WriteOnly
        );
        assert_eq!(
            decide_install_action(&InstalledMatch::MatchesExpected, true).unwrap(),
            InstallAction::ReloadOnlyPreserveBackup
        );
        assert_eq!(
            decide_install_action(&InstalledMatch::MatchesExpected, false).unwrap(),
            InstallAction::NoopAlreadyInstalled
        );
        // Inspection errors MUST stop instead of risking overwriting a known-good backup.
        assert!(
            decide_install_action(&InstalledMatch::CheckFailed("io error".into()), true).is_err()
        );
        assert!(
            decide_install_action(&InstalledMatch::CheckFailed("io error".into()), false).is_err()
        );

        let sample_stdout =
            "info line\nAIRHAND_BACKUP_PRESERVED=/Library/Application Support/Airhand/HALBackup/AirhandAudio.driver\n";
        assert_eq!(
            parse_backup_preserved_marker(sample_stdout).as_deref(),
            Some("/Library/Application Support/Airhand/HALBackup/AirhandAudio.driver")
        );
        assert_eq!(parse_backup_preserved_marker("no marker here\n"), None);

        // Verify the SIP-compatible reload helper passes POSIX `/bin/sh -n` syntax validation
        // and no longer invokes SIP-blocked `launchctl kickstart`.
        assert!(!RELOAD_COREAUDIOD_FN.contains("launchctl kickstart"));
        let status = Command::new("/bin/sh")
            .args(["-n", "-c", RELOAD_COREAUDIOD_FN])
            .status()
            .expect("run /bin/sh -n");
        assert!(status.success(), "RELOAD_COREAUDIOD_FN failed /bin/sh -n");
    }

    /// Regression test (Codex v0.4.20 R2 P1 #5): exercises the REAL production C cryptographic
    /// verifier (`ah_extract_bundle_cert_sha256`, `ah_verify_pid_identity`, and
    /// `ah_verify_superblob_signer`) against a live signed macOS process (`/bin/sleep`):
    /// - Valid PID + matching identifier + matching cert SHA-256 -> ACCEPTED
    /// - Valid PID + matching identifier + DIFFERENT cert SHA-256 -> REJECTED (prevents spoofed same-ID app)
    /// - Valid PID + wrong identifier + matching cert SHA-256 -> REJECTED
    /// - Tampered CodeDirectory byte -> REJECTED (kCMSSignerInvalidSignature)
    /// - Wrong CDHash -> REJECTED
    #[test]
    fn superblob_signer_verification_accepts_matching_and_rejects_wrong_cert_or_tamper() {
        unsafe extern "C" {
            fn ah_extract_bundle_cert_sha256(
                bundle_path: *const c_char,
                out_sha256: *mut u8,
            ) -> bool;
            fn ah_verify_pid_identity(
                pid: libc::pid_t,
                expected_id: *const c_char,
                expected_cert_sha256: *const u8,
            ) -> bool;
            fn ah_verify_superblob_signer(
                blob: *const u8,
                blob_len: usize,
                cdhash: *const u8,
                expected_id: *const c_char,
                expected_cert_sha256: *const u8,
            ) -> bool;
            fn csops(
                pid: libc::pid_t,
                ops: u32,
                useraddr: *mut c_void,
                usersize: usize,
            ) -> i32;
        }

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let child = ChildGuard(
            Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("spawn /bin/sleep"),
        );
        let pid = child.0.id() as libc::pid_t;

        let sleep_path = CString::new("/bin/sleep").unwrap();
        let sleep_id = CString::new("com.apple.sleep").unwrap();
        let other_id = CString::new("app.airhand.client").unwrap();

        let mut cert_sha = [0u8; 32];
        assert!(
            unsafe { ah_extract_bundle_cert_sha256(sleep_path.as_ptr(), cert_sha.as_mut_ptr()) },
            "failed to extract leaf cert SHA-256 from /bin/sleep"
        );
        let mut wrong_cert_sha = cert_sha;
        wrong_cert_sha[0] ^= 0xFF;

        assert!(
            unsafe { ah_verify_pid_identity(pid, sleep_id.as_ptr(), cert_sha.as_ptr()) },
            "matching PID, identifier, and leaf cert SHA-256 must pass"
        );
        assert!(
            !unsafe { ah_verify_pid_identity(pid, sleep_id.as_ptr(), wrong_cert_sha.as_ptr()) },
            "same identifier signed by a DIFFERENT certificate MUST be rejected"
        );
        assert!(
            !unsafe { ah_verify_pid_identity(pid, other_id.as_ptr(), cert_sha.as_ptr()) },
            "mismatched identifier with valid cert MUST be rejected"
        );

        // Fetch live CDHash + SuperBlob and test tamper rejection directly in ah_verify_superblob_signer.
        let mut cdhash = [0u8; 20];
        assert_eq!(
            unsafe { csops(pid, 5, cdhash.as_mut_ptr().cast(), cdhash.len()) },
            0
        );
        let mut blob = vec![0u8; 256 * 1024];
        assert_eq!(
            unsafe { csops(pid, 10, blob.as_mut_ptr().cast(), blob.len()) },
            0
        );
        assert!(unsafe {
            ah_verify_superblob_signer(
                blob.as_ptr(),
                blob.len(),
                cdhash.as_ptr(),
                sleep_id.as_ptr(),
                cert_sha.as_ptr(),
            )
        });
        // Wrong CDHash must fail.
        let mut bad_cdhash = cdhash;
        bad_cdhash[0] ^= 0x01;
        assert!(!unsafe {
            ah_verify_superblob_signer(
                blob.as_ptr(),
                blob.len(),
                bad_cdhash.as_ptr(),
                sleep_id.as_ptr(),
                cert_sha.as_ptr(),
            )
        });
        // Tamper 1 byte inside the CodeDirectory slot AND supply the matching forged CDHash so
        // verification MUST reach CMSDecoderCopySignerStatus and reject via kCMSSignerInvalidSignature.
        unsafe extern "C" {
            fn CC_SHA256(data: *const c_void, len: u32, md: *mut u8) -> *mut u8;
        }
        let count = u32::from_be_bytes(blob[8..12].try_into().unwrap()) as usize;
        let mut tampered = blob.clone();
        let mut forged_cdhash = [0u8; 20];
        let mut flipped = false;
        for i in 0..count {
            let slot_type = u32::from_be_bytes(blob[12 + i * 8..16 + i * 8].try_into().unwrap());
            let off = u32::from_be_bytes(blob[16 + i * 8..20 + i * 8].try_into().unwrap()) as usize;
            if slot_type == 0 {
                let sl = u32::from_be_bytes(blob[off + 4..off + 8].try_into().unwrap()) as usize;
                tampered[off + sl - 1] ^= 0xFF;
                let mut digest = [0u8; 32];
                unsafe {
                    CC_SHA256(
                        tampered[off..off + sl].as_ptr().cast(),
                        sl as u32,
                        digest.as_mut_ptr(),
                    );
                }
                forged_cdhash.copy_from_slice(&digest[..20]);
                flipped = true;
                break;
            }
        }
        assert!(flipped, "CodeDirectory slot not found in SuperBlob");
        assert!(
            !unsafe {
                ah_verify_superblob_signer(
                    tampered.as_ptr(),
                    tampered.len(),
                    forged_cdhash.as_ptr(),
                    sleep_id.as_ptr(),
                    cert_sha.as_ptr(),
                )
            },
            "CMS signature MUST reject a tampered CodeDirectory even with matching forged CDHash"
        );
    }

    #[test]
    fn cert_fingerprint_parser_and_mismatch_rejection() {
        let fp_a = parse_openssl_sha256_fingerprint(
            "sha256 Fingerprint=AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\n",
        )
        .unwrap();
        let fp_b = parse_openssl_sha256_fingerprint(
            "sha256 Fingerprint=11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF:11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF\n",
        )
        .unwrap();
        assert_eq!(
            verify_cert_fingerprint_match(Some(&fp_a), Some(&fp_a)).unwrap(),
            fp_a
        );
        // Same-CN different-key certificates have distinct SHA-256 and MUST be rejected.
        assert!(verify_cert_fingerprint_match(Some(&fp_a), Some(&fp_b)).is_err());
        assert!(verify_cert_fingerprint_match(None, Some(&fp_a)).is_err());
        assert!(verify_cert_fingerprint_match(Some(&fp_a), None).is_err());
    }

    /// Regression test (Codex v0.4.20 R1 P1 #1):
    /// 1) Continuously filling the 8192-frame ring with no reader (`to_write=0` for >250ms) MUST
    ///    NOT refresh timestamps; the first read seconds later must output silence (zero stale replay).
    /// 2) Writing old audio, idling >250ms, then writing a fresh non-zero sequence must skip the
    ///    expired frames and deliver the exact fresh non-zero sequence intact.
    #[test]
    fn full_ring_stale_audio_expires_and_fresh_sequence_arrives_intact() {
        let auth_bid = CString::new("app.airhand.client").unwrap();
        let mut core = new_core();
        let stale_limit = 250_000_000u64; // 250 ms
        let mut changed = false;

        unsafe {
            assert_eq!(
                ah_core_add_feed_client(&mut *core, 10, 1001, auth_bid.as_ptr(), false),
                AH_OK
            );
            assert_eq!(
                ah_core_start_feed_io(&mut *core, 10, 1_000_000, &mut changed),
                AH_OK
            );
        }

        // Phase 1: Fill the entire 8192-frame ring with old speech (0.75) at t = 1..20 ms.
        let old_voice = [0.75f32; 512];
        for i in 0..16u64 {
            unsafe {
                ah_core_write_mix(
                    &mut *core,
                    10,
                    old_voice.as_ptr(),
                    512,
                    1_000_000 + i * 1_000_000,
                );
            }
        }
        // Keep feeding silence into the ALREADY-FULL ring for 5 full seconds (`to_write == 0`).
        let silence = [0.0f32; 512];
        for sec in 1..=50u64 {
            unsafe {
                ah_core_write_mix(
                    &mut *core,
                    10,
                    silence.as_ptr(),
                    512,
                    1_000_000 + sec * 100_000_000,
                );
            }
        }
        // First read after 5 seconds MUST output strict silence, NOT the 5-second-old 0.75 voice!
        let mut out = [-1.0f32; 480];
        unsafe {
            ah_core_read_input(
                &mut *core,
                out.as_mut_ptr(),
                480,
                5_200_000_000,
                stale_limit,
            );
        }
        assert!(
            out.iter().all(|&s| s == 0.0),
            "full-ring dropped writes kept stale audio alive: first sample = {}",
            out[0]
        );

        // Phase 2: Write old samples (0.25) at t = 6.0s, pause 400ms (>250ms), then write a fresh
        // ramp at t = 6.4s (when ring has room); ReadInput must skip expired 0.25 and deliver ramp.
        let old_batch = [0.25f32; 256];
        unsafe {
            ah_core_write_mix(&mut *core, 10, old_batch.as_ptr(), 256, 6_000_000_000);
        }
        let fresh_ramp: Vec<f32> = (0..256).map(|i| 0.5 + (i as f32) * 0.001).collect();
        unsafe {
            ah_core_write_mix(&mut *core, 10, fresh_ramp.as_ptr(), 256, 6_400_000_000);
        }
        let mut out2 = [0.0f32; 256];
        unsafe {
            ah_core_read_input(
                &mut *core,
                out2.as_mut_ptr(),
                256,
                6_420_000_000,
                stale_limit,
            );
        }
        assert_eq!(
            out2.as_slice(),
            fresh_ramp.as_slice(),
            "ReadInput must skip expired old chunks and deliver exact fresh audio ramp"
        );
    }

    /// Regression test (Codex v0.4.20 R1 P1 #2): controlled interleavings switching Session A ->
    /// Session B (a) right BEFORE `in_flight_readers++` and (b) mid-copy right BEFORE delivery
    /// must both zero out `out_samples` (zero cross-session audio bleed).
    #[test]
    fn rapid_generation_cut_before_pin_and_mid_copy_delivers_silence() {
        struct CutCtx {
            core: *mut AHCoreState,
            now: u64,
        }
        extern "C" fn cut_session_a_to_b(ctx: *mut c_void) {
            let c = unsafe { &mut *(ctx as *mut CutCtx) };
            let mut ch1 = false;
            let mut ch2 = false;
            unsafe {
                ah_core_stop_feed_io(c.core, 10, &mut ch1);
                assert!(ch1);
                assert_eq!(ah_core_start_feed_io(c.core, 10, c.now + 1000, &mut ch2), AH_OK);
                assert!(ch2);
            }
        }

        let auth_bid = CString::new("app.airhand.client").unwrap();

        // Case (a): Cut A -> B right BEFORE in_flight_readers registration.
        {
            let mut core = new_core();
            let mut ch = false;
            unsafe {
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 10, 1001, auth_bid.as_ptr(), false),
                    AH_OK
                );
                assert_eq!(
                    ah_core_start_feed_io(&mut *core, 10, 1_000_000, &mut ch),
                    AH_OK
                );
                let session_a = [0.88f32; 256];
                ah_core_write_mix(&mut *core, 10, session_a.as_ptr(), 256, 1_010_000);
            }
            let mut ctx = CutCtx {
                core: &mut *core,
                now: 1_020_000,
            };
            let mut out = [-1.0f32; 256];
            unsafe {
                ah_core_read_input_hooked(
                    &mut *core,
                    out.as_mut_ptr(),
                    256,
                    1_020_000,
                    250_000_000,
                    Some(cut_session_a_to_b),
                    None,
                    (&mut ctx as *mut CutCtx).cast(),
                );
            }
            assert!(
                out.iter().all(|&s| s == 0.0),
                "cut before reader pin leaked Session A audio: {}",
                out[0]
            );
        }

        // Case (b): Cut A -> B mid-copy right AFTER sample copy and BEFORE delivery.
        {
            let mut core = new_core();
            let mut ch = false;
            unsafe {
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 10, 1001, auth_bid.as_ptr(), false),
                    AH_OK
                );
                assert_eq!(
                    ah_core_start_feed_io(&mut *core, 10, 2_000_000, &mut ch),
                    AH_OK
                );
                let session_a = [0.66f32; 256];
                ah_core_write_mix(&mut *core, 10, session_a.as_ptr(), 256, 2_010_000);
            }
            let mut ctx = CutCtx {
                core: &mut *core,
                now: 2_020_000,
            };
            let mut out = [-1.0f32; 256];
            unsafe {
                ah_core_read_input_hooked(
                    &mut *core,
                    out.as_mut_ptr(),
                    256,
                    2_020_000,
                    250_000_000,
                    None,
                    Some(cut_session_a_to_b),
                    (&mut ctx as *mut CutCtx).cast(),
                );
            }
            assert!(
                out.iter().all(|&s| s == 0.0),
                "cut mid-copy leaked Session A audio: {}",
                out[0]
            );
        }
    }

    /// 128-seed deterministic simulation test driving the ACTUAL compiled C11 `AirhandAudioCore.c`
    /// across exclusive writer auth, second-writer rejection, cross-generation slot isolation with
    /// in-flight readers, long-idle stale expiration, shared clock seed invariants, and crash cleanup.
    #[test]
    fn dst_hal_audio_core_128_seeds() {
        let auth_bid = CString::new("app.airhand.client").unwrap();
        let rogue_bid = CString::new("com.rogue.app").unwrap();
        let feed_uid = CString::new("app.airhand.audio.feed").unwrap();
        let mic_uid = CString::new("app.airhand.audio.mic").unwrap();

        let seeds: Vec<u64> = match std::env::var("AIRHAND_HAL_DST_SEED")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
        {
            Some(s) => vec![s],
            None => (1u64..=128).collect(),
        };

        for seed in seeds {
            let mut rng = Rng64::new(seed);
            let mut core = new_core();
            let mut now_ticks: u64 = 1_000_000;
            let ticks_per_frame: f64 = 1_000_000_000.0 / 48_000.0;
            let stale_limit: u64 = 250_000_000; // 250 ms in ns

            unsafe {
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 10, 1001, auth_bid.as_ptr(), false),
                    AH_OK
                );
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 20, 2002, auth_bid.as_ptr(), false),
                    AH_OK
                );
                assert_eq!(
                    ah_core_add_feed_client(&mut *core, 30, 3003, rogue_bid.as_ptr(), false),
                    AH_OK
                );
            }

            let mut expected_owner: u32 = 0;
            let mut expected_feed_count: u32 = 0;
            let mut expected_mic_count: u32 = 0;
            let mut last_clock_seed: u64 = 0;
            let mut active_clock_anchor: Option<u64> = None;
            let mut session_tag: f32 = 1.0;
            let mut trace: Vec<String> = Vec::new();

            for step in 0..300usize {
                now_ticks += 10_000_000;
                let op = rng.range(10);
                let ctx = format!(
                    "seed={seed} step={step} op={op} owner={expected_owner} feed={expected_feed_count} mic={expected_mic_count} trace={:?}",
                    &trace[trace.len().saturating_sub(10)..]
                );

                match op {
                    0 | 1 => {
                        let cid = if rng.range(2) == 0 { 10u32 } else { 20u32 };
                        let mut changed = false;
                        let st = unsafe {
                            ah_core_start_feed_io(&mut *core, cid, now_ticks, &mut changed)
                        };
                        if expected_owner == 0 {
                            assert_eq!(st, AH_OK, "[{ctx}] idle start failed");
                            assert!(changed, "[{ctx}] 0->1 must signal device list change");
                            expected_owner = cid;
                            expected_feed_count = 1;
                            session_tag += 1.0;
                            if active_clock_anchor.is_none() {
                                active_clock_anchor = Some(now_ticks);
                            }
                        } else if expected_owner == cid {
                            assert_eq!(st, AH_OK, "[{ctx}] re-entrant owner start failed");
                            assert!(!changed, "[{ctx}] 1->2 must not duplicate publish notify");
                            expected_feed_count += 1;
                        } else {
                            assert_eq!(st, AH_ERR_BUSY, "[{ctx}] second writer must be rejected");
                            assert!(!changed);
                        }
                        trace.push(format!("start_feed({cid})={st}"));
                    }
                    2 => {
                        let mut changed = false;
                        let st = unsafe {
                            ah_core_start_feed_io(&mut *core, 30, now_ticks, &mut changed)
                        };
                        assert_eq!(st, AH_ERR_UNAUTHORIZED, "[{ctx}] rogue writer must fail");
                        assert!(!changed);
                        let rogue_buf = [999.0f32; 256];
                        unsafe {
                            ah_core_write_mix(&mut *core, 30, rogue_buf.as_ptr(), 256, now_ticks);
                        }
                        trace.push("rogue_blocked".into());
                    }
                    3 => {
                        let cid = if rng.range(3) == 0 {
                            if expected_owner == 10 { 20 } else { 10 }
                        } else {
                            expected_owner
                        };
                        let mut changed = false;
                        unsafe { ah_core_stop_feed_io(&mut *core, cid, &mut changed) };
                        if cid != 0 && cid == expected_owner {
                            expected_feed_count -= 1;
                            if expected_feed_count == 0 {
                                assert!(changed, "[{ctx}] 1->0 must signal unpublish");
                                expected_owner = 0;
                                if expected_mic_count == 0 {
                                    active_clock_anchor = None;
                                }
                            } else {
                                assert!(!changed);
                            }
                        } else {
                            assert!(!changed, "[{ctx}] non-owner stop must not unpublish");
                        }
                        trace.push(format!("stop_feed({cid})"));
                    }
                    4 => {
                        if expected_owner != 0 {
                            let dead = expected_owner;
                            let mut changed = false;
                            unsafe { ah_core_remove_feed_client(&mut *core, dead, &mut changed) };
                            assert!(changed, "[{ctx}] active owner crash must unpublish mic");
                            expected_owner = 0;
                            expected_feed_count = 0;
                            if expected_mic_count == 0 {
                                active_clock_anchor = None;
                            }
                            unsafe {
                                assert_eq!(
                                    ah_core_add_feed_client(
                                        &mut *core,
                                        dead,
                                        dead as i32 * 100,
                                        auth_bid.as_ptr(),
                                        false
                                    ),
                                    AH_OK
                                );
                            }
                            trace.push(format!("crash({dead})"));
                        }
                    }
                    5 => {
                        if rng.range(2) == 0 {
                            let st = unsafe { ah_core_start_mic_io(&mut *core, now_ticks) };
                            if expected_owner != 0 {
                                assert_eq!(st, AH_OK, "[{ctx}] start_mic while published failed");
                                expected_mic_count += 1;
                            } else {
                                assert_ne!(st, AH_OK, "[{ctx}] start_mic while unpublished must fail");
                            }
                        } else if expected_mic_count > 0 {
                            unsafe { ah_core_stop_mic_io(&mut *core) };
                            expected_mic_count -= 1;
                            if expected_feed_count == 0 && expected_mic_count == 0 {
                                active_clock_anchor = None;
                            }
                        }
                        trace.push(format!("mic_io({expected_mic_count})"));
                    }
                    6 => {
                        if expected_owner != 0 {
                            let frames = 480u32;
                            let buf = [session_tag; 480];
                            unsafe {
                                ah_core_write_mix(
                                    &mut *core,
                                    expected_owner,
                                    buf.as_ptr(),
                                    frames,
                                    now_ticks,
                                );
                            }
                            trace.push(format!("write({session_tag})"));
                        }
                    }
                    7 => {
                        let mut out = [-1.0f32; 480];
                        unsafe {
                            ah_core_read_input(
                                &mut *core,
                                out.as_mut_ptr(),
                                480,
                                now_ticks,
                                stale_limit,
                            );
                        }
                        for &s in &out {
                            assert_ne!(s, 999.0, "[{ctx}] rogue audio leaked into mic!");
                            if expected_owner == 0 {
                                assert_eq!(s, 0.0, "[{ctx}] unpublished mic must output silence");
                            } else {
                                assert!(
                                    s == 0.0 || s == session_tag,
                                    "[{ctx}] cross-session bleed: got {s}, expected 0 or {session_tag}"
                                );
                            }
                        }
                        trace.push("read".into());
                    }
                    8 => {
                        if expected_owner != 0 && expected_feed_count == 1 {
                            let old_slot = core.active_slot_idx.load(Ordering::Acquire) as usize;
                            let owner = expected_owner;
                            core.slots[old_slot]
                                .in_flight_readers
                                .fetch_add(1, Ordering::AcqRel);
                            let mut c1 = false;
                            let mut c2 = false;
                            unsafe {
                                ah_core_stop_feed_io(&mut *core, owner, &mut c1);
                                assert!(c1);
                                session_tag += 1.0;
                                let st =
                                    ah_core_start_feed_io(&mut *core, owner, now_ticks, &mut c2);
                                assert_eq!(st, AH_OK, "[{ctx}] rapid restart with pinned reader failed");
                                assert!(c2);
                            }
                            let new_slot = core.active_slot_idx.load(Ordering::Acquire) as usize;
                            assert_ne!(
                                new_slot, old_slot,
                                "[{ctx}] rapid restart reused slot {old_slot} while reader in-flight!"
                            );
                            core.slots[old_slot]
                                .in_flight_readers
                                .fetch_sub(1, Ordering::AcqRel);
                            trace.push(format!("rapid_reopen({old_slot}->{new_slot})"));
                        }
                    }
                    _ => {
                        now_ticks += 350_000_000;
                        let mut out = [-1.0f32; 256];
                        unsafe {
                            ah_core_read_input(
                                &mut *core,
                                out.as_mut_ptr(),
                                256,
                                now_ticks,
                                stale_limit,
                            );
                        }
                        for &s in &out {
                            assert_eq!(s, 0.0, "[{ctx}] stale audio played after >250ms idle!");
                        }
                        trace.push("idle_expire".into());
                    }
                }

                let pub_now = unsafe { ah_core_is_mic_published(&*core) };
                assert_eq!(pub_now, expected_owner != 0, "[{ctx}] mic_published mismatch");

                let mut ids = [0u32; 4];
                let count = unsafe { ah_core_get_device_list(&*core, ids.as_mut_ptr(), 4) };
                assert_eq!(count, if pub_now { 2 } else { 1 }, "[{ctx}] device list count");
                assert_eq!(ids[0], AH_OBJ_FEED_DEV);
                if pub_now {
                    assert_eq!(ids[1], AH_OBJ_MIC_DEV);
                }

                assert_eq!(
                    unsafe { ah_core_translate_uid(&*core, feed_uid.as_ptr()) },
                    AH_OBJ_FEED_DEV
                );
                assert_eq!(
                    unsafe { ah_core_translate_uid(&*core, mic_uid.as_ptr()) },
                    if pub_now { AH_OBJ_MIC_DEV } else { 0 },
                    "[{ctx}] translate_uid(mic) inconsistent with mic_published"
                );

                let mut stime = 0.0f64;
                let mut htime = 0u64;
                let mut cseed = 0u64;
                let running = unsafe {
                    ah_core_get_zero_timestamp(
                        &*core,
                        now_ticks,
                        ticks_per_frame,
                        512,
                        &mut stime,
                        &mut htime,
                        &mut cseed,
                    )
                };
                assert_eq!(running, active_clock_anchor.is_some(), "[{ctx}] clock running mismatch");
                if running {
                    assert!(cseed >= last_clock_seed, "[{ctx}] clock seed went backwards");
                    last_clock_seed = cseed;
                    assert!(
                        htime >= active_clock_anchor.unwrap(),
                        "[{ctx}] zero timestamp before anchor"
                    );
                }
            }
        }
    }

    #[test]
    fn hals_ioengine2_zero_client_id_resolves_authorized_client_and_blocks_rogue() {
        let auth_bid = CString::new("app.airhand.client").unwrap();
        let rogue_bid = CString::new("com.evil.snooper").unwrap();
        let mut core = new_core();
        let mut changed = false;

        unsafe {
            // Unauthorized client alone never resolves for engine-level inClientID == 0.
            assert_eq!(
                ah_core_add_feed_client(&mut *core, 30, 2002, rogue_bid.as_ptr(), false),
                AH_OK
            );
            assert_eq!(ah_core_resolve_engine_feed_client(&*core), 0);
            assert_eq!(
                ah_core_start_feed_io(&mut *core, 0, 1_000_000, &mut changed),
                AH_ERR_UNAUTHORIZED
            );
            assert!(!changed);

            // Authorized Airhand client resolves deterministically for StartIO/WriteMix/StopIO(0).
            assert_eq!(
                ah_core_add_feed_client(&mut *core, 6320, 97243, auth_bid.as_ptr(), false),
                AH_OK
            );
            let resolved = ah_core_resolve_engine_feed_client(&*core);
            assert_eq!(resolved, 6320);
            assert_eq!(
                ah_core_start_feed_io(&mut *core, resolved, 1_000_000, &mut changed),
                AH_OK
            );
            assert!(changed && ah_core_is_mic_published(&*core));

            let pcm = [0.42f32; 256];
            let active = core.active_feed_client_id.load(Ordering::Acquire);
            assert_eq!(active, 6320);
            // Same PID may attach another client handle; different PID (e.g. fast user switching)
            // MUST be blocked from attaching to HALS_IOEngine2's pre-mixed output engine while active.
            assert!(ah_core_can_attach_feed_pid(&*core, 97243));
            assert!(!ah_core_can_attach_feed_pid(&*core, 99999));

            ah_core_write_mix(&mut *core, active, pcm.as_ptr(), 256, 2_000_000);
            assert_eq!(ah_core_start_mic_io(&mut *core, 2_000_000), AH_OK);

            let mut out = [0.0f32; 256];
            ah_core_read_input(&mut *core, out.as_mut_ptr(), 256, 2_500_000, 250_000_000);
            assert_eq!(out.as_slice(), pcm.as_slice());

            ah_core_stop_mic_io(&mut *core);
            let mut unpub = false;
            ah_core_stop_feed_io(&mut *core, active, &mut unpub);
            assert!(unpub && !ah_core_is_mic_published(&*core));
            assert!(ah_core_can_attach_feed_pid(&*core, 99999));
        }
    }

    #[test]
    fn multi_client_same_pid_allows_authorized_write_mix_and_blocks_rogue_or_zero_pid() {
        assert_eq!(std::mem::size_of::<AHFeedClient>(), 20);
        let auth_bid = CString::new("app.airhand.client").unwrap();
        let rogue_bid = CString::new("com.evil.snooper").unwrap();
        let mut core = new_core();
        let mut changed = false;

        unsafe {
            // coreaudiod registers two HALS_Client IDs (6320 and 6321) for the same authorized PID 97243.
            assert_eq!(
                ah_core_add_feed_client(&mut *core, 6320, 97243, auth_bid.as_ptr(), false),
                AH_OK
            );
            assert_eq!(
                ah_core_add_feed_client(&mut *core, 6321, 97243, auth_bid.as_ptr(), false),
                AH_OK
            );
            // Rogue client even with same PID (or different PID) and authorized client from another PID.
            assert_eq!(
                ah_core_add_feed_client(&mut *core, 6399, 97243, rogue_bid.as_ptr(), false),
                AH_OK
            );
            assert_eq!(
                ah_core_add_feed_client(&mut *core, 6400, 88888, auth_bid.as_ptr(), false),
                AH_OK
            );

            assert_eq!(
                ah_core_start_feed_io(&mut *core, 6320, 1_000_000, &mut changed),
                AH_OK
            );
            assert!(changed && ah_core_is_mic_published(&*core));
            assert_eq!(core.active_feed_client_id.load(Ordering::Acquire), 6320);
            assert_eq!(ah_core_start_mic_io(&mut *core, 1_000_000), AH_OK);

            // Rogue same-PID, authorized different-PID, and unregistered client writes MUST be dropped.
            let poison = [0.99f32; 128];
            ah_core_write_mix(&mut *core, 6399, poison.as_ptr(), 128, 1_500_000);
            ah_core_write_mix(&mut *core, 6400, poison.as_ptr(), 128, 1_500_000);
            ah_core_write_mix(&mut *core, 7777, poison.as_ptr(), 128, 1_500_000);
            let mut out = [1.0f32; 128];
            ah_core_read_input(&mut *core, out.as_mut_ptr(), 128, 1_600_000, 250_000_000);
            assert!(out.iter().all(|&s| s == 0.0));

            // Second authorized HALS_Client (6321) belonging to exact same non-zero PID (97243) succeeds!
            let voice = [0.37f32; 128];
            ah_core_write_mix(&mut *core, 6321, voice.as_ptr(), 128, 2_000_000);
            ah_core_read_input(&mut *core, out.as_mut_ptr(), 128, 2_100_000, 250_000_000);
            assert_eq!(out.as_slice(), voice.as_slice());

            // Once 6321 is removed, writing with 6321 is immediately blocked.
            let mut removed_change = false;
            ah_core_remove_feed_client(&mut *core, 6321, &mut removed_change);
            assert!(!removed_change && ah_core_is_mic_published(&*core));
            ah_core_write_mix(&mut *core, 6321, poison.as_ptr(), 128, 2_500_000);
            ah_core_read_input(&mut *core, out.as_mut_ptr(), 128, 2_600_000, 250_000_000);
            assert!(out.iter().all(|&s| s == 0.0));

            let mut unpub = false;
            ah_core_stop_mic_io(&mut *core);
            ah_core_stop_feed_io(&mut *core, 6320, &mut unpub);
            assert!(unpub);

            // Zero PID must NEVER cross-match across distinct client IDs.
            let mut core_zero = new_core();
            assert_eq!(
                ah_core_add_feed_client(&mut *core_zero, 101, 0, auth_bid.as_ptr(), false),
                AH_OK
            );
            assert_eq!(
                ah_core_add_feed_client(&mut *core_zero, 102, 0, auth_bid.as_ptr(), false),
                AH_OK
            );
            assert_eq!(
                ah_core_start_feed_io(&mut *core_zero, 101, 1_000_000, &mut changed),
                AH_OK
            );
            assert_eq!(ah_core_start_mic_io(&mut *core_zero, 1_000_000), AH_OK);
            ah_core_write_mix(&mut *core_zero, 102, voice.as_ptr(), 128, 2_000_000);
            ah_core_read_input(&mut *core_zero, out.as_mut_ptr(), 128, 2_100_000, 250_000_000);
            assert!(out.iter().all(|&s| s == 0.0));
        }
    }

    #[test]
    fn derive_session_driver_state_checks_hal_client_eligibility() {
        // Signed eligible client + loaded 1.0.1 -> Ready
        assert_eq!(
            derive_session_driver_state(
                Some("1.0.1"),
                true,
                Some("1.0.1"),
                &HalLoadState::Loaded("1.0.1".into()),
                true,
            ),
            MicDriverState::Ready
        );
        // Signed client + loaded 1.0.1 signed by a different cert (ineligible) -> Outdated (reinstallable)
        assert_eq!(
            derive_session_driver_state(
                Some("1.0.1"),
                true,
                Some("1.0.1"),
                &HalLoadState::Loaded("1.0.1".into()),
                false,
            ),
            MicDriverState::Outdated
        );
        // Unsigned/ad-hoc dev build (can_install=false, eligible=false) even with 1.0.1 on host -> NotInstalled (CATap)
        assert_eq!(
            derive_session_driver_state(
                None,
                false,
                Some("1.0.1"),
                &HalLoadState::Loaded("1.0.1".into()),
                false,
            ),
            MicDriverState::NotInstalled
        );
        // Legacy 1.0.0 installed -> Outdated
        assert_eq!(
            derive_session_driver_state(
                Some("1.0.1"),
                true,
                Some("1.0.0"),
                &HalLoadState::Loaded("1.0.0".into()),
                true,
            ),
            MicDriverState::Outdated
        );
        // 1.0.1 written on disk while coreaudiod still runs 1.0.0 -> PendingReload
        assert_eq!(
            derive_session_driver_state(
                Some("1.0.1"),
                true,
                Some("1.0.1"),
                &HalLoadState::Loaded("1.0.0".into()),
                true,
            ),
            MicDriverState::PendingReload
        );
    }
}
