//! 会话期间发布的 Airhand Microphone。原生回调只从单生产者、单消费者的环形缓冲区取样本。
//! 设备和回调的生命周期由播放线程持有，所有阻塞的系统调用都在打开或关闭设备时执行。

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::NonNull;

use airhand_proto::session::MicState;
use anyhow::{Result, anyhow, bail};

use super::{AHEAD_MS, Format, Output, Sample, Status};

unsafe extern "C" {
    #[cfg(target_os = "macos")]
    fn ah_mic_cleanup(
        uid: *const c_char,
        tap: *const c_char,
        error: *mut c_char,
        len: usize,
    ) -> c_int;
    #[cfg(target_os = "macos")]
    fn ah_mic_get_default_input_uid(
        buf: *mut c_char,
        len: usize,
        error: *mut c_char,
        err_len: usize,
    ) -> c_int;
    #[cfg(target_os = "macos")]
    fn ah_mic_input_device_exists(
        uid: *const c_char,
        error: *mut c_char,
        err_len: usize,
    ) -> c_int;
    #[cfg(target_os = "macos")]
    fn ah_mic_set_default_input_uid(
        uid: *const c_char,
        error: *mut c_char,
        err_len: usize,
    ) -> c_int;
    #[cfg(target_os = "macos")]
    fn ah_mic_hal_loaded_version(
        feed_uid: *const c_char,
        buf: *mut c_char,
        len: usize,
        out_status: *mut i32,
    ) -> c_int;
    #[cfg(target_os = "macos")]
    fn ah_extract_bundle_cert_sha256(bundle_path: *const c_char, out_sha256: *mut u8) -> bool;
    #[cfg(target_os = "macos")]
    fn ah_verify_pid_identity(
        pid: libc::pid_t,
        expected_id: *const c_char,
        expected_cert_sha256: *const u8,
    ) -> bool;
    #[cfg(target_os = "macos")]
    fn ah_mic_hal_open(
        feed_uid: *const c_char,
        mic_uid: *const c_char,
        error: *mut c_char,
        len: usize,
    ) -> *mut c_void;
    #[cfg(target_os = "macos")]
    fn ah_mic_hal_queued(handle: *mut c_void, error: *mut c_char, len: usize) -> c_int;
    #[cfg(target_os = "macos")]
    fn ah_mic_hal_write(handle: *mut c_void, bytes: *const u8, frames: u32);
    #[cfg(target_os = "macos")]
    fn ah_mic_hal_close(handle: *mut c_void, error: *mut c_char, len: usize) -> c_int;
    #[cfg(target_os = "linux")]
    fn ah_mic_probe(error: *mut c_char, len: usize) -> c_int;
    fn ah_mic_open(
        uid: *const c_char,
        tap: *const c_char,
        name: *const c_char,
        error: *mut c_char,
        len: usize,
    ) -> *mut c_void;
    fn ah_mic_queued(handle: *mut c_void, error: *mut c_char, len: usize) -> c_int;
    fn ah_mic_write(handle: *mut c_void, bytes: *const u8, frames: u32);
    fn ah_mic_close(handle: *mut c_void, error: *mut c_char, len: usize) -> c_int;
}

#[cfg(target_os = "macos")]
pub(super) const HAL_FEED_UID: &str = "app.airhand.audio.feed";
#[cfg(target_os = "macos")]
pub(super) const HAL_MIC_UID: &str = "app.airhand.audio.mic";
#[cfg(target_os = "macos")]
const INSTALLED_HAL_PATH: &str = "/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver";
#[cfg(target_os = "macos")]
const EXPECTED_APP_ID: &str = "app.airhand.client";

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HalLoadState {
    Absent,
    Loaded(String),
    Unreadable(i32),
    QueryFailed(i32),
}

#[cfg(target_os = "macos")]
pub(crate) fn hal_load_state() -> HalLoadState {
    let Ok(c_feed) = CString::new(HAL_FEED_UID) else {
        return HalLoadState::QueryFailed(-1);
    };
    let mut buf = [0 as c_char; 64];
    let mut status = 0i32;
    match unsafe {
        ah_mic_hal_loaded_version(c_feed.as_ptr(), buf.as_mut_ptr(), buf.len(), &mut status)
    } {
        1 => HalLoadState::Loaded(message(&buf)),
        2 => HalLoadState::Unreadable(status),
        0 => HalLoadState::Absent,
        _ => HalLoadState::QueryFailed(status),
    }
}

