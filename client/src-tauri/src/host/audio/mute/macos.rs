//! macOS 14.2+ 被控端外放静音后端：使用 CoreAudio Process Tap（`CATapMuted`）在硬件出口静音所有
//! 非 Airhand 进程的声音，同时将未静音的立体声 PCM 提供给 `audio/sck.rs` 直接编码发给控制端。
//!
//! * 零第三方驱动，不修改系统默认输出设备（蓝牙耳机 / 外置音箱不断连）；
//! * 进程退出或崩溃时 CoreAudio 自动回收 Process Tap，被控端扬声器立即恢复发声。

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::NonNull;
use std::sync::{Mutex, Once};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use airhand_proto::media::AUDIO_SAMPLE_RATE;

use super::MuteError;

unsafe extern "C" {
    fn ah_host_mute_set_invalidation_handler(cb: Option<extern "C" fn()>);
    fn ah_host_mute_cleanup(
        uid: *const c_char,
        uuid: *const c_char,
        error: *mut c_char,
        len: usize,
    ) -> c_int;
    fn ah_host_mute_open(
        uid: *const c_char,
        uuid: *const c_char,
        name: *const c_char,
        out_rate: *mut u32,
        error: *mut c_char,
        len: usize,
    ) -> *mut c_void;
    fn ah_host_mute_is_healthy(handle: *mut c_void) -> c_int;
    fn ah_host_mute_read(
        handle: *mut c_void,
        dst_stereo: *mut f32,
        max_frames: u32,
        out_age_secs: *mut f64,
    ) -> u32;
    fn ah_host_mute_close(handle: *mut c_void);
}

struct ActiveTap {
    handle: NonNull<c_void>,
    sample_rate: u32,
}

// 底层 C 句柄内部使用 os_unfair_lock 保护环形缓冲，并在停止 IOProc 后才释放
unsafe impl Send for ActiveTap {}

static ACTIVE_TAP: Mutex<Option<ActiveTap>> = Mutex::new(None);
/// Serializes open / close / post-restart recovery so concurrent callers never overlap
/// `ah_host_mute_open` (`cleanup_ids`) on the same per-user aggregate/tap UIDs.
static OPEN_LOCK: Mutex<()> = Mutex::new(());
/// 本进程是否已成功打开过一次 Process Tap（说明系统已授予音频采集权限，后续锁屏期间不会再弹不可见 TCC 框）
static EVER_OPENED: AtomicBool = AtomicBool::new(false);
static HANDLER_INIT: Once = Once::new();
static RECOVERING: AtomicBool = AtomicBool::new(false);

extern "C" fn on_tap_invalidated() {
    if RECOVERING.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("airhand-hostmute-recover".into())
        .spawn(|| {
            struct ClearOnExit;
            impl Drop for ClearOnExit {
                fn drop(&mut self) {
                    RECOVERING.store(false, Ordering::Release);
                }
            }
            let _clear = ClearOnExit;

            for _ in 0..16 {
                std::thread::sleep(Duration::from_millis(150));
                if !super::is_active() {
                    return;
                }
                if ensure_healthy().is_ok() {
                    return;
                }
            }
            tracing::warn!("macOS host audio mute tap did not recover after CoreAudio restart");
        });
}

