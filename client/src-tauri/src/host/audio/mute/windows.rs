//! Windows 被控端外放静音后端：将系统默认播放设备临时切换到本机已安装的虚拟扬声器
//! （例如免费的 VB-Cable / VoiceMeeter / Virtual Audio Cable），使物理扬声器保持静音、
//! 同时现有 WASAPI Loopback 自动跟随新默认设备继续采集完整系统声音发给控制端。
//!
//! * 不依赖 Steam，也不自动安装第三方驱动；
//! * 按 `eConsole` / `eCommunications` 两个音频角色独立记录切换前的非虚拟播放设备，切换前先落盘；
//! * 恢复或异常自愈时按角色独立还原，若某角色还原失败且当前默认仍卡在虚拟扬声器上则保留落盘记录供下次重试，
//!   若用户已在外部手动切回物理设备则尊重用户选择，绝不强行覆盖。

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SavedDefaults {
    console: Option<String>,
    communications: Option<String>,
}

impl SavedDefaults {
    fn is_empty(&self) -> bool {
        self.console.is_none() && self.communications.is_none()
    }

    fn serialize(&self) -> String {
        let mut out = String::new();
        if let Some(c) = &self.console {
            out.push_str("console=");
            out.push_str(c);
            out.push('\n');
        }
        if let Some(m) = &self.communications {
            out.push_str("comm=");
            out.push_str(m);
            out.push('\n');
        }
        out
    }

