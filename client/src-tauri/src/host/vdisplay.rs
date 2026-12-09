//! 被控端按需虚拟扩展显示器（Virtual Display）：
//!
//! * **macOS**：通过 `CoreGraphics.framework` 的 `CGVirtualDisplay` 用户态接口按需创建 Retina HiDPI（`@2x`）
//!   或 `1:1` 虚拟扩展显示器，无需第三方驱动，会话结束（[`SessionVirtualDisplay`] 释放）时自动卸载；
//! * **其它平台**：按平台能力回报 [`VirtualDisplayState::Unsupported`]，保持协议一致。

use airhand_proto::tools::{VirtualDisplayReply, VirtualDisplayReq, VirtualDisplayState};

pub struct SessionVirtualDisplay {
    session_id: u64,
    #[cfg(target_os = "macos")]
    active: Option<macos::VirtualScreen>,
}

impl SessionVirtualDisplay {
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            #[cfg(target_os = "macos")]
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
        #[cfg(not(target_os = "macos"))]
        {
            let _ = req;
            VirtualDisplayReply {
                state: VirtualDisplayState::Unsupported,
                display_index: None,
                width: 0,
                height: 0,
                hi_dpi: false,
                detail: Some("Virtual display creation requires a macOS host".into()),
            }
        }
    }

    pub fn clear(&mut self) -> bool {
        #[cfg(target_os = "macos")]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_probe_reports_platform_support_cleanly() {
        let vd = SessionVirtualDisplay::new(1);
        let rep = vd.initial_reply();
        #[cfg(target_os = "macos")]
        assert_eq!(rep.state, VirtualDisplayState::Off);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(rep.state, VirtualDisplayState::Unsupported);
    }
}