fn open_tap_inner() -> Result<ActiveTap, MuteError> {
    HANDLER_INIT.call_once(|| unsafe {
        ah_host_mute_set_invalidation_handler(Some(on_tap_invalidated));
    });
    let (uid, uuid) = identifiers();
    let name = if cfg!(test) {
        c"Airhand Test Host Mute Tap"
    } else {
        c"Airhand Host Mute Tap"
    };
    let mut rate = 0u32;
    let mut err = [0 as c_char; 256];
    let ptr = unsafe {
        ah_host_mute_open(
            uid.as_ptr(),
            uuid.as_ptr(),
            name.as_ptr(),
            &mut rate,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    let Some(handle) = NonNull::new(ptr) else {
        let detail = c_error(&err);
        return Err(MuteError::Failed(if detail.is_empty() {
            "failed to open macOS muted audio tap".into()
        } else {
            detail
        }));
    };
    EVER_OPENED.store(true, Ordering::Release);
    tracing::info!(sample_rate = rate, "macOS host audio mute tap active");
    Ok(ActiveTap {
        handle,
        sample_rate: rate.max(8_000),
    })
}

/// Ensures the underlying CoreAudio Process Tap is healthy while Host Mute is active, transparently
/// re-establishing it after a `coreaudiod` reload so physical speakers stay muted and loopback
/// audio capture resumes without breaking the session.
pub(in crate::host::audio) fn ensure_healthy() -> Result<(), MuteError> {
    if !supported() {
        return Err(MuteError::Failed("macOS 14.2+ is required".into()));
    }
    let _serial = OPEN_LOCK.lock().unwrap();
    let stale = {
        let mut guard = ACTIVE_TAP.lock().unwrap();
        match guard.as_ref() {
            Some(tap) if unsafe { ah_host_mute_is_healthy(tap.handle.as_ptr()) } != 0 => {
                return Ok(());
            }
            Some(_) => guard.take(),
            None => None,
        }
    };
    if let Some(old) = stale {
        unsafe { ah_host_mute_close(old.handle.as_ptr()) };
    }
    if !super::is_active() {
        return Err(MuteError::Failed("host audio mute disabled".into()));
    }
    let fresh = open_tap_inner()?;
    let mut guard = ACTIVE_TAP.lock().unwrap();
    if !super::is_active() {
        drop(guard);
        unsafe { ah_host_mute_close(fresh.handle.as_ptr()) };
        return Err(MuteError::Failed("host audio mute disabled".into()));
    }
    let prev = guard.replace(fresh);
    drop(guard);
    if let Some(extra) = prev {
        unsafe { ah_host_mute_close(extra.handle.as_ptr()) };
    }
    Ok(())
}

pub(super) fn supported() -> bool {
    objc2::available!(macos = 14.2)
}

fn identifiers() -> (CString, CString) {
    let user = unsafe { libc::getuid() };
    #[cfg(test)]
    let scope = std::process::id();
    #[cfg(not(test))]
    let scope = 0u32;
    let domain = if cfg!(test) {
        format!("app.airhand.test.{scope}")
    } else {
        "app.airhand.client".to_owned()
    };
    (
        CString::new(format!("{domain}.hostmute.{user}")).unwrap(),
        CString::new(format!(
            "{:08X}-7A3E-4C12-9F50-0000{user:08X}",
            0x0a17_b001 ^ scope
        ))
        .unwrap(),
    )
}

fn c_error(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub(super) fn cleanup_stale() -> Result<(), String> {
    if !supported() {
        return Ok(());
    }
    let (uid, uuid) = identifiers();
    let mut err = [0 as c_char; 256];
    let rc = unsafe { ah_host_mute_cleanup(uid.as_ptr(), uuid.as_ptr(), err.as_mut_ptr(), err.len()) };
    if rc < 0 {
        return Err(c_error(&err));
    }
    Ok(())
}

pub(super) fn set_enabled(on: bool) -> Result<(), MuteError> {
    if !supported() {
        return Err(MuteError::Failed("macOS 14.2+ is required".into()));
    }
    let _serial = OPEN_LOCK.lock().unwrap();
    if !on {
        let old = ACTIVE_TAP.lock().unwrap().take();
        if let Some(tap) = old {
            unsafe { ah_host_mute_close(tap.handle.as_ptr()) };
        }
        return Ok(());
    }

    let stale = {
        let mut guard = ACTIVE_TAP.lock().unwrap();
        if let Some(tap) = guard.as_ref() {
            if unsafe { ah_host_mute_is_healthy(tap.handle.as_ptr()) } != 0 {
                return Ok(());
            }
            guard.take()
        } else {
            None
        }
    };
    if let Some(old) = stale {
        unsafe { ah_host_mute_close(old.handle.as_ptr()) };
    }
    if !EVER_OPENED.load(Ordering::Acquire) && crate::host::macos::is_screen_locked() {
        tracing::info!(
            "deferring macOS host audio mute while screen is locked to avoid hidden TCC prompt"
        );
        return Err(MuteError::ScreenLocked);
    }
    let active = open_tap_inner()?;
    let mut guard = ACTIVE_TAP.lock().unwrap();
    let prev = guard.replace(active);
    drop(guard);
    if let Some(old) = prev {
        unsafe { ah_host_mute_close(old.handle.as_ptr()) };
    }
    Ok(())
}

/// 若当前处于静音被控端外放状态，从活动 CoreAudio Process Tap 读出立体声 PCM（自动转换到 48 kHz）。
/// 返回 `Some((采样率转换后的立体声交错帧是否读到, 首采样时间))`；若 Tap 已关闭或失效则返回 `None`。
pub(crate) fn read_stereo_48k(out: &mut Vec<f32>, resampler: &mut StereoResampler) -> Option<Option<Instant>> {
    const MAX_FRAMES: usize = 4096;
    let mut guard = ACTIVE_TAP.lock().unwrap();
    let tap = guard.as_ref()?;
    if unsafe { ah_host_mute_is_healthy(tap.handle.as_ptr()) } == 0 {
        let old = guard.take();
        drop(guard);
        if let Some(dead) = old {
            unsafe { ah_host_mute_close(dead.handle.as_ptr()) };
        }
        return None;
    }
    let mut raw = [0.0f32; MAX_FRAMES * 2];
    let mut age_secs = -1.0f64;
    let frames = unsafe {
        ah_host_mute_read(
            tap.handle.as_ptr(),
            raw.as_mut_ptr(),
            MAX_FRAMES as u32,
            &mut age_secs,
        )
    } as usize;
    let rate = tap.sample_rate;
    drop(guard);

    if frames == 0 {
        return Some(None);
    }
    let captured = if age_secs >= 0.0 {
        crate::host::clock::ago(age_secs)
    } else {
        Some(Instant::now())
    };
    let src = &raw[..frames * 2];
    resampler.push_stereo(src, rate, out);
    Some(captured)
}

/// 将任意采样率的立体声交错 f32 线性重采样为 `AUDIO_SAMPLE_RATE`（48 kHz）；同采样率零拷贝直通。
#[derive(Default)]
pub(crate) struct StereoResampler {
    in_rate: u32,
    prev: [f32; 2],
    has_prev: bool,
    frac: f64,
}

impl StereoResampler {
    pub(crate) fn push_stereo(&mut self, src: &[f32], in_rate: u32, out: &mut Vec<f32>) {
        if src.len() < 2 {
            return;
        }
        if in_rate == AUDIO_SAMPLE_RATE || in_rate == 0 {
            self.in_rate = in_rate;
            self.has_prev = false;
            self.frac = 0.0;
            out.extend_from_slice(src);
            return;
        }
        if self.in_rate != in_rate {
            self.in_rate = in_rate;
            self.has_prev = false;
            self.frac = 0.0;
        }
        let frames = src.len() / 2;
        let step = in_rate as f64 / AUDIO_SAMPLE_RATE as f64;
        if !self.has_prev {
            self.prev = [src[0], src[1]];
            self.has_prev = true;
            self.frac = 0.0;
        }
        // 在 [prev, src[0], src[1], ...] 上以 step 步进线性插值，索引 0 对应 prev，索引 i+1 对应 src[i]
        let mut pos = self.frac;
        let max_pos = frames as f64;
        while pos < max_pos {
            let idx = pos.floor() as usize;
            let t = (pos - idx as f64) as f32;
            let a = if idx == 0 {
                self.prev
            } else {
                let k = (idx - 1) * 2;
                [src[k], src[k + 1]]
            };
            let b = if idx < frames {
                let k = idx * 2;
                [src[k], src[k + 1]]
            } else {
                a
            };
            out.push(a[0] + (b[0] - a[0]) * t);
            out.push(a[1] + (b[1] - a[1]) * t);
            pos += step;
        }
        self.prev = [src[(frames - 1) * 2], src[(frames - 1) * 2 + 1]];
        self.frac = (pos - max_pos).max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_resampler_passthrough_and_44100_to_48000() {
        let mut rs = StereoResampler::default();
        let mut out = Vec::new();
        let src = vec![0.25, -0.25, 0.5, -0.5, 0.75, -0.75];
        rs.push_stereo(&src, AUDIO_SAMPLE_RATE, &mut out);
        assert_eq!(out, src);

        // 44.1 kHz -> 48 kHz: 4410 frames (100 ms) should yield ~4800 frames (9600 floats)
        out.clear();
        let mut s44 = Vec::with_capacity(4410 * 2);
        for i in 0..4410 {
            let v = (i as f32 / 4410.0) * 2.0 - 1.0;
            s44.push(v);
            s44.push(-v);
        }
        rs.push_stereo(&s44, 44_100, &mut out);
        let out_frames = out.len() / 2;
        assert!(
            (out_frames as isize - 4800).abs() <= 2,
            "expected ~4800 frames, got {out_frames}"
        );
    }

    /// Verifies on real macOS 14.2+ CoreAudio that `kAudioHardwarePropertyTranslatePIDToProcessObject`
    /// resolves a valid non-zero `AudioObjectID` for the current process even BEFORE any audio IO
    /// client starts, that `CATapDescription` preserves `isExclusive && processes.contains(self)`
    /// in `coreaudiod`, and that `mic::native::open()` (`AVAudioEngine` + `CATap`) subsequently
    /// starts and drains 440Hz frames without stalling.
    #[test]
    fn host_mute_tap_excludes_own_process_before_and_during_mic_engine() {
        unsafe extern "C" {
            fn ah_host_mute_probe_self_exclusion(
                uuid: *const c_char,
                error: *mut c_char,
                len: usize,
            ) -> c_int;
        }
        if !supported() {
            return;
        }
        let (_, uuid) = identifiers();
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            ah_host_mute_probe_self_exclusion(uuid.as_ptr(), err.as_mut_ptr(), err.len())
        };
        assert_eq!(rc, 1, "self-exclusion probe before mic IO failed: {}", c_error(&err));
    }
}