    /// Parses tagged `console=<id>` / `comm=<id>` lines while staying backward-compatible with
    /// legacy 1–2 plain lines (`line 1 = console`, optional `line 2 = communications`).
    fn parse(raw: &str) -> Option<Self> {
        let lines: Vec<&str> = raw
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if lines.is_empty() {
            return None;
        }
        let has_tags = lines
            .iter()
            .any(|l| l.starts_with("console=") || l.starts_with("comm="));
        if has_tags {
            let mut console = None;
            let mut communications = None;
            for line in lines {
                if let Some(v) = line.strip_prefix("console=") {
                    let v = v.trim();
                    if !v.is_empty() {
                        console = Some(v.to_string());
                    }
                } else if let Some(v) = line.strip_prefix("comm=") {
                    let v = v.trim();
                    if !v.is_empty() {
                        communications = Some(v.to_string());
                    }
                }
            }
            let saved = Self {
                console,
                communications,
            };
            (!saved.is_empty()).then_some(saved)
        } else {
            let console = Some(lines[0].to_string());
            let communications = lines.get(1).map(|s| (*s).to_string());
            Some(Self {
                console,
                communications,
            })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleEndpointState {
    /// Current default endpoint for this role is a virtual speaker.
    Virtual,
    /// Current default endpoint for this role is confirmed to be a non-virtual physical device.
    NonVirtual,
    /// No active default render endpoint (e.g. virtual speaker offline) or friendly name unavailable.
    MissingOrUnknown,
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

/// Captures `eConsole` and `eCommunications` independently so a role pointing at a physical device
/// (e.g. USB headset on `eCommunications`) is still saved even if `eConsole` was already virtual.
fn capture_defaults_for_mute(
    cur_console: Option<String>,
    cur_comm: Option<String>,
    virtual_id: &str,
) -> SavedDefaults {
    SavedDefaults {
        console: cur_console.filter(|id| id != virtual_id),
        communications: cur_comm.filter(|id| id != virtual_id),
    }
}

/// Merges newly captured non-virtual defaults with any previously retained un-restored role.
fn merge_saved_for_enable(
    prior: Option<&SavedDefaults>,
    cur_console: Option<String>,
    cur_comm: Option<String>,
    virtual_id: &str,
) -> SavedDefaults {
    let captured = capture_defaults_for_mute(cur_console, cur_comm, virtual_id);
    SavedDefaults {
        console: captured
            .console
            .or_else(|| prior.and_then(|p| p.console.clone())),
        communications: captured
            .communications
            .or_else(|| prior.and_then(|p| p.communications.clone())),
    }
}

/// Evaluates restoring a single role (`eConsole` or `eCommunications`):
/// - If the user already switched this role to a non-virtual device, skips overwriting and clears it;
/// - If restoring fails AND the current default for this role is still a virtual speaker, retains
///   `saved_id` for future retry; otherwise clears it once no longer stuck on a virtual speaker.
fn evaluate_role_restore(
    saved_id: Option<&str>,
    before: RoleEndpointState,
    attempt: impl FnOnce(&str) -> Result<(), String>,
    after_failure: impl FnOnce() -> RoleEndpointState,
) -> (Option<String>, Option<String>) {
    let Some(target) = saved_id else {
        return (None, None);
    };
    if before == RoleEndpointState::NonVirtual {
        return (None, None);
    }
    match attempt(target) {
        Ok(()) => (None, None),
        Err(err) => {
            let still_virtual = after_failure() == RoleEndpointState::Virtual;
            let retained = still_virtual.then(|| target.to_string());
            (retained, Some(err))
        }
    }
}

/// Drops any saved role that the user has already manually switched to a non-virtual physical device,
/// preserving any role that is still routed to a virtual speaker or temporarily missing.
fn reconcile_saved_on_external_override(
    saved: Option<SavedDefaults>,
    console_state: RoleEndpointState,
    comm_state: RoleEndpointState,
) -> Option<SavedDefaults> {
    let mut s = saved?;
    if console_state == RoleEndpointState::NonVirtual {
        s.console = None;
    }
    if comm_state == RoleEndpointState::NonVirtual {
        s.communications = None;
    }
    (!s.is_empty()).then_some(s)
}

#[cfg(windows)]
mod win_backend {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use windows::Win32::Foundation::{
        E_NOINTERFACE, PROPERTYKEY, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
    };
    use windows::Win32::Media::Audio::{
        DEVICE_STATE_ACTIVE, ERole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        eCommunications, eConsole, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize, STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR};

    use super::{
        RoleEndpointState, SavedDefaults, evaluate_role_restore, is_virtual_speaker_name,
        merge_saved_for_enable, reconcile_saved_on_external_override,
    };
    use crate::host::audio::mute::MuteError;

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

    /// RAII guard for per-thread COM initialization. Pairs `CoUninitialize` only when
    /// `CoInitializeEx` returned `S_OK` or `S_FALSE`; tolerates already-initialized STA threads
    /// (`RPC_E_CHANGED_MODE`) without uninitializing them.
    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init_mta() -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(format!("CoInitializeEx failed: 0x{:08x}", hr.0 as u32))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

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

    // Lock hierarchy (always nested inside `mute::OP_LOCK`): `SAVED_DEFAULTS` -> `ACTIVE_VIRTUAL_ID`.
    static SAVED_DEFAULTS: Mutex<Option<SavedDefaults>> = Mutex::new(None);
    static ACTIVE_VIRTUAL_ID: Mutex<Option<String>> = Mutex::new(None);

    pub(in crate::host::audio::mute) fn supported() -> bool {
        true
    }

    fn restore_file_path() -> Option<PathBuf> {
        let dir = crate::config::path()?.parent()?.to_path_buf();
        Some(dir.join("host-audio-restore.txt"))
    }

    fn persist_restore_ids(saved: &SavedDefaults) -> Result<(), String> {
        if saved.is_empty() {
            clear_restore_file();
            return Ok(());
        }
        let path = restore_file_path()
            .ok_or_else(|| "cannot resolve host-audio-restore.txt path".to_string())?;
        std::fs::write(&path, saved.serialize()).map_err(|e| {
            tracing::warn!(path = %path.display(), "saving Windows audio restore file: {e}");
            format!("saving {}: {e}", path.display())
        })
    }

    fn clear_restore_file() {
        if let Some(path) = restore_file_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    fn read_restore_file() -> Option<SavedDefaults> {
        let path = restore_file_path()?;
        let raw = std::fs::read_to_string(path).ok()?;
        SavedDefaults::parse(&raw)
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

    unsafe fn get_default_render_id(
        enumerator: &IMMDeviceEnumerator,
        role: ERole,
    ) -> Option<String> {
        let dev = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }.ok()?;
        let id = unsafe { endpoint_id(&dev) }.ok()?;
        (!id.is_empty()).then_some(id)
    }

    unsafe fn find_virtual_speaker_id(
        enumerator: &IMMDeviceEnumerator,
    ) -> Option<(String, String)> {
        let collection =
            unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }.ok()?;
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

    unsafe fn classify_current_role(
        enumerator: &IMMDeviceEnumerator,
        role: ERole,
        known_virtual_id: Option<&str>,
    ) -> RoleEndpointState {
        let Ok(dev) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }) else {
            return RoleEndpointState::MissingOrUnknown;
        };
        let id = unsafe { endpoint_id(&dev) }.ok().filter(|s| !s.is_empty());
        if let (Some(cur_id), Some(vid)) = (id.as_deref(), known_virtual_id)
            && cur_id == vid
        {
            return RoleEndpointState::Virtual;
        }
        match unsafe { endpoint_friendly_name(&dev) } {
            Some(name) if is_virtual_speaker_name(&name) => RoleEndpointState::Virtual,
            Some(_) => RoleEndpointState::NonVirtual,
            None => {
                if known_virtual_id.is_some() && id.is_some() {
                    RoleEndpointState::NonVirtual
                } else {
                    RoleEndpointState::MissingOrUnknown
                }
            }
        }
    }

    fn restore_saved_defaults(
        guard: &mut Option<SavedDefaults>,
        saved: SavedDefaults,
        known_virtual_id: Option<&str>,
    ) -> Result<(), String> {
        let _com = match ComGuard::init_mta() {
            Ok(g) => g,
            Err(e) => {
                *guard = (!saved.is_empty()).then_some(saved);
                return Err(e);
            }
        };
        let enumerator: IMMDeviceEnumerator =
            match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(en) => en,
                Err(e) => {
                    *guard = (!saved.is_empty()).then_some(saved);
                    return Err(format!(
                        "MMDeviceEnumerator failed: 0x{:08x}",
                        e.code().0 as u32
                    ));
                }
            };
        let policy = match unsafe { PolicyConfig::create() } {
            Ok(p) => p,
            Err(e) => {
                *guard = (!saved.is_empty()).then_some(saved);
                return Err(format!(
                    "CoCreateInstance(IPolicyConfig): 0x{:08x}",
                    e.code().0 as u32
                ));
            }
        };

        let console_before =
            unsafe { classify_current_role(&enumerator, eConsole, known_virtual_id) };
        let (rem_console, err_console) = evaluate_role_restore(
            saved.console.as_deref(),
            console_before,
            |target| unsafe {
                policy.set_default_endpoint(target, eConsole).map_err(|e| {
                    format!(
                        "restore eConsole audio endpoint: 0x{:08x}",
                        e.code().0 as u32
                    )
                })
            },
            || unsafe { classify_current_role(&enumerator, eConsole, known_virtual_id) },
        );

        let comm_before =
            unsafe { classify_current_role(&enumerator, eCommunications, known_virtual_id) };
        let (rem_comm, err_comm) = evaluate_role_restore(
            saved.communications.as_deref(),
            comm_before,
            |target| unsafe {
                policy
                    .set_default_endpoint(target, eCommunications)
                    .map_err(|e| {
                        format!(
                            "restore eCommunications audio endpoint: 0x{:08x}",
                            e.code().0 as u32
                        )
                    })
            },
            || unsafe { classify_current_role(&enumerator, eCommunications, known_virtual_id) },
        );

        let remaining = SavedDefaults {
            console: rem_console,
            communications: rem_comm,
        };
        if remaining.is_empty() {
            *guard = None;
            clear_restore_file();
        } else {
            let _ = persist_restore_ids(&remaining);
            *guard = Some(remaining);
        }

        let mut errors = Vec::new();
        if let Some(e) = err_console {
            errors.push(e);
        }
        if let Some(e) = err_comm {
            errors.push(e);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub(in crate::host::audio::mute) fn cleanup_stale() -> Result<(), String> {
        let mut guard = SAVED_DEFAULTS.lock().unwrap();
        let known_vid = ACTIVE_VIRTUAL_ID.lock().unwrap().take();
        let Some(saved) = guard.take().or_else(read_restore_file) else {
            return Ok(());
        };
        tracing::info!(
            console = ?saved.console,
            communications = ?saved.communications,
            "restoring Windows default audio output left over from previous host-mute session"
        );
        restore_saved_defaults(&mut guard, saved, known_vid.as_deref())
    }

    pub(in crate::host::audio::mute) fn check_still_active() -> bool {
        let mut guard = SAVED_DEFAULTS.lock().unwrap();
        let Some(vid) = ACTIVE_VIRTUAL_ID.lock().unwrap().clone() else {
            return false;
        };
        let Ok(_com) = ComGuard::init_mta() else {
            return true;
        };
        let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
            (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
        else {
            return true;
        };
        let cur_console = unsafe { get_default_render_id(&enumerator, eConsole) };
        let cur_comm = unsafe { get_default_render_id(&enumerator, eCommunications) };
        if cur_console.as_deref() == Some(vid.as_str())
            && cur_comm.as_deref() == Some(vid.as_str())
        {
            return true;
        }

        *ACTIVE_VIRTUAL_ID.lock().unwrap() = None;
        let console_state = unsafe { classify_current_role(&enumerator, eConsole, Some(&vid)) };
        let comm_state = unsafe { classify_current_role(&enumerator, eCommunications, Some(&vid)) };
        let prior = guard.take().or_else(read_restore_file);
        match reconcile_saved_on_external_override(prior, console_state, comm_state) {
            Some(remaining) => {
                let _ = persist_restore_ids(&remaining);
                *guard = Some(remaining);
            }
            None => {
                *guard = None;
                clear_restore_file();
            }
        }
        false
    }

    pub(in crate::host::audio::mute) fn set_enabled(on: bool) -> Result<(), MuteError> {
        let mut guard = SAVED_DEFAULTS.lock().unwrap();
        if !on {
            let known_vid = ACTIVE_VIRTUAL_ID.lock().unwrap().take();
            let Some(saved) = guard.take().or_else(read_restore_file) else {
                clear_restore_file();
                return Ok(());
            };
            let log_saved = saved.clone();
            restore_saved_defaults(&mut guard, saved, known_vid.as_deref())
                .map_err(MuteError::Failed)?;
            tracing::info!(
                console = ?log_saved.console,
                communications = ?log_saved.communications,
                "restored Windows default audio output"
            );
            return Ok(());
        }

        let _com = ComGuard::init_mta().map_err(MuteError::Failed)?;
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| {
                MuteError::Failed(format!(
                    "MMDeviceEnumerator failed: 0x{:08x}",
                    e.code().0 as u32
                ))
            })?;
        let Some((virtual_id, virtual_name)) = (unsafe { find_virtual_speaker_id(&enumerator) })
        else {
            return Err(MuteError::NeedsVirtualAudio);
        };
        let cur_console = unsafe { get_default_render_id(&enumerator, eConsole) };
        let cur_comm = unsafe { get_default_render_id(&enumerator, eCommunications) };
        if ACTIVE_VIRTUAL_ID.lock().unwrap().as_deref() == Some(virtual_id.as_str())
            && cur_console.as_deref() == Some(virtual_id.as_str())
            && cur_comm.as_deref() == Some(virtual_id.as_str())
        {
            return Ok(());
        }

        let prior = guard.clone().or_else(read_restore_file);
        let saved = merge_saved_for_enable(
            prior.as_ref(),
            cur_console.clone(),
            cur_comm.clone(),
            &virtual_id,
        );
        let policy = unsafe { PolicyConfig::create() }.map_err(|e| {
            MuteError::Failed(format!(
                "IPolicyConfig failed: 0x{:08x}",
                e.code().0 as u32
            ))
        })?;
        if !saved.is_empty() {
            persist_restore_ids(&saved).map_err(MuteError::Failed)?;
        }
        if let Err(e) = unsafe { policy.set_default_endpoint(&virtual_id, eConsole) } {
            match prior.filter(|p| !p.is_empty()) {
                Some(p) => {
                    let _ = persist_restore_ids(&p);
                    *guard = Some(p);
                }
                None => {
                    *guard = None;
                    clear_restore_file();
                }
            }
            return Err(MuteError::Failed(format!(
                "SetDefaultEndpoint(eConsole) failed: 0x{:08x}",
                e.code().0 as u32
            )));
        }
        if let Err(e) = unsafe { policy.set_default_endpoint(&virtual_id, eCommunications) } {
            let mut rollback_stuck = false;
            if cur_console.as_deref() != Some(virtual_id.as_str())
                && let Some(ref orig_console) = saved.console
            {
                rollback_stuck = unsafe { policy.set_default_endpoint(orig_console, eConsole) }.is_err();
            }
            let keep = SavedDefaults {
                console: if rollback_stuck {
                    saved.console
                } else {
                    prior.as_ref().and_then(|p| p.console.clone())
                },
                communications: prior.as_ref().and_then(|p| p.communications.clone()),
            };
            if keep.is_empty() {
                *guard = None;
                clear_restore_file();
            } else {
                let _ = persist_restore_ids(&keep);
                *guard = Some(keep);
            }
            *ACTIVE_VIRTUAL_ID.lock().unwrap() = None;
            return Err(MuteError::Failed(format!(
                "SetDefaultEndpoint(eCommunications) failed: 0x{:08x}",
                e.code().0 as u32
            )));
        }
        *guard = (!saved.is_empty()).then_some(saved);
        *ACTIVE_VIRTUAL_ID.lock().unwrap() = Some(virtual_id);
        tracing::info!(
            device = %virtual_name,
            "Windows host audio mute active (routed to virtual speaker)"
        );
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) use win_backend::PolicyConfig;
#[cfg(windows)]
pub(super) use win_backend::{check_still_active, cleanup_stale, set_enabled, supported};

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

    #[test]
    fn tagged_and_legacy_restore_file_serialization_roundtrips() {
        let both = SavedDefaults {
            console: Some("{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}".into()),
            communications: Some("{0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}".into()),
        };
        assert_eq!(
            both.serialize(),
            "console={0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}\ncomm={0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}\n"
        );
        assert_eq!(SavedDefaults::parse(&both.serialize()), Some(both.clone()));

        // Independent communications-only save (when eConsole was already a virtual speaker)
        // must round-trip without misassigning `communications` into `console`.
        let comm_only = SavedDefaults {
            console: None,
            communications: Some("{0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}".into()),
        };
        assert_eq!(
            comm_only.serialize(),
            "comm={0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}\n"
        );
        assert_eq!(SavedDefaults::parse(&comm_only.serialize()), Some(comm_only));

        // Backward-compatible legacy 1-line and 2-line plain files from older builds.
        assert_eq!(
            SavedDefaults::parse("{0.0.0.00000000}.{aaaa}\n"),
            Some(SavedDefaults {
                console: Some("{0.0.0.00000000}.{aaaa}".into()),
                communications: None,
            })
        );
        assert_eq!(
            SavedDefaults::parse("\n  {0.0.0.00000000}.{aaaa} \r\n {0.0.0.00000000}.{bbbb} \n"),
            Some(SavedDefaults {
                console: Some("{0.0.0.00000000}.{aaaa}".into()),
                communications: Some("{0.0.0.00000000}.{bbbb}".into()),
            })
        );
        assert_eq!(SavedDefaults::parse("   \n\t\n"), None);
        assert!(SavedDefaults::default().is_empty());
    }

    #[test]
    fn captures_console_and_communications_independently_and_merges_retained_roles() {
        let vid = "{0.0.0.00000000}.{virtual-cable}";
        let usb_headset = "{0.0.0.00000000}.{usb-headset}";
        let realtek = "{0.0.0.00000000}.{realtek-speakers}";

        // eConsole already virtual, eCommunications on USB headset -> communications MUST still be saved.
        let saved = capture_defaults_for_mute(
            Some(vid.into()),
            Some(usb_headset.into()),
            vid,
        );
        assert_eq!(saved.console, None);
        assert_eq!(saved.communications.as_deref(), Some(usb_headset));
        assert!(!saved.is_empty());

        // Re-enabling when eConsole was manually changed to Realtek while eCommunications remained
        // on virtual speaker preserves the prior retained USB headset for eCommunications.
        let merged = merge_saved_for_enable(
            Some(&saved),
            Some(realtek.into()),
            Some(vid.into()),
            vid,
        );
        assert_eq!(merged.console.as_deref(), Some(realtek));
        assert_eq!(merged.communications.as_deref(), Some(usb_headset));
    }

    #[test]
    fn per_role_restore_retains_only_failed_roles_still_on_virtual_speaker() {
        // Failed restore while still on virtual speaker -> retain saved role for retry.
        let (ret, err) = evaluate_role_restore(
            Some("realtek"),
            RoleEndpointState::Virtual,
            |_| Err("0x80070490".into()),
            || RoleEndpointState::Virtual,
        );
        assert_eq!(ret.as_deref(), Some("realtek"));
        assert_eq!(err.as_deref(), Some("0x80070490"));

        // User already manually switched role to a physical non-virtual device -> preserve manual
        // choice without calling SetDefaultEndpoint or retaining stale restore state.
        let mut called = false;
        let (ret, err) = evaluate_role_restore(
            Some("realtek"),
            RoleEndpointState::NonVirtual,
            |_| {
                called = true;
                Ok(())
            },
            || RoleEndpointState::NonVirtual,
        );
        assert!(!called);
        assert_eq!(ret, None);
        assert_eq!(err, None);

        // Failed restore after virtual speaker disappeared -> report error but do not trap file forever.
        let (ret, err) = evaluate_role_restore(
            Some("realtek"),
            RoleEndpointState::MissingOrUnknown,
            |_| Err("endpoint missing".into()),
            || RoleEndpointState::MissingOrUnknown,
        );
        assert_eq!(ret, None);
        assert!(err.is_some());
    }

    #[test]
    fn external_override_drops_only_roles_already_on_non_virtual_devices() {
        let initial = Some(SavedDefaults {
            console: Some("realtek".into()),
            communications: Some("headset".into()),
        });

        // User switched both roles to Bluetooth headphones -> drop entire restore file.
        assert_eq!(
            reconcile_saved_on_external_override(
                initial.clone(),
                RoleEndpointState::NonVirtual,
                RoleEndpointState::NonVirtual,
            ),
            None
        );

        // User switched only eConsole via mmsys.cpl while eCommunications stayed on virtual cable ->
        // drop console (preserving user's eConsole choice) and keep communications for cleanup.
        assert_eq!(
            reconcile_saved_on_external_override(
                initial,
                RoleEndpointState::NonVirtual,
                RoleEndpointState::Virtual,
            ),
            Some(SavedDefaults {
                console: None,
                communications: Some("headset".into()),
            })
        );
    }
}