#[cfg(target_os = "macos")]
static LEGACY_HAL_CACHE: std::sync::Mutex<Option<(std::time::Instant, bool)>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "macos")]
static HAL_ELIGIBLE_CACHE: std::sync::Mutex<Option<(std::time::Instant, bool)>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "macos")]
pub(crate) fn invalidate_hal_cache() {
    if let Ok(mut g) = LEGACY_HAL_CACHE.lock() {
        *g = None;
    }
    if let Ok(mut g) = HAL_ELIGIBLE_CACHE.lock() {
        *g = None;
    }
    super::mac_driver::invalidate_driver_cache();
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn test_seed_legacy_hal_cache(avail: bool) {
    if let Ok(mut g) = LEGACY_HAL_CACHE.lock() {
        *g = Some((std::time::Instant::now(), avail));
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn test_legacy_hal_cache_is_empty() -> bool {
    LEGACY_HAL_CACHE
        .lock()
        .map(|g| g.is_none())
        .unwrap_or(false)
}

/// Checks whether the currently running process satisfies the EXACT cryptographic identity
/// required by the installed `AirhandAudio.driver` (`CS_VALID && !CS_ADHOC`, CodeDirectory ID
/// `app.airhand.client`, valid detached CMS signature, and leaf cert SHA-256 matching the
/// installed driver). Ad-hoc/unsigned or mismatched-cert builds return `false` so macOS 14.2+
/// falls back directly to CATap without hitting HAL rejection loops, while eligible signed builds
/// surface real HAL runtime errors (Busy/service interruption) without silently downgrading.
#[cfg(target_os = "macos")]
pub(crate) fn hal_client_eligible() -> bool {
    if cfg!(test) {
        return false;
    }
    let now = std::time::Instant::now();
    if let Ok(guard) = HAL_ELIGIBLE_CACHE.lock()
        && let Some((at, eligible)) = *guard
        && now.duration_since(at) < std::time::Duration::from_secs(5)
    {
        return eligible;
    }
    let eligible = (|| {
        let c_drv = CString::new(INSTALLED_HAL_PATH).ok()?;
        let c_id = CString::new(EXPECTED_APP_ID).ok()?;
        let mut drv_sha = [0u8; 32];
        let has_cert = unsafe { ah_extract_bundle_cert_sha256(c_drv.as_ptr(), drv_sha.as_mut_ptr()) };
        if !has_cert {
            return Some(false);
        }
        let pid = unsafe { libc::getpid() };
        Some(unsafe { ah_verify_pid_identity(pid, c_id.as_ptr(), drv_sha.as_ptr()) })
    })()
    .unwrap_or(false);
    if let Ok(mut guard) = HAL_ELIGIBLE_CACHE.lock() {
        *guard = Some((now, eligible));
    }
    eligible
}

pub(super) fn supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        // Fast O(1) zero-IPC path on macOS 14.2+; only probe HAL + eligibility (cached 5s)
        // on macOS 13.0–14.1 where CATap is unavailable.
        if objc2::available!(macos = 14.2) {
            return true;
        }
        let now = std::time::Instant::now();
        if let Ok(mut guard) = LEGACY_HAL_CACHE.lock() {
            if let Some((at, avail)) = *guard
                && now.duration_since(at) < std::time::Duration::from_secs(5)
            {
                return avail;
            }
            let avail = matches!(
                hal_load_state(),
                HalLoadState::Loaded(ref v) if super::mac_driver::is_hal_version_compatible(v)
            ) && hal_client_eligible();
            *guard = Some((now, avail));
            return avail;
        }
        matches!(
            hal_load_state(),
            HalLoadState::Loaded(ref v) if super::mac_driver::is_hal_version_compatible(v)
        ) && hal_client_eligible()
    }
    #[cfg(target_os = "linux")]
    true
}

pub(super) fn probe() -> Status {
    #[cfg(target_os = "macos")]
    if !cfg!(test) {
        super::mac_driver::warm_bundled_driver_cache();
    }
    if !supported() {
        return (MicState::Unsupported, None);
    }
    #[cfg(target_os = "linux")]
    {
        let mut error = [0; 256];
        if unsafe { ah_mic_probe(error.as_mut_ptr(), error.len()) } < 0 {
            return (MicState::Failed, Some(message(&error)));
        }
    }
    (MicState::Ready, None)
}

// Core Audio publishes these system-wide. Fast user switching and development tests must not
// remove another user's device. Keep the identifiers stable across upgrades and crashes.
pub(super) fn identifiers() -> (CString, CString) {
    let user = unsafe { libc::getuid() };
    #[cfg(test)]
    let scope = std::env::var("AIRHAND_TEST_MIC_GROUP")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(std::process::id);
    #[cfg(not(test))]
    let scope = 0u32;
    let domain = if cfg!(test) {
        format!("app.airhand.test.{scope}")
    } else {
        "app.airhand.client".to_owned()
    };
    (
        CString::new(format!("{domain}.microphone.{user}")).unwrap(),
        CString::new(format!(
            "{:08X}-E1B1-43A0-BBC7-0000{user:08X}",
            0x0bee_d0b4 ^ scope
        ))
        .unwrap(),
    )
}

fn message(buf: &[c_char]) -> String {
    // All error paths write with snprintf, and callers initialize the entire buffer to zero.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(target_os = "macos")]
pub(super) struct MacInputBackend;

#[cfg(target_os = "macos")]
impl super::default_input::InputDeviceBackend for MacInputBackend {
    fn roles(&self) -> &'static [super::default_input::AudioRole] {
        super::default_input::AudioRole::MACOS
    }

    fn owner_id(&self) -> std::result::Result<String, String> {
        Ok(format!("uid:{}", unsafe { libc::getuid() }))
    }

    fn get_default(
        &self,
        _role: super::default_input::AudioRole,
    ) -> std::result::Result<Option<String>, String> {
        let mut buf = [0 as c_char; 512];
        let mut error = [0 as c_char; 256];
        let rc = unsafe {
            ah_mic_get_default_input_uid(buf.as_mut_ptr(), buf.len(), error.as_mut_ptr(), error.len())
        };
        match rc {
            1 => Ok(Some(message(&buf))),
            0 => Ok(None),
            _ => Err(message(&error)),
        }
    }

    fn set_default(
        &mut self,
        _role: super::default_input::AudioRole,
        device_id: &str,
    ) -> std::result::Result<(), String> {
        let c_uid = CString::new(device_id).map_err(|_| "invalid device UID".to_string())?;
        let mut error = [0 as c_char; 256];
        let rc =
            unsafe { ah_mic_set_default_input_uid(c_uid.as_ptr(), error.as_mut_ptr(), error.len()) };
        if rc == 0 {
            // CoreAudio default-device property updates can propagate asynchronously; wait
            // briefly so immediate readback observes the settled device when available.
            for _ in 0..6 {
                if matches!(self.get_default(_role), Ok(Some(ref cur)) if cur == device_id) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(())
        } else {
            Err(message(&error))
        }
    }

    fn device_exists(&self, device_id: &str) -> std::result::Result<bool, String> {
        let Ok(c_uid) = CString::new(device_id) else {
            return Ok(false);
        };
        let mut error = [0 as c_char; 256];
        let rc =
            unsafe { ah_mic_input_device_exists(c_uid.as_ptr(), error.as_mut_ptr(), error.len()) };
        match rc {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(message(&error)),
        }
    }
}

/// Destroys only the CoreAudio CATap aggregate/tap objects without touching the default-input WAL.
#[cfg(target_os = "macos")]
pub(crate) fn cleanup_device_only() -> Result<()> {
    if !objc2::available!(macos = 14.2) {
        return Ok(());
    }
    let (uid, tap) = identifiers();
    let mut error = [0; 256];
    if unsafe { ah_mic_cleanup(uid.as_ptr(), tap.as_ptr(), error.as_mut_ptr(), error.len()) } < 0 {
        bail!("{}", message(&error));
    }
    Ok(())
}

/// Startup stale recovery on macOS: restores any saved default input first, and only destroys the
/// stale virtual microphone HAL device once recovery is resolved or no pending record remains.
/// If the original mic is transiently offline (e.g. USB/dock enumerating after reboot), returns
/// `Ok(true)` so the deferred recovery worker keeps retrying before tearing down the HAL object
/// and causing CoreAudio to fall back to a different device.
#[cfg(target_os = "macos")]
pub(crate) fn try_recover_pending_startup() -> Result<bool> {
    if !supported() {
        return Ok(false);
    }
    if !cfg!(test) {
        let mut backend = MacInputBackend;
        let mut store = super::default_input::FileRestoreStore::production();
        match super::default_input::recover_stale(&mut backend, &mut store) {
            Ok(
                super::default_input::RestoreOutcome::PartialPending
                | super::default_input::RestoreOutcome::OwnerMismatch,
            ) => return Ok(true),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("recovering stale macOS default input on startup failed: {e}");
                if store.has_any_pending() {
                    return Ok(true);
                }
            }
        }
    }
    cleanup_device_only()?;
    Ok(false)
}

#[cfg(target_os = "macos")]
pub(crate) fn cleanup() -> Result<()> {
    if !supported() {
        return Ok(());
    }
    if !cfg!(test) {
        let mut backend = MacInputBackend;
        let mut store = super::default_input::FileRestoreStore::production();
        if let Err(e) = super::default_input::recover_stale(&mut backend, &mut store) {
            tracing::warn!("recovering stale macOS default input before cleanup: {e}");
        }
    }
    cleanup_device_only()
}

#[cfg(target_os = "macos")]
struct HalDevice {
    handle: NonNull<c_void>,
    scratch: Vec<u8>,
}

#[cfg(target_os = "macos")]
impl Output for HalDevice {
    fn format(&self) -> Format {
        Format {
            sample: Sample::F32,
            channels: 1,
            rate: 48_000,
            block_align: 4,
        }
    }

    fn virtual_input_id(&self) -> Option<String> {
        Some(HAL_MIC_UID.to_string())
    }

    fn buffered(&mut self) -> Result<(usize, usize)> {
        let mut error = [0; 256];
        let queued =
            unsafe { ah_mic_hal_queued(self.handle.as_ptr(), error.as_mut_ptr(), error.len()) };
        if queued < 0 {
            bail!("{}", message(&error));
        }
        Ok((
            queued as usize,
            self.format().rate as usize * AHEAD_MS / 1000,
        ))
    }

    fn write(&mut self, frames: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<()> {
        self.scratch.resize(frames * self.format().block_align, 0);
        fill(&mut self.scratch);
        unsafe { ah_mic_hal_write(self.handle.as_ptr(), self.scratch.as_ptr(), frames as u32) };
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Drop for HalDevice {
    fn drop(&mut self) {
        let mut error = [0; 256];
        if unsafe { ah_mic_hal_close(self.handle.as_ptr(), error.as_mut_ptr(), error.len()) } < 0 {
            tracing::warn!("closing AirhandAudio HAL feed: {}", message(&error));
        }
    }
}

struct Device {
    handle: NonNull<c_void>,
    scratch: Vec<u8>,
}

pub(super) fn open() -> Result<Option<Box<dyn Output>>> {
    // Serialize macOS stale cleanup + virtual mic publication with deferred recovery
    // (`DEFAULT_INPUT_LOCK`) via `publish_serialized` so a background recovery pass can never
    // destroy a newly published object created for a new lease.
    #[cfg(target_os = "macos")]
    {
        super::publish_serialized(open_inner)
    }
    #[cfg(not(target_os = "macos"))]
    {
        open_inner()
    }
}

fn open_inner() -> Result<Option<Box<dyn Output>>> {
    #[cfg(target_os = "macos")]
    cleanup()?;

    // Prefer the installed AirhandAudio.driver HAL plug-in ONLY when the running client process
    // is cryptographically eligible for HAL admission AND the driver is not confirmed Absent.
    // AirhandAudio.driver v1.0.0 rejects macOS HALS_IOEngine2 device-level StartIO(inClientID=0)
    // with Core Audio 2003329396 ('what'); on macOS 14.2+, skip pre-1.0.1 loaded drivers directly
    // and fall back cleanly to zero-install CATap if HAL open fails for any reason.
    #[cfg(target_os = "macos")]
    if !cfg!(test) && hal_client_eligible() {
        let hal_state = hal_load_state();
        let skip_incompatible_hal = objc2::available!(macos = 14.2)
            && match &hal_state {
                HalLoadState::Loaded(v) => !super::mac_driver::is_hal_version_compatible(v),
                HalLoadState::Unreadable(_) => true,
                HalLoadState::Absent | HalLoadState::QueryFailed(_) => false,
            };
        if skip_incompatible_hal {
            tracing::warn!(
                ?hal_state,
                min_required = super::mac_driver::MIN_COMPATIBLE_DRIVER_VERSION_STR,
                "installed AirhandAudio.driver is older than v1.0.1 (incompatible with macOS HALS_IOEngine2); falling back to CATap Airhand Microphone (System Default Input will not auto-switch until AirhandAudio.driver is upgraded)"
            );
        } else if !matches!(hal_state, HalLoadState::Absent) {
            let c_feed = CString::new(HAL_FEED_UID).unwrap();
            let c_mic = CString::new(HAL_MIC_UID).unwrap();
            let mut error = [0; 256];
            let ptr = unsafe {
                ah_mic_hal_open(c_feed.as_ptr(), c_mic.as_ptr(), error.as_mut_ptr(), error.len())
            };
            if let Some(handle) = NonNull::new(ptr) {
                tracing::info!("opened AirhandAudio.driver HAL virtual microphone (default-capable)");
                return Ok(Some(Box::new(HalDevice {
                    handle,
                    scratch: Vec::new(),
                })));
            }
            let err = message(&error);
            if !objc2::available!(macos = 14.2) {
                bail!("{err}");
            }
            tracing::warn!(
                "AirhandAudio.driver HAL open failed ({err}); falling back to macOS 14.2+ CATap virtual microphone"
            );
        }
    }

    #[cfg(target_os = "macos")]
    if !objc2::available!(macos = 14.2) {
        return Ok(None);
    }

    let (uid, tap) = identifiers();
    let mut error = [0; 256];
    let name = if cfg!(test) {
        c"Airhand Test Microphone"
    } else {
        c"Airhand Microphone"
    };
    let ptr = unsafe {
        ah_mic_open(
            uid.as_ptr(),
            tap.as_ptr(),
            name.as_ptr(),
            error.as_mut_ptr(),
            error.len(),
        )
    };
    let handle = NonNull::new(ptr).ok_or_else(|| anyhow!(message(&error)))?;
    Ok(Some(Box::new(Device {
        handle,
        scratch: Vec::new(),
    })))
}

impl Output for Device {
    fn format(&self) -> Format {
        Format {
            sample: Sample::F32,
            channels: 1,
            rate: 48_000,
            block_align: 4,
        }
    }

    // Pure macOS CATap aggregate devices have `canBeDefaultDevice = 0` and cannot become the OS
    // default input device; return `None` so we do not attempt futile default switches or write
    // misleading restore records when running in zero-install CATap fallback mode.
    #[cfg(target_os = "macos")]
    fn virtual_input_id(&self) -> Option<String> {
        None
    }

    fn buffered(&mut self) -> Result<(usize, usize)> {
        let mut error = [0; 256];
        let queued =
            unsafe { ah_mic_queued(self.handle.as_ptr(), error.as_mut_ptr(), error.len()) };
        if queued < 0 {
            bail!("{}", message(&error));
        }
        // The native ring holds 4096 frames. Expose only the desired 40 ms of headroom.
        Ok((
            queued as usize,
            self.format().rate as usize * AHEAD_MS / 1000,
        ))
    }

    fn write(&mut self, frames: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<()> {
        self.scratch.resize(frames * self.format().block_align, 0);
        fill(&mut self.scratch);
        unsafe { ah_mic_write(self.handle.as_ptr(), self.scratch.as_ptr(), frames as u32) };
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let mut error = [0; 256];
        if unsafe { ah_mic_close(self.handle.as_ptr(), error.as_mut_ptr(), error.len()) } < 0 {
            tracing::warn!("closing the virtual microphone: {}", message(&error));
        }
    }
}
