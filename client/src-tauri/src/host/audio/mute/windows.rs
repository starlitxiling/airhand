//! Windows 被控端外放静音后端：将系统默认播放设备临时切换到本机已安装的虚拟扬声器
//! （例如免费的 VB-Cable / VoiceMeeter / Virtual Audio Cable），使物理扬声器保持静音、
//! 同时现有 WASAPI Loopback 自动跟随新默认设备继续采集完整系统声音发给控制端。
//!
//! * 不依赖 Steam，也不自动安装第三方驱动；
//! * 切换前将原默认设备 ID 落盘，异常断电或进程崩溃后重启 Airhand 时自动恢复原物理扬声器。

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;

use windows::Win32::Foundation::{E_NOINTERFACE, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, ERole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    eCommunications, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR};

use super::MuteError;

/// `PKEY_Device_FriendlyName`（避免引入额外的 FunctionDiscovery feature）
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// Undocumented COM interfaces for switching the Windows default audio endpoint:
/// - `CLSID_PolicyConfigVistaClient` + `IID_IPolicyConfigVista` (`SetDefaultEndpoint` at vtable slot 12).
/// - `CLSID_PolicyConfigClient` + `IID_IPolicyConfig` (`SetDefaultEndpoint` at vtable slot 13).
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
const CLSID_POLICY_CONFIG_VISTA_CLIENT: GUID =
    GUID::from_u128(0x294935ce_f637_4e7c_a41b_ab255460b862);
const IID_IPOLICY_CONFIG_VISTA: GUID = GUID::from_u128(0x568b9108_44bf_40b4_9006_86afe5b5a620);

enum PolicyConfigKind {
    Win7,
    Vista,
}

pub(crate) struct PolicyConfig {
    raw: IUnknown,
    kind: PolicyConfigKind,
}

#[repr(C)]
struct IPolicyConfigVtbl {
    base: windows::core::IUnknown_Vtbl,
    // Slots 3..=12: GetMixFormat..SetPropertyValue (includes ResetDeviceFormat at slot 5).
    _pad: [*const c_void; 10],
    // Slot 13: SetDefaultEndpoint(PCWSTR wszDeviceId, ERole role) -> HRESULT.
    set_default_endpoint:
        unsafe extern "system" fn(this: *mut c_void, device_id: PCWSTR, role: ERole) -> HRESULT,
}

#[repr(C)]
struct IPolicyConfigVistaVtbl {
    base: windows::core::IUnknown_Vtbl,
    // Slots 3..=11: GetMixFormat..SetPropertyValue (no ResetDeviceFormat).
    _pad: [*const c_void; 9],
    // Slot 12: SetDefaultEndpoint(PCWSTR wszDeviceId, ERole role) -> HRESULT.
    set_default_endpoint:
        unsafe extern "system" fn(this: *mut c_void, device_id: PCWSTR, role: ERole) -> HRESULT,
}

impl PolicyConfig {
    unsafe fn create_interface(
        clsid: &GUID,
        iid: &GUID,
        kind: PolicyConfigKind,
    ) -> windows::core::Result<Self> {
        let unknown: IUnknown = unsafe { CoCreateInstance(clsid, None, CLSCTX_INPROC_SERVER)? };
        let mut raw: *mut c_void = std::ptr::null_mut();
        unsafe { unknown.query(iid, &mut raw) }.ok()?;
        if raw.is_null() {
            return Err(windows::core::Error::from(E_NOINTERFACE));
        }
        Ok(Self {
            raw: unsafe { IUnknown::from_raw(raw) },
            kind,
        })
    }

    pub(crate) unsafe fn create() -> windows::core::Result<Self> {
        // Prefer IPolicyConfigVista (verified S_OK on Windows 11 25H2 for both user and SYSTEM);
        // fall back to Win7 IPolicyConfig if needed, logging the primary failure code.
        match unsafe {
            Self::create_interface(
                &CLSID_POLICY_CONFIG_VISTA_CLIENT,
                &IID_IPOLICY_CONFIG_VISTA,
                PolicyConfigKind::Vista,
            )
        } {
            Ok(p) => Ok(p),
            Err(vista_err) => {
                tracing::debug!(
                    vista_hr = format!("0x{:08x}", vista_err.code().0 as u32),
                    "IPolicyConfigVista creation failed; falling back to IPolicyConfig"
                );
                unsafe {
                    Self::create_interface(
                        &CLSID_POLICY_CONFIG_CLIENT,
                        &IID_IPOLICY_CONFIG,
                        PolicyConfigKind::Win7,
                    )
                }
            }
        }
    }

