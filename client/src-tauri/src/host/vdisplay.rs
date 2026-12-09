//! 被控端按需虚拟扩展显示器（Virtual Display）：
//!
//! * **macOS**：通过 `CoreGraphics.framework` 的 `CGVirtualDisplay` 用户态接口按需创建 Retina HiDPI（`@2x`）
//!   或 `1:1` 虚拟扩展显示器，无需第三方驱动，会话结束（[`SessionVirtualDisplay`] 释放）时自动卸载；
//! * **Windows**：通过微软用户态间接显示驱动框架（`IddCx` / `Virtual-Display-Driver` `MttVDD`）与
//!   `SwDeviceCreate` 按需创建与句柄生命周期绑定的虚拟扩展显示器，平时桌面零幽灵屏幕，会话断开或进程退出时自动拔出恢复；
//! * **其它平台**：按平台能力回报 [`VirtualDisplayState::Unsupported`]，保持协议一致。

use airhand_proto::tools::{VirtualDisplayReply, VirtualDisplayReq, VirtualDisplayState};

#[cfg(windows)]
pub fn stage_windows_driver() {
    if let Err(e) = win::ensure_driver_staged() {
        tracing::warn!("can't pre-stage Windows IddCx virtual display driver: {e}");
    }
}

#[cfg(windows)]
pub fn cleanup_windows_driver() {
    if std::env::var_os("AIRHAND_UPGRADE").as_deref() != Some(std::ffi::OsStr::new("1")) {
        win::cleanup_runtime_config();
    }
}

pub struct SessionVirtualDisplay {
    session_id: u64,
    #[cfg(target_os = "macos")]
    active: Option<macos::VirtualScreen>,
    #[cfg(windows)]
    active: Option<win::VirtualScreen>,
}