    pub(crate) unsafe fn set_default_endpoint(
        &self,
        device_id: &str,
        role: ERole,
    ) -> windows::core::Result<()> {
        let wide = HSTRING::from(device_id);
        let raw = self.raw.as_raw();
        let hr = match self.kind {
            PolicyConfigKind::Win7 => {
                let vtbl = unsafe { *(raw as *const *const IPolicyConfigVtbl) };
                unsafe { ((*vtbl).set_default_endpoint)(raw, PCWSTR(wide.as_ptr()), role) }
            }
            PolicyConfigKind::Vista => {
                let vtbl = unsafe { *(raw as *const *const IPolicyConfigVistaVtbl) };
                unsafe { ((*vtbl).set_default_endpoint)(raw, PCWSTR(wide.as_ptr()), role) }
            }
        };
        hr.ok()
    }
}

#[derive(Debug, Clone)]
struct SavedDefaults {
    console: String,
    communications: Option<String>,
}

static SAVED_DEFAULTS: Mutex<Option<SavedDefaults>> = Mutex::new(None);

pub(super) fn supported() -> bool {
    true
}

/// 识别常见虚拟扬声器（不含麦克风/录音端，也不强绑 Steam）。
fn is_virtual_speaker_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("microphone")
        || lower.contains("mic ")
        || lower.ends_with(" mic")
        || lower.contains("cable output")
    {
        return false;
    }
    const PATTERNS: &[&str] = &[
        "cable input",
        "vb-audio",
        "voicemeeter",
        "virtual audio cable",
        "virtual audio",
        "virtual speaker",
        "uu virtual",
        "parsec virtual",
        "virtual desktop audio",
        "blackhole",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

fn restore_file_path() -> Option<PathBuf> {
    let dir = crate::config::path()?.parent()?.to_path_buf();
    Some(dir.join("host-audio-restore.txt"))
}

fn persist_restore_ids(saved: &SavedDefaults) {
    let Some(path) = restore_file_path() else {
        return;
    };
    let mut content = format!("{}\n", saved.console);
    if let Some(comm) = &saved.communications {
        content.push_str(comm);
        content.push('\n');
    }
    if let Err(e) = std::fs::write(&path, content) {
        tracing::warn!(path = %path.display(), "saving Windows audio restore file: {e}");
    }
}

fn clear_restore_file() {
    if let Some(path) = restore_file_path() {
        let _ = std::fs::remove_file(path);
    }
}

fn read_restore_file() -> Option<SavedDefaults> {
    let path = restore_file_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let mut lines = raw.lines().map(str::trim).filter(|s| !s.is_empty());
    let console = lines.next()?.to_string();
    let communications = lines.next().map(str::to_string);
    Some(SavedDefaults {
        console,
        communications,
    })
}

unsafe fn endpoint_id(device: &IMMDevice) -> windows::core::Result<String> {
    let raw: PWSTR = unsafe { device.GetId()? };
    let s = unsafe { raw.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(s)
}

unsafe fn string_prop(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let mut v = store.GetValue(key).ok()?;
        let s = (v.Anonymous.Anonymous.vt == VT_LPWSTR)
            .then(|| v.Anonymous.Anonymous.Anonymous.pwszVal.to_string().ok())
            .flatten();
        let _ = PropVariantClear(&mut v);
        s
    }
}

unsafe fn endpoint_friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    unsafe { string_prop(&store, &PKEY_DEVICE_FRIENDLY_NAME) }
}

unsafe fn get_default_render_id(enumerator: &IMMDeviceEnumerator, role: ERole) -> Option<String> {
    let dev = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }.ok()?;
    let id = unsafe { endpoint_id(&dev) }.ok()?;
    (!id.is_empty()).then_some(id)
}