impl SessionVirtualDisplay {
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            #[cfg(target_os = "macos")]
            active: None,
            #[cfg(windows)]
            active: None,
        }
    }

    pub fn initial_reply(&self) -> VirtualDisplayReply {
        let _ = self.session_id;
        #[cfg(target_os = "macos")]
        {
            if macos::is_supported() {
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: true,
                    detail: None,
                };
            }
        }
        #[cfg(windows)]
        {
            if win::is_supported() {
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: false,
                    detail: None,
                };
            }
        }
        VirtualDisplayReply {
            state: VirtualDisplayState::Unsupported,
            display_index: None,
            width: 0,
            height: 0,
            hi_dpi: false,
            detail: None,
        }
    }

    pub fn configure(&mut self, req: &VirtualDisplayReq) -> VirtualDisplayReply {
        #[cfg(target_os = "macos")]
        {
            if !macos::is_supported() {
                return self.initial_reply();
            }
            if !req.enabled {
                self.active = None;
                macos::wait_display_gone();
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: req.hi_dpi,
                    detail: None,
                };
            }
            // 先卸下旧虚拟屏，再按新尺寸创建，确保窗口系统刷新模式列表
            self.active = None;
            match macos::VirtualScreen::create(self.session_id, req) {
                Ok((screen, idx)) => {
                    let reply = VirtualDisplayReply {
                        state: VirtualDisplayState::Active,
                        display_index: idx,
                        width: screen.width,
                        height: screen.height,
                        hi_dpi: screen.hi_dpi,
                        detail: None,
                    };
                    self.active = Some(screen);
                    reply
                }
                Err(detail) => VirtualDisplayReply {
                    state: VirtualDisplayState::Failed,
                    display_index: None,
                    width: req.width,
                    height: req.height,
                    hi_dpi: req.hi_dpi,
                    detail: Some(detail),
                },
            }
        }
        #[cfg(windows)]
        {
            if !win::is_supported() {
                return self.initial_reply();
            }
            if !req.enabled {
                self.active = None;
                win::wait_display_gone();
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: false,
                    detail: None,
                };
            }
            self.active = None;
            win::wait_display_gone();
            match win::VirtualScreen::create(self.session_id, req) {
                Ok((screen, idx)) => {
                    let reply = VirtualDisplayReply {
                        state: VirtualDisplayState::Active,
                        display_index: idx,
                        width: screen.width,
                        height: screen.height,
                        hi_dpi: false,
                        detail: None,
                    };
                    self.active = Some(screen);
                    reply
                }
                Err(detail) => VirtualDisplayReply {
                    state: VirtualDisplayState::Failed,
                    display_index: None,
                    width: req.width,
                    height: req.height,
                    hi_dpi: false,
                    detail: Some(detail),
                },
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = req;
            VirtualDisplayReply {
                state: VirtualDisplayState::Unsupported,
                display_index: None,
                width: 0,
                height: 0,
                hi_dpi: false,
                detail: Some("Virtual display creation requires a macOS or Windows host".into()),
            }
        }
    }

    pub fn clear(&mut self) -> bool {
        #[cfg(any(target_os = "macos", windows))]
        {
            if self.active.take().is_some() {
                return true;
            }
        }
        false
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CStr;
    use std::time::{Duration, Instant};

    use airhand_proto::tools::VirtualDisplayReq;
    use dispatch2::DispatchQueue;
    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_core_foundation::{CGPoint, CGSize};
    use objc2_foundation::{NSArray, NSString};

    pub struct VirtualScreen {
        _display: Retained<AnyObject>,
        pub _display_id: u32,
        pub width: u32,
        pub height: u32,
        pub hi_dpi: bool,
    }

    // CoreGraphics 虚拟显示器对象由会话独占持有，仅在会话串行请求中创建与释放
    unsafe impl Send for VirtualScreen {}

    fn cls(name: &CStr) -> Option<&'static AnyClass> {
        AnyClass::get(name)
    }

    pub fn is_supported() -> bool {
        cls(c"CGVirtualDisplay").is_some()
            && cls(c"CGVirtualDisplayDescriptor").is_some()
            && cls(c"CGVirtualDisplayMode").is_some()
            && cls(c"CGVirtualDisplaySettings").is_some()
    }

    pub fn wait_display_gone() {
        std::thread::sleep(Duration::from_millis(120));
    }

    impl VirtualScreen {
        pub fn create(
            session_id: u64,
            req: &VirtualDisplayReq,
        ) -> Result<(Self, Option<u8>), String> {
            let logical_w = req.width.clamp(640, 5120) & !1;
            let logical_h = req.height.clamp(480, 3200) & !1;
            let use_hidpi = req.hi_dpi && logical_w <= 3840 && logical_h <= 2400;
            let scale = if use_hidpi { 2 } else { 1 };
            let max_w = logical_w * scale;
            let max_h = logical_h * scale;
            let hz = f64::from(if req.refresh_hz == 0 {
                60
            } else {
                req.refresh_hz.clamp(24, 120)
            });

            let (display, display_id) = autoreleasepool(|_| -> Result<(Retained<AnyObject>, u32), String> {
                let desc_cls = cls(c"CGVirtualDisplayDescriptor")
                    .ok_or_else(|| "CGVirtualDisplayDescriptor unavailable".to_string())?;
                let mode_cls = cls(c"CGVirtualDisplayMode")
                    .ok_or_else(|| "CGVirtualDisplayMode unavailable".to_string())?;
                let settings_cls = cls(c"CGVirtualDisplaySettings")
                    .ok_or_else(|| "CGVirtualDisplaySettings unavailable".to_string())?;
                let disp_cls = cls(c"CGVirtualDisplay")
                    .ok_or_else(|| "CGVirtualDisplay unavailable".to_string())?;

                unsafe {
                    let desc: Option<Retained<AnyObject>> = msg_send![desc_cls, new];
                    let desc = desc.ok_or_else(|| "failed to allocate descriptor".to_string())?;
                    let name = NSString::from_str("Airhand Secondary Display");
                    let _: () = msg_send![&desc, setName: &*name];
                    let _: () = msg_send![&desc, setMaxPixelsWide: max_w];
                    let _: () = msg_send![&desc, setMaxPixelsHigh: max_h];
                    let mm = CGSize {
                        width: (f64::from(logical_w) * 0.18).max(200.0),
                        height: (f64::from(logical_h) * 0.18).max(130.0),
                    };
                    let _: () = msg_send![&desc, setSizeInMillimeters: mm];
                    let _: () = msg_send![&desc, setVendorID: 0x4148u32];
                    let _: () = msg_send![&desc, setProductID: 0x0400u32];
                    let _: () = msg_send![&desc, setSerialNum: (session_id as u32).max(1)];
                    // 标准 sRGB / Display P3 兼容色度坐标
                    let _: () = msg_send![&desc, setRedPrimary: CGPoint { x: 0.6400, y: 0.3300 }];
                    let _: () = msg_send![&desc, setGreenPrimary: CGPoint { x: 0.3000, y: 0.6000 }];
                    let _: () = msg_send![&desc, setBluePrimary: CGPoint { x: 0.1500, y: 0.0600 }];
                    let _: () = msg_send![&desc, setWhitePoint: CGPoint { x: 0.3127, y: 0.3290 }];
                    let main_q = DispatchQueue::main();
                    let q_ptr: *const DispatchQueue = main_q;
                    let q_obj: *const AnyObject = q_ptr.cast();
                    let _: () = msg_send![&desc, setDispatchQueue: q_obj];

                    let m1_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
                    let m1_raw: *mut AnyObject = msg_send![
                        m1_alloc,
                        initWithWidth: logical_w,
                        height: logical_h,
                        refreshRate: hz
                    ];
                    let m1 = Retained::from_raw(m1_raw)
                        .ok_or_else(|| "failed to create logical display mode".to_string())?;

                    let modes_vec: Vec<Retained<AnyObject>> = if use_hidpi {
                        let m2_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
                        let m2_raw: *mut AnyObject = msg_send![
                            m2_alloc,
                            initWithWidth: max_w,
                            height: max_h,
                            refreshRate: hz
                        ];
                        if let Some(m2) = Retained::from_raw(m2_raw) {
                            vec![m1, m2]
                        } else {
                            vec![m1]
                        }
                    } else {
                        vec![m1]
                    };
                    let refs: Vec<&AnyObject> = modes_vec.iter().map(|r| &**r).collect();
                    let modes_arr = NSArray::from_slice(&refs);

                    let settings: Option<Retained<AnyObject>> = msg_send![settings_cls, new];
                    let settings =
                        settings.ok_or_else(|| "failed to allocate display settings".to_string())?;
                    let hidpi_flag: u32 = if use_hidpi { 1 } else { 0 };
                    let _: () = msg_send![&settings, setHiDPI: hidpi_flag];
                    let _: () = msg_send![&settings, setModes: &*modes_arr];

                    let disp_alloc: *mut AnyObject = msg_send![disp_cls, alloc];
                    let disp_raw: *mut AnyObject =
                        msg_send![disp_alloc, initWithDescriptor: &*desc];
                    let disp = Retained::from_raw(disp_raw)
                        .ok_or_else(|| "CGVirtualDisplay initWithDescriptor returned nil".to_string())?;
                    let applied: bool = msg_send![&disp, applySettings: &*settings];
                    if !applied {
                        return Err("CGVirtualDisplay applySettings returned false".into());
                    }
                    let display_id: u32 = msg_send![&disp, displayID];
                    if display_id == 0 {
                        return Err("CGVirtualDisplay returned displayID 0".into());
                    }
                    Ok((disp, display_id))
                }
            })?;

            // 等待 WindowServer 将新虚拟屏登记进 CGGetActiveDisplayList 并返回其对应序号
            let deadline = Instant::now() + Duration::from_millis(1800);
            let mut found_idx = None;
            while Instant::now() < deadline {
                let list = crate::host::macos::displays();
                if let Some(pos) = list.iter().position(|d| d.id == display_id) {
                    found_idx = u8::try_from(pos).ok();
                    break;
                }
                std::thread::sleep(Duration::from_millis(45));
            }

            Ok((
                Self {
                    _display: display,
                    _display_id: display_id,
                    width: logical_w,
                    height: logical_h,
                    hi_dpi: use_hidpi,
                },
                found_idx,
            ))
        }
    }
}

#[cfg(windows)]
mod win {
    use std::collections::HashSet;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use airhand_proto::tools::VirtualDisplayReq;
    use windows::Win32::Devices::Enumeration::Pnp::{
        HSWDEVICE, SW_DEVICE_CREATE_INFO, SWDeviceCapabilitiesDriverRequired,
        SWDeviceCapabilitiesRemovable, SWDeviceCapabilitiesSilentInstall, SwDeviceClose,
        SwDeviceCreate,
    };
    use windows::Win32::Foundation::POINTL;
    use windows::Win32::Graphics::Gdi::{
        CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
        DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICEW,
        DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW,
        EnumDisplaySettingsExW, ENUM_DISPLAY_SETTINGS_FLAGS,
    };
    use windows::Win32::Security::Cryptography::{
        CERT_CONTEXT, CERT_OPEN_STORE_FLAGS, CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED,
        CERT_QUERY_ENCODING_TYPE, CERT_QUERY_FORMAT_FLAG_BINARY, CERT_QUERY_OBJECT_FILE,
        CERT_STORE_ADD_REPLACE_EXISTING, CERT_STORE_PROV_SYSTEM_W,
        CERT_SYSTEM_STORE_LOCAL_MACHINE, CertAddCertificateContextToStore, CertCloseStore,
        CertEnumCertificatesInStore, CertFreeCertificateContext, CertOpenStore, CryptQueryObject,
        HCERTSTORE,
    };
    use windows::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegDeleteKeyValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetKeyValueW,
    };
    use windows::core::{HRESULT, HSTRING, PCWSTR, w};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const VDD_REG_SUBKEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
    const VDD_REG_VALUE: &str = "VDDPATH";

    static DRIVER_STAGED: AtomicBool = AtomicBool::new(false);

    fn bundled_vdd_dir() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?.join("vdd");
        (dir.join("MttVDD.inf").is_file() && dir.join("MttVDD.dll").is_file()).then_some(dir)
    }

    fn installed_umdf_dll_exists() -> bool {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        sys_root
            .join(r"System32\drivers\UMDF\MttVDD.dll")
            .is_file()
    }

    pub fn is_supported() -> bool {
        bundled_vdd_dir().is_some() || installed_umdf_dll_exists()
    }

    pub fn wait_display_gone() {
        std::thread::sleep(Duration::from_millis(240));
    }

    fn runtime_vdd_dir() -> PathBuf {
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("Airhand").join("vdd")
    }

    pub fn cleanup_runtime_config() {
        let rt_dir = runtime_vdd_dir();
        if let Some(cur) = read_vdd_reg_path()
            && Path::new(&cur) == rt_dir.as_path()
        {
            unsafe {
                let _ = RegDeleteKeyValueW(
                    HKEY_LOCAL_MACHINE,
                    &HSTRING::from(VDD_REG_SUBKEY),
                    &HSTRING::from(VDD_REG_VALUE),
                );
            }
        }
        let _ = std::fs::remove_dir_all(&rt_dir);
    }

    /// 将 `MttVDD.cat` 中的 SignPath 发布者证书（排除自签名根证书）导入 `LocalMachine\TrustedPublisher`，
    /// 使 `pnputil /add-driver` 在静默服务态下零弹窗完成驱动预置。
    fn import_signer_certs_from_cat(cat_path: &Path) -> Result<(), String> {
        let cat_w = HSTRING::from(cat_path.as_os_str());
        unsafe {
            let mut cat_store = HCERTSTORE::default();
            CryptQueryObject(
                CERT_QUERY_OBJECT_FILE,
                cat_w.as_ptr().cast(),
                CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED,
                CERT_QUERY_FORMAT_FLAG_BINARY,
                0,
                None,
                None,
                None,
                Some(&mut cat_store),
                None,
                None,
            )
            .map_err(|e| format!("CryptQueryObject({}): {e}", cat_path.display()))?;

            let trusted_res = CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                CERT_QUERY_ENCODING_TYPE(0),
                None,
                CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_LOCAL_MACHINE),
                Some(w!("TrustedPublisher").as_ptr().cast()),
            );
            let trusted = match trusted_res {
                Ok(s) => s,
                Err(e) => {
                    let _ = CertCloseStore(Some(cat_store), 0);
                    return Err(format!("CertOpenStore(TrustedPublisher): {e}"));
                }
            };

            let mut prev: Option<*const CERT_CONTEXT> = None;
            loop {
                let ctx = CertEnumCertificatesInStore(cat_store, prev);
                if ctx.is_null() {
                    break;
                }
                if !(*ctx).pCertInfo.is_null() {
                    let info = &*(*ctx).pCertInfo;
                    let subj = std::slice::from_raw_parts(
                        info.Subject.pbData,
                        info.Subject.cbData as usize,
                    );
                    let iss =
                        std::slice::from_raw_parts(info.Issuer.pbData, info.Issuer.cbData as usize);
                    // 只将非自签名的发布者/中间证书加入 TrustedPublisher，绝不改动系统根证书库
                    if subj != iss {
                        let _ = CertAddCertificateContextToStore(
                            Some(trusted),
                            ctx,
                            CERT_STORE_ADD_REPLACE_EXISTING,
                            None,
                        );
                    }
                }
                prev = Some(ctx);
            }
            if let Some(last) = prev {
                let _ = CertFreeCertificateContext(Some(last));
            }
            let _ = CertCloseStore(Some(trusted), 0);
            let _ = CertCloseStore(Some(cat_store), 0);
        }
        Ok(())
    }

    pub fn ensure_driver_staged() -> Result<(), String> {
        if DRIVER_STAGED.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(dir) = bundled_vdd_dir() else {
            if installed_umdf_dll_exists() {
                DRIVER_STAGED.store(true, Ordering::Release);
                return Ok(());
            }
            return Err("bundled Windows IddCx driver files (vdd\\MttVDD.inf) not found".into());
        };

        let cat = dir.join("MttVDD.cat");
        if cat.is_file()
            && let Err(e) = import_signer_certs_from_cat(&cat)
        {
            tracing::warn!("TrustedPublisher import warning: {e}");
        }

        let inf = dir.join("MttVDD.inf");
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let pnputil = sys_root.join(r"System32\pnputil.exe");
        let out = Command::new(&pnputil)
            .args(["/add-driver", &inf.to_string_lossy()])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("can't run pnputil.exe: {e}"))?;
        // pnputil: 0 = 成功加入驱动库，259 (ERROR_NO_MORE_ITEMS) = 已存在最新同版驱动
        let code = out.status.code().unwrap_or(-1);
        if code != 0 && code != 259 && !installed_umdf_dll_exists() {
            let msg = String::from_utf8_lossy(&out.stdout);
            return Err(format!("pnputil /add-driver failed (code {code}): {}", msg.trim()));
        }
        DRIVER_STAGED.store(true, Ordering::Release);
        Ok(())
    }

    fn read_vdd_reg_path() -> Option<String> {
        unsafe {
            let mut key = Default::default();
            if RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(VDD_REG_SUBKEY),
                Some(0),
                KEY_READ,
                &mut key,
            )
            .is_err()
            {
                return None;
            }
            let mut buf = [0u16; 512];
            let mut bytes = (buf.len() * 2) as u32;
            let res = RegQueryValueExW(
                key,
                &HSTRING::from(VDD_REG_VALUE),
                None,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            );
            let _ = RegCloseKey(key);
            if res.is_err() || bytes < 2 {
                return None;
            }
            let len = (bytes as usize / 2).min(buf.len());
            let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }

    fn write_vdd_reg_path(path: &str) -> Result<(), String> {
        let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(VDD_REG_SUBKEY),
                &HSTRING::from(VDD_REG_VALUE),
                REG_SZ.0,
                Some(wide.as_ptr().cast()),
                (wide.len() * 2) as u32,
            )
            .ok()
            .map_err(|e| format!("RegSetKeyValueW(VDDPATH): {e}"))
        }
    }

    fn compute_target_mode(req: &VirtualDisplayReq) -> (u32, u32, u32) {
        let mut w = req.width.max(320) as f64;
        let mut h = req.height.max(240) as f64;
        // 保持请求长宽比不变（如 iPad 4:3 / 1.43:1），同时确保短边 >= 720、长边 >= 960，保证桌面窗口排版充裕清晰
        let min_short = 720.0;
        let min_long = 1024.0;
        let cur_short = w.min(h);
        let cur_long = w.max(h);
        let up = (min_short / cur_short).max(min_long / cur_long).max(1.0);
        w *= up;
        h *= up;
        let down = (3840.0 / w).min(2400.0 / h).min(1.0);
        w *= down;
        h *= down;
        let tw = ((w.round() as u32).clamp(800, 3840)) & !1;
        let th = ((h.round() as u32).clamp(600, 2400)) & !1;
        let hz = u32::from(if req.refresh_hz == 0 {
            60
        } else {
            req.refresh_hz.clamp(30, 120)
        });
        (tw, th, hz)
    }

    fn write_vdd_settings_xml(dir: &Path, w: u32, h: u32, hz: u32, hi_dpi: bool) -> Result<(), String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        let mut modes = vec![(w, h, hz)];
        if hi_dpi && w * 2 <= 3840 && h * 2 <= 2400 {
            modes.push((w * 2, h * 2, hz));
        }
        for fallback in [(1920, 1080, 60), (2560, 1440, 60)] {
            if !modes.iter().any(|&(mw, mh, _)| mw == fallback.0 && mh == fallback.1) {
                modes.push(fallback);
            }
        }
        let mut res_xml = String::new();
        for (mw, mh, mhz) in modes {
            res_xml.push_str(&format!(
                "        <resolution><width>{mw}</width><height>{mh}</height><refresh_rate>{mhz}</refresh_rate></resolution>\n"
            ));
        }
        let xml = format!(
            r#"<?xml version='1.0' encoding='utf-8'?>
<vdd_settings>
    <monitors><count>1</count></monitors>
    <gpu><friendlyname>default</friendlyname></gpu>
    <global><g_refresh_rate>{hz}</g_refresh_rate></global>
    <resolutions>
{res_xml}    </resolutions>
    <logging>
        <SendLogsThroughPipe>false</SendLogsThroughPipe>
        <logging>false</logging>
        <debuglogging>false</debuglogging>
    </logging>
    <colour>
        <SDR10bit>false</SDR10bit>
        <HDRPlus>false</HDRPlus>
        <ColourFormat>RGB</ColourFormat>
    </colour>
    <cursor>
        <HardwareCursor>true</HardwareCursor>
        <CursorMaxX>128</CursorMaxX>
        <CursorMaxY>128</CursorMaxY>
        <AlphaCursorSupport>true</AlphaCursorSupport>
        <XorCursorSupportLevel>2</XorCursorSupportLevel>
    </cursor>
    <edid>
        <CustomEdid>false</CustomEdid>
        <CustomDisplayId>false</CustomDisplayId>
        <PreventSpoof>false</PreventSpoof>
        <EdidCeaOverride>false</EdidCeaOverride>
    </edid>
    <iddcx>
        <D3D12SwapChain>true</D3D12SwapChain>
        <VirtualI2c>false</VirtualI2c>
        <StaticDesktopReencodeFrameCount>0</StaticDesktopReencodeFrameCount>
    </iddcx>
</vdd_settings>
"#
        );
        std::fs::write(dir.join("vdd_settings.xml"), xml)
            .map_err(|e| format!("can't write vdd_settings.xml: {e}"))
    }

    #[derive(Clone, Debug)]
    struct GdiDisplay {
        name: String,
        adapter: String,
        attached: bool,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    }

    fn trim_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn enum_gdi_displays() -> Vec<GdiDisplay> {
        let mut out = Vec::new();
        let mut idx = 0u32;
        loop {
            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0) };
            if !ok.as_bool() {
                break;
            }
            idx += 1;
            let name = trim_wide(&dd.DeviceName);
            let adapter = trim_wide(&dd.DeviceString);
            let attached = (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP).0 != 0;
            let mut x = 0;
            let mut y = 0;
            let mut w = 0;
            let mut h = 0;
            if attached {
                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let got = unsafe {
                    EnumDisplaySettingsExW(
                        &HSTRING::from(&name),
                        ENUM_CURRENT_SETTINGS,
                        &mut dm,
                        ENUM_DISPLAY_SETTINGS_FLAGS(0),
                    )
                };
                if got.as_bool() {
                    let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
                    x = pos.x;
                    y = pos.y;
                    w = dm.dmPelsWidth;
                    h = dm.dmPelsHeight;
                }
            }
            out.push(GdiDisplay {
                name,
                adapter,
                attached,
                x,
                y,
                w,
                h,
            });
        }
        out
    }

    fn attach_and_position_right(dev_name: &str, right_x: i32, target_w: u32, target_h: u32, hz: u32) {
        let dev_h = HSTRING::from(dev_name);
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION,
            dmPelsWidth: target_w,
            dmPelsHeight: target_h,
            dmDisplayFrequency: hz,
            ..Default::default()
        };
        unsafe {
            dm.Anonymous1.Anonymous2.dmPosition = POINTL { x: right_x, y: 0 };
            let r = ChangeDisplaySettingsExW(
                &dev_h,
                Some(&dm),
                None,
                CDS_UPDATEREGISTRY | CDS_NORESET,
                None,
            );
            if r == DISP_CHANGE_SUCCESSFUL {
                let _ = ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
            }
        }
    }

    type SwWaitState = (Mutex<Option<i32>>, Condvar);

    unsafe extern "system" fn sw_create_callback(
        _hsw: HSWDEVICE,
        create_result: HRESULT,
        pcontext: *const core::ffi::c_void,
        _instance_id: PCWSTR,
    ) {
        if pcontext.is_null() {
            return;
        }
        let arc = unsafe { Arc::from_raw(pcontext.cast::<SwWaitState>()) };
        let (lock, cvar) = &*arc;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(create_result.0);
            cvar.notify_all();
        }
    }

    pub struct VirtualScreen {
        hsw: HSWDEVICE,
        prev_vdd_path: Option<String>,
        pub width: u32,
        pub height: u32,
    }

    unsafe impl Send for VirtualScreen {}

    impl Drop for VirtualScreen {
        fn drop(&mut self) {
            if !self.hsw.is_invalid() {
                unsafe {
                    SwDeviceClose(self.hsw);
                }
            }
            if let Some(prev) = self.prev_vdd_path.take() {
                let _ = write_vdd_reg_path(&prev);
            }
        }
    }

    impl VirtualScreen {
        pub fn create(
            session_id: u64,
            req: &VirtualDisplayReq,
        ) -> Result<(Self, Option<u8>), String> {
            ensure_driver_staged()?;
            let (target_w, target_h, hz) = compute_target_mode(req);
            let rt_dir = runtime_vdd_dir();
            write_vdd_settings_xml(&rt_dir, target_w, target_h, hz, req.hi_dpi)?;

            let rt_str = rt_dir.to_string_lossy().into_owned();
            let prev_vdd_path = read_vdd_reg_path().filter(|p| p != &rt_str);
            write_vdd_reg_path(&rt_str)?;

            let before_gdi = enum_gdi_displays();
            let before_attached: HashSet<String> = before_gdi
                .iter()
                .filter(|d| d.attached)
                .map(|d| d.name.clone())
                .collect();
            let right_edge = before_gdi
                .iter()
                .filter(|d| d.attached && d.w > 0)
                .map(|d| d.x + d.w as i32)
                .max()
                .unwrap_or(1920);
            let before_dxgi_len = crate::host::capture::displays().len();

            // 双空终止多字符串（REG_MULTI_SZ 格式）："MttVDD\0Root\MttVDD\0\0"
            let hw_ids: Vec<u16> = "MttVDD\0Root\\MttVDD\0\0".encode_utf16().collect();
            let compat_ids: Vec<u16> = "MttVDD\0\0".encode_utf16().collect();
            let inst_id: Vec<u16> = format!("AirhandDisplay{session_id}\0")
                .encode_utf16()
                .collect();
            let desc: Vec<u16> = "Airhand Wireless Extended Display\0"
                .encode_utf16()
                .collect();

            let info = SW_DEVICE_CREATE_INFO {
                cbSize: std::mem::size_of::<SW_DEVICE_CREATE_INFO>() as u32,
                pszInstanceId: PCWSTR(inst_id.as_ptr()),
                pszzHardwareIds: PCWSTR(hw_ids.as_ptr()),
                pszzCompatibleIds: PCWSTR(compat_ids.as_ptr()),
                pContainerId: std::ptr::null(),
                CapabilityFlags: (SWDeviceCapabilitiesRemovable.0
                    | SWDeviceCapabilitiesSilentInstall.0
                    | SWDeviceCapabilitiesDriverRequired.0) as u32,
                pszDeviceDescription: PCWSTR(desc.as_ptr()),
                pszDeviceLocation: PCWSTR::null(),
                pSecurityDescriptor: std::ptr::null(),
            };

            let wait_state: Arc<SwWaitState> = Arc::new((Mutex::new(None), Condvar::new()));
            let cb_ctx = Arc::into_raw(wait_state.clone()).cast::<core::ffi::c_void>();

            let hsw = unsafe {
                match SwDeviceCreate(
                    w!("AirhandVdd"),
                    w!("HTREE\\ROOT\\0"),
                    &info,
                    None,
                    Some(sw_create_callback),
                    Some(cb_ctx),
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        // SwDeviceCreate 同步失败时回调不会触发，回收刚才转交的 Arc 引用
                        let _ = Arc::from_raw(cb_ctx.cast::<SwWaitState>());
                        if let Some(prev) = prev_vdd_path {
                            let _ = write_vdd_reg_path(&prev);
                        }
                        return Err(format!("SwDeviceCreate failed: {e}"));
                    }
                }
            };

            // 等待 PnP 完成软件设备节点枚举与驱动绑定
            let (lock, cvar) = &*wait_state;
            let mut guard = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(6);
            while guard.is_none() {
                let now = Instant::now();
                if now >= deadline {
                    drop(guard);
                    unsafe { SwDeviceClose(hsw) };
                    if let Some(prev) = prev_vdd_path {
                        let _ = write_vdd_reg_path(&prev);
                    }
                    return Err("timed out waiting for Windows IddCx virtual display device".into());
                }
                let (g, _) = cvar.wait_timeout(guard, deadline - now).unwrap();
                guard = g;
            }
            let hr = guard.unwrap_or(-1);
            drop(guard);
            if hr < 0 {
                unsafe { SwDeviceClose(hsw) };
                if let Some(prev) = prev_vdd_path {
                    let _ = write_vdd_reg_path(&prev);
                }
                return Err(format!("Windows PnP failed to start virtual display (HRESULT 0x{hr:08x})"));
            }

            let screen = Self {
                hsw,
                prev_vdd_path,
                width: target_w,
                height: target_h,
            };

            // 等待新虚拟显示器出现在 GDI 与 DXGI 桌面输出列表，并固定在现有主桌面右侧（绝不抢占 (0, 0) 主屏）
            let poll_deadline = Instant::now() + Duration::from_millis(4500);
            let mut positioned = false;
            let mut found_idx = None;
            let mut actual_w = target_w;
            let mut actual_h = target_h;

            while Instant::now() < poll_deadline {
                let cur_gdi = enum_gdi_displays();
                if let Some(vdd_dev) = cur_gdi.iter().find(|d| {
                    !before_attached.contains(&d.name)
                        && (d.adapter.contains("Virtual Display")
                            || d.adapter.contains("MttVDD")
                            || d.adapter.contains("IddSample"))
                }) && (!vdd_dev.attached
                    || vdd_dev.w != target_w
                    || vdd_dev.h != target_h
                    || (vdd_dev.x == 0 && vdd_dev.y == 0 && !before_attached.is_empty()))
                    && !positioned
                {
                    attach_and_position_right(&vdd_dev.name, right_edge, target_w, target_h, hz);
                    positioned = true;
                    std::thread::sleep(Duration::from_millis(160));
                }

                let dxgi = crate::host::capture::displays();
                if dxgi.len() > before_dxgi_len {
                    // 优先选非主屏且位于右侧的新扩展显示器
                    if let Some((idx, d)) = dxgi
                        .iter()
                        .enumerate()
                        .rfind(|(_, d)| !d.primary || dxgi.len() == 1)
                    {
                        found_idx = u8::try_from(idx).ok();
                        actual_w = d.width;
                        actual_h = d.height;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(110));
            }

            Ok((
                Self {
                    width: actual_w,
                    height: actual_h,
                    ..screen
                },
                found_idx,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_probe_reports_platform_support_cleanly() {
        let vd = SessionVirtualDisplay::new(1);
        let rep = vd.initial_reply();
        #[cfg(target_os = "macos")]
        assert_eq!(rep.state, VirtualDisplayState::Off);
        #[cfg(not(any(target_os = "macos", windows)))]
        assert_eq!(rep.state, VirtualDisplayState::Unsupported);
        #[cfg(windows)]
        assert!(matches!(
            rep.state,
            VirtualDisplayState::Off | VirtualDisplayState::Unsupported
        ));
    }
}