unsafe fn find_virtual_speaker_id(enumerator: &IMMDeviceEnumerator) -> Option<(String, String)> {
    let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }.ok()?;
    let count = unsafe { collection.GetCount() }.ok()?;
    for i in 0..count {
        let Ok(dev) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Some(name) = (unsafe { endpoint_friendly_name(&dev) }) else {
            continue;
        };
        if !is_virtual_speaker_name(&name) {
            continue;
        }
        if let Ok(id) = unsafe { endpoint_id(&dev) }
            && !id.is_empty()
        {
            return Some((id, name));
        }
    }
    None
}

fn apply_defaults(saved: &SavedDefaults) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let policy = PolicyConfig::create()
            .map_err(|e| format!("CoCreateInstance(IPolicyConfig): 0x{:08x}", e.code().0 as u32))?;
        policy
            .set_default_endpoint(&saved.console, eConsole)
            .map_err(|e| format!("restore eConsole audio endpoint: 0x{:08x}", e.code().0 as u32))?;
        if let Some(comm) = &saved.communications {
            let _ = policy.set_default_endpoint(comm, eCommunications);
        }
    }
    Ok(())
}

pub(super) fn cleanup_stale() -> Result<(), String> {
    let Some(saved) = read_restore_file() else {
        return Ok(());
    };
    tracing::info!(
        endpoint = %saved.console,
        "restoring Windows default audio output left over from previous host-mute session"
    );
    let res = apply_defaults(&saved);
    clear_restore_file();
    res
}

pub(super) fn set_enabled(on: bool) -> Result<(), MuteError> {
    if !on {
        let saved = SAVED_DEFAULTS.lock().unwrap().take().or_else(read_restore_file);
        clear_restore_file();
        if let Some(saved) = saved {
            apply_defaults(&saved).map_err(MuteError::Failed)?;
            tracing::info!(endpoint = %saved.console, "restored Windows default audio output");
        }
        return Ok(());
    }

    let mut guard = SAVED_DEFAULTS.lock().unwrap();
    if guard.is_some() {
        return Ok(());
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| {
                MuteError::Failed(format!(
                    "MMDeviceEnumerator failed: 0x{:08x}",
                    e.code().0 as u32
                ))
            })?;
        let Some((virtual_id, virtual_name)) = find_virtual_speaker_id(&enumerator) else {
            return Err(MuteError::NeedsVirtualAudio);
        };
        let cur_console = get_default_render_id(&enumerator, eConsole);
        let cur_comm = get_default_render_id(&enumerator, eCommunications);
        // 若系统当前默认输出已经就是这个虚拟扬声器，则无需覆盖原设备记录
        let saved = cur_console
            .filter(|id| id != &virtual_id)
            .map(|console| SavedDefaults {
                console,
                communications: cur_comm.filter(|id| id != &virtual_id),
            });
        let policy = PolicyConfig::create().map_err(|e| {
            MuteError::Failed(format!(
                "IPolicyConfig failed: 0x{:08x}",
                e.code().0 as u32
            ))
        })?;
        if let Some(ref s) = saved {
            persist_restore_ids(s);
        }
        if let Err(e) = policy.set_default_endpoint(&virtual_id, eConsole) {
            clear_restore_file();
            return Err(MuteError::Failed(format!(
                "SetDefaultEndpoint(eConsole) failed: 0x{:08x}",
                e.code().0 as u32
            )));
        }
        let _ = policy.set_default_endpoint(&virtual_id, eCommunications);
        *guard = saved;
        tracing::info!(
            device = %virtual_name,
            "Windows host audio mute active (routed to virtual speaker)"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_common_virtual_speakers_and_excludes_physical_and_mics() {
        assert!(is_virtual_speaker_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_virtual_speaker_name("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"));
        assert!(is_virtual_speaker_name("Line 1 (Virtual Audio Cable)"));
        assert!(is_virtual_speaker_name("UU Virtual Audio Device"));
        assert!(!is_virtual_speaker_name("Speakers (Realtek(R) Audio)"));
        assert!(!is_virtual_speaker_name("Arctis Nova 7"));
        assert!(!is_virtual_speaker_name("Steam Streaming Microphone"));
        assert!(!is_virtual_speaker_name("CABLE Output (VB-Audio Virtual Cable)"));
    }
}
